//! The database, through sqlx (M25; the owner, 2026-12-07, D-316): SQLite in WAL mode for now.
//! Writers queue on SQLite's own lock (busy timeout, transactions IMMEDIATE), which is plenty for
//! about 15 agents and one owner. Queries go through `crate::sql`; `run` hands a closure a
//! connection from the pool, `run_write` one in a transaction.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use sqlx::AssertSqlSafe;

use crate::q;
use crate::sql::Conn;

/// Schema migrations, applied in order. `PRAGMA user_version` holds how many have run.
pub(crate) const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/001_init.sql"),
    include_str!("../migrations/002_passkeys_push.sql"),
    include_str!("../migrations/003_projects_records.sql"),
    include_str!("../migrations/004_cursors.sql"),
    include_str!("../migrations/005_actions.sql"),
    include_str!("../migrations/006_messages.sql"),
    include_str!("../migrations/007_token_hint.sql"),
    include_str!("../migrations/008_usage.sql"),
    include_str!("../migrations/009_remote_sessions.sql"),
    include_str!("../migrations/010_remote_jobs.sql"),
    include_str!("../migrations/011_machine_totals.sql"),
    include_str!("../migrations/012_build_server_registry.sql"),
    include_str!("../migrations/013_steps.sql"),
    include_str!("../migrations/014_timings.sql"),
    include_str!("../migrations/015_review_steps.sql"),
    include_str!("../migrations/016_project_doc.sql"),
    include_str!("../migrations/017_merge_method.sql"),
    include_str!("../migrations/018_scopes_archive.sql"),
    include_str!("../migrations/019_session_log.sql"),
    include_str!("../migrations/020_approvals.sql"),
    include_str!("../migrations/021_setup_codes.sql"),
    include_str!("../migrations/022_builders.sql"),
    include_str!("../migrations/023_builder_tokens.sql"),
    include_str!("../migrations/024_no_ssh_builders.sql"),
    include_str!("../migrations/025_notifications.sql"),
    include_str!("../migrations/026_job_requests.sql"),
    include_str!("../migrations/027_job_slots.sql"),
    include_str!("../migrations/028_usage_cost.sql"),
    include_str!("../migrations/029_plan_samples.sql"),
    include_str!("../migrations/030_handbook.sql"),
    include_str!("../migrations/031_subagent_models.sql"),
    include_str!("../migrations/032_pr_ready_from_github.sql"),
    include_str!("../migrations/033_job_names.sql"),
    include_str!("../migrations/034_people.sql"),
    include_str!("../migrations/035_repo_tags.sql"),
    include_str!("../migrations/036_people.sql"),
    include_str!("../migrations/037_prs.sql"),
    include_str!("../migrations/038_jobs.sql"),
    include_str!("../migrations/039_timing_jobs.sql"),
];

const POOL_SIZE: u32 = 6;

#[derive(Clone)]
pub struct Db {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    /// Made when first used: sqlx needs the async runtime for it, and a test's `Db` may be made
    /// before.
    pool: tokio::sync::OnceCell<sqlx::AnyPool>,
    /// A test's database lives in its own folder, removed when the last handle goes.
    #[cfg(test)]
    _dir: Option<tempfile::TempDir>,
}

impl Db {
    /// Opens (and creates) the database and brings its schema up to date.
    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            restrict_permissions(dir);
        }
        let db = Self::at(path.to_owned());
        {
            let mut c = db.conn().await?;
            wal(&mut c).await?;
            migrate(&mut c).await?;
        }
        restrict_permissions(path);
        Ok(db)
    }

    fn at(path: PathBuf) -> Self {
        Self {
            inner: Arc::new(Inner {
                path,
                pool: tokio::sync::OnceCell::new(),
                #[cfg(test)]
                _dir: None,
            }),
        }
    }

    /// A connection from the pool.
    pub async fn conn(&self) -> anyhow::Result<sqlx::pool::PoolConnection<sqlx::Any>> {
        let path = self.inner.path.clone();
        let pool = self.inner.pool.get_or_try_init(|| async move { sqlite_pool(&path) }).await?;
        pool.acquire().await.context("no database connection")
    }

    /// Runs `f` with a connection from the pool.
    pub async fn run<T>(&self, f: impl AsyncFnOnce(&mut Conn) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let mut conn = self.conn().await?;
        f(&mut conn).await
    }

    /// Runs `f` as one write: in a transaction that holds the write lock from its first statement,
    /// committed when `f` returns Ok and rolled back when it returns an error (or the request is
    /// dropped). What `f` reads is what it writes over, and nothing of it is left half done.
    ///
    /// A refusal that should undo the closure's earlier writes must be an `Err`: an `Ok` commits.
    pub async fn run_write<T>(&self, f: impl AsyncFnOnce(&mut Conn) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let mut tx = self.begin().await?;
        let out = f(&mut tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    /// A transaction on a connection of its own (`crate::sql::tx` for one on a connection you
    /// hold): committed with `commit()`, rolled back when dropped without it, so an error or a
    /// dropped request leaves nothing half done.
    pub async fn begin(&self) -> anyhow::Result<crate::sql::Tx<'static>> {
        use sqlx::SqlSafeStr as _;
        let conn = self.conn().await?;
        let begin = crate::sql::Dialect::of(&conn).begin();
        Ok(sqlx::Transaction::begin(conn, Some(begin.into_sql_str())).await?)
    }

    /// A database of its own for a test, in a temporary folder: a copy of one migrated once per
    /// test run.
    #[cfg(test)]
    pub fn open_memory() -> Self {
        static TEMPLATE: std::sync::OnceLock<(tempfile::TempDir, PathBuf)> = std::sync::OnceLock::new();
        let (_, template) = TEMPLATE.get_or_init(|| {
            // Its own thread and runtime: this may run inside a test's runtime, which can't block.
            std::thread::spawn(|| {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("template.db");
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                rt.block_on(async {
                    let db = Db::open(&path).await.unwrap();
                    let mut c = db.conn().await.unwrap();
                    q!("PRAGMA wal_checkpoint(TRUNCATE)").rows(&mut c).await.unwrap();
                    drop(c);
                    db.inner.pool.get().unwrap().close().await;
                });
                (dir, path)
            })
            .join()
            .unwrap()
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flow.db");
        std::fs::copy(template, &path).unwrap();
        Self { inner: Arc::new(Inner { path, pool: tokio::sync::OnceCell::new(), _dir: Some(dir) }) }
    }
}

/// One connection of its own to the SQLite database at `path`, which must exist: read-only for
/// what reads beside the server without ever migrating (`agentflow export`).
pub async fn connect(path: &Path, read_only: bool) -> anyhow::Result<sqlx::AnyConnection> {
    use sqlx::Connection as _;
    sqlx::any::install_default_drivers();
    let mode = if read_only { "ro" } else { "rw" };
    let mut c = sqlx::AnyConnection::connect(&format!("sqlite://{}?mode={mode}", path.display()))
        .await
        .with_context(|| format!("opening {}", path.display()))?;
    q!("PRAGMA busy_timeout = 10000").rows(&mut c).await?;
    Ok(c)
}

/// Runs `f` to the end from code that isn't async (the command line), on a thread and runtime of
/// its own, so it works whether or not the caller is inside a runtime.
pub fn blocking<T: Send + 'static>(f: impl Future<Output = anyhow::Result<T>> + Send + 'static) -> anyhow::Result<T> {
    std::thread::spawn(move || tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(f))
        .join()
        .map_err(|_| anyhow::anyhow!("the database thread panicked"))?
}

/// sqlx's pool on the SQLite database at `path`, connecting when first used. WAL is the file's
/// own mode, set when `open` first ran.
fn sqlite_pool(path: &Path) -> anyhow::Result<sqlx::AnyPool> {
    sqlx::any::install_default_drivers();
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let pool = sqlx::any::AnyPoolOptions::new()
        .max_connections(POOL_SIZE)
        .after_connect(|c, _| {
            Box::pin(async move {
                use sqlx::Executor as _;
                c.execute(
                    "PRAGMA busy_timeout = 10000; PRAGMA synchronous = NORMAL; \
                     PRAGMA foreign_keys = ON; PRAGMA temp_store = MEMORY;",
                )
                .await?;
                Ok(())
            })
        })
        .connect_lazy(&url)?;
    Ok(pool)
}

/// Puts the database in WAL mode, the file's own mode from then on. Switching needs the file to
/// itself, and SQLite refuses at once ("database is locked", without waiting out busy_timeout) when
/// another process opens a new database at the same moment: then it tries again, for as long as
/// busy_timeout would wait.
async fn wal(c: &mut Conn) -> anyhow::Result<()> {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let mode: String = q!("PRAGMA journal_mode").one(c).await?;
        if mode.eq_ignore_ascii_case("wal") {
            return Ok(());
        }
        match q!("PRAGMA journal_mode = WAL").rows(c).await {
            Ok(_) => continue,
            Err(e) if std::time::Instant::now() < until && format!("{e:#}").contains("database is locked") => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await
            }
            Err(e) => return Err(e.context("PRAGMA journal_mode = WAL")),
        }
    }
}

async fn schema_version(c: &mut Conn) -> anyhow::Result<usize> {
    Ok(q!("PRAGMA user_version").one::<i64>(c).await? as usize)
}

async fn migrate(c: &mut Conn) -> anyhow::Result<()> {
    // Up to date (every start but the first after an update): no write lock needed.
    if schema_version(c).await? == MIGRATIONS.len() {
        return Ok(());
    }
    loop {
        // The version is read inside the transaction that runs the next migration, which holds
        // the write lock: two processes opening an old database at once (the server and a CLI
        // command during an install) take turns, and the second finds the work done instead of
        // running a migration again ("duplicate column name").
        let mut tx = crate::sql::tx(c).await?;
        let done = schema_version(&mut tx).await?;
        if done > MIGRATIONS.len() {
            anyhow::bail!(
                "the database is from a newer AgentFlow (schema {done}, this one knows {})",
                MIGRATIONS.len()
            );
        }
        let Some(sql) = MIGRATIONS.get(done) else { return Ok(()) };
        sqlx::raw_sql(AssertSqlSafe(*sql))
            .execute(&mut *tx)
            .await
            .with_context(|| format!("migration {}", done + 1))?;
        sqlx::raw_sql(AssertSqlSafe(format!("PRAGMA user_version = {}", done + 1))).execute(&mut *tx).await?;
        tx.commit().await?;
    }
}

/// The database holds token hashes and the whole history: only the owner's user may read it.
fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if path.is_dir() { 0o700 } else { 0o600 };
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Connection as _;

    /// Values, NULL and missing rows come back as they went in; a transaction dropped without
    /// commit is undone, and a nested one is a savepoint.
    #[tokio::test]
    async fn queries_and_transactions() {
        let db = Db::open_memory();
        let mut c = db.conn().await.unwrap();
        q!("INSERT INTO projects (slug, name, created_at) VALUES ('a', 'A', 1)").exec(&mut c).await.unwrap();
        let (slug, at): (String, i64) = {
            let r = q!("SELECT slug, created_at FROM projects WHERE name = ?1", "A").row(&mut c).await.unwrap();
            (r.get(0).unwrap(), r.get(1).unwrap())
        };
        assert_eq!((slug.as_str(), at), ("a", 1));
        let id = q!("INSERT INTO projects (slug, name, created_at) VALUES (?1, ?2, ?3)", "b", "B", 2)
            .insert(&mut c)
            .await
            .unwrap();
        let seen: String = q!("SELECT slug FROM projects WHERE id = ?1", id).one(&mut c).await.unwrap();
        assert_eq!(seen, "b");
        let (yes, none): (bool, Option<String>) = {
            let r = q!("SELECT ?1 > 0, NULL", 3).row(&mut c).await.unwrap();
            (r.get(0).unwrap(), r.get(1).unwrap())
        };
        assert!(yes && none.is_none());
        let err = q!("SELECT 1 FROM projects WHERE slug = 'nope'").row(&mut c).await.unwrap_err();
        assert!(crate::sql::is_not_found(&err));
        assert_eq!(q!("SELECT slug FROM projects WHERE slug = 'nope'").opt_one::<String>(&mut c).await.unwrap(), None);
        {
            let mut tx = db.begin().await.unwrap();
            q!("INSERT INTO projects (slug, name, created_at) VALUES ('c', 'C', 3)").exec(&mut tx).await.unwrap();
        }
        let mut tx = db.begin().await.unwrap();
        q!("INSERT INTO projects (slug, name, created_at) VALUES ('d', 'D', 4)").exec(&mut tx).await.unwrap();
        {
            let mut inner = crate::sql::tx(&mut tx).await.unwrap();
            q!("INSERT INTO projects (slug, name, created_at) VALUES ('e', 'E', 5)").exec(&mut inner).await.unwrap();
        }
        tx.commit().await.unwrap();
        let slugs: Vec<String> = q!("SELECT slug FROM projects ORDER BY slug").col(&mut c).await.unwrap();
        assert_eq!(slugs, ["a", "b", "d"]);
    }

    #[tokio::test]
    async fn migrations_apply_and_pool_shares_data() {
        let db = Db::open_memory();
        db.run(async |c| q!("INSERT INTO projects (slug, name, created_at) VALUES ('p', 'P', 0)").exec(c).await)
            .await
            .unwrap();
        // Hold several connections at once so the pool opens new ones.
        let futs = (0..8).map(|_| {
            let db = db.clone();
            async move { db.run(async |c| q!("SELECT count(*) FROM projects").one::<i64>(c).await).await }
        });
        for n in futures::future::join_all(futs).await {
            assert_eq!(n.unwrap(), 1);
        }
    }

    #[tokio::test]
    async fn reopening_keeps_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flow.db");
        Db::open(&path).await.unwrap();
        let db = Db::open(&path).await.unwrap();
        let v = db.run(async |c| schema_version(c).await).await.unwrap();
        assert_eq!(v, MIGRATIONS.len());
        let mode: String = db.run(async |c| q!("PRAGMA journal_mode").one(c).await).await.unwrap();
        assert_eq!(mode, "wal");
    }

    /// The PRs migration on a database from before it: Merge buttons from before PRs were merged
    /// on GitHub can't be pressed any more (D-294, 03-2), and the tags kept are those of the
    /// project's repository (03-4).
    #[tokio::test]
    async fn upgrading_withdraws_old_merge_buttons_and_keeps_tags_with_their_repository() {
        let ours = MIGRATIONS.iter().position(|m| m.starts_with("-- Pull requests and tags")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = Db::at(dir.path().join("flow.db"));
        let mut c = db.conn().await.unwrap();
        for sql in &MIGRATIONS[..ours] {
            sqlx::raw_sql(AssertSqlSafe(*sql)).execute(&mut *c).await.unwrap();
        }
        sqlx::raw_sql(AssertSqlSafe(format!(
            "PRAGMA user_version = {ours};
             INSERT INTO projects (slug, name, created_at, repo) VALUES ('v', 'V', 0, 'o/a');
             INSERT INTO records (project_id, kind, number, title, state, author, created_at, updated_at)
               VALUES (1, 'pr', 48, 'PR 48', 'open', 'v', 0, 0);
             INSERT INTO actions (record_id, label, kind, command, added_by, created_at, state) VALUES
               (1, 'Merge', 'merge', 'gh pr merge 48 -R o/a --merge --delete-branch', 'agentflow', 0, 'waiting'),
               (1, 'Merge', 'merge', 'gh pr merge 48 -R o/a --merge --delete-branch', 'agentflow', 0, 'done'),
               (1, 'Deploy', 'other', 'make deploy', 'v', 0, 'waiting');
             INSERT INTO repo_tags (project_id, name, at) VALUES (1, 'v0.1.0', 1);"
        )))
        .execute(&mut *c)
        .await
        .unwrap();
        migrate(&mut c).await.unwrap();
        let states: Vec<String> = q!("SELECT state FROM actions ORDER BY id").col(&mut c).await.unwrap();
        assert_eq!(states, ["withdrawn", "done", "waiting"], "only the old Merge that could still be pressed");
        assert_eq!(crate::prs::repo_tags(&mut c, 1, 8).await.unwrap().1, 1, "o/a's tag");
        q!("UPDATE projects SET repo = 'o/b' WHERE id = 1").exec(&mut c).await.unwrap();
        assert_eq!(crate::prs::repo_tags(&mut c, 1, 8).await.unwrap().1, 0, "o/a's tag isn't o/b's");
    }

    /// Two writers at once: a transaction that reads before it writes waits for the other one.
    /// A deferred transaction failed with "database is locked" when another write landed between
    /// its read and its write, and busy_timeout doesn't help there.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_transaction_that_reads_first_waits_for_another_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flow.db");
        let db = Db::open(&path).await.unwrap();
        let (read, go) = tokio::sync::oneshot::channel();
        let a = db.clone();
        let writer = tokio::spawn(async move {
            let mut tx = a.begin().await?;
            q!("SELECT count(*) FROM projects").one::<i64>(&mut tx).await?;
            read.send(()).unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            q!("INSERT INTO projects (slug, name, created_at) VALUES ('a', 'A', 0)").exec(&mut tx).await?;
            tx.commit().await?;
            anyhow::Ok(())
        });
        go.await.unwrap();
        db.run(async |c| q!("INSERT INTO projects (slug, name, created_at) VALUES ('b', 'B', 0)").exec(c).await)
            .await
            .unwrap();
        writer.await.unwrap().unwrap();
        let n: i64 = db.run(async |c| q!("SELECT count(*) FROM projects").one(c).await).await.unwrap();
        assert_eq!(n, 2);
    }

    /// A write that fails halfway leaves nothing; one that returns Ok is committed.
    #[tokio::test]
    async fn a_write_is_all_or_nothing() {
        let db = Db::open_memory();
        let add = "INSERT INTO projects (slug, name, created_at) VALUES (?1, ?1, 0)";
        let failed = db
            .run_write(async |tx| {
                q!(add, "a").exec(tx).await?;
                anyhow::ensure!(tx.is_in_transaction(), "a write is a transaction");
                q!(add, "a").exec(tx).await?; // the slug is taken: this one fails
                Ok(())
            })
            .await;
        assert!(failed.is_err());
        let count = async |db: &Db| db.run(async |c| q!("SELECT count(*) FROM projects").one::<i64>(c).await).await;
        assert_eq!(count(&db).await.unwrap(), 0, "the first insert was rolled back");
        db.run_write(async |tx| q!(add, "a").exec(tx).await).await.unwrap();
        assert_eq!(count(&db).await.unwrap(), 1);
        // A unit of its own inside a write joins it; alone, it's a transaction of its own.
        let joined: anyhow::Result<()> = db
            .run_write(async |tx| {
                let mut inner = crate::sql::tx(tx).await?;
                q!(add, "b").exec(&mut inner).await?;
                inner.commit().await?;
                anyhow::bail!("refused after all")
            })
            .await;
        assert!(joined.is_err());
        assert_eq!(count(&db).await.unwrap(), 1, "the caller's rollback took the inner unit with it");
        db.run(async |c| {
            let mut tx = crate::sql::tx(c).await?;
            q!(add, "b").exec(&mut tx).await?;
            tx.commit().await?;
            anyhow::Ok(())
        })
        .await
        .unwrap();
        assert_eq!(count(&db).await.unwrap(), 2);
    }

    /// The server and a CLI command opening an old database at the same moment: each migration
    /// runs once. Both used to read the version first and run the same migration ("duplicate
    /// column name" for the one that lost).
    #[tokio::test(flavor = "multi_thread")]
    async fn two_processes_migrating_at_once_take_turns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flow.db");
        let opens = (0..8).map(|_| {
            let path = path.clone();
            tokio::spawn(async move { Db::open(&path).await.map(|_| ()) })
        });
        for o in futures::future::join_all(opens).await {
            o.unwrap().unwrap();
        }
        let db = Db::open(&path).await.unwrap();
        assert_eq!(db.run(async |c| schema_version(c).await).await.unwrap(), MIGRATIONS.len());
    }
}
