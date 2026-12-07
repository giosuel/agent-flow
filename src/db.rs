//! SQLite access. A handful of connections in WAL mode, used from blocking threads so a slow query
//! never stalls the async runtime. Writers queue on SQLite's own lock (busy timeout, transactions
//! IMMEDIATE), which is plenty for about 15 agents and one owner.
//!
//! Moving to sqlx (M25.2; the owner, 2026-12-07, D-316): beside the rusqlite connections, `Db`
//! holds sqlx's pool on the same database (both link the one libsqlite3), and modules move to it
//! one at a time, through `crate::sql`. `conn()` and `begin()` hand out its connections.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use rusqlite::Connection;
use tokio::sync::Semaphore;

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

const POOL_SIZE: usize = 6;

#[derive(Clone)]
pub struct Db {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    idle: Mutex<Vec<Connection>>,
    permits: Semaphore,
    /// Made when first used: sqlx needs the async runtime for it, and `Db` is opened before.
    pool: tokio::sync::OnceCell<sqlx::AnyPool>,
    /// A test's database lives in its own folder, removed when the last handle goes.
    #[cfg(test)]
    _dir: Option<tempfile::TempDir>,
}

impl Db {
    /// Opens (and creates) the database and brings its schema up to date.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            restrict_permissions(dir);
        }
        let mut first = open_connection(path)?;
        migrate(&mut first)?;
        restrict_permissions(path);
        Ok(Self {
            inner: Arc::new(Inner {
                path: path.to_owned(),
                idle: Mutex::new(vec![first]),
                permits: Semaphore::new(POOL_SIZE),
                pool: tokio::sync::OnceCell::new(),
                #[cfg(test)]
                _dir: None,
            }),
        })
    }

    /// A connection from sqlx's pool.
    pub async fn conn(&self) -> anyhow::Result<sqlx::pool::PoolConnection<sqlx::Any>> {
        let path = self.inner.path.clone();
        let pool = self.inner.pool.get_or_try_init(|| async move { sqlite_pool(&path) }).await?;
        pool.acquire().await.context("no database connection")
    }

    /// Runs `f` with a connection from sqlx's pool.
    pub async fn run<T>(&self, f: impl AsyncFnOnce(&mut crate::sql::Conn) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let mut conn = self.conn().await?;
        f(&mut conn).await
    }

    /// Runs `f` as one write: in a transaction that holds the write lock from its first statement,
    /// committed when `f` returns Ok and rolled back when it returns an error (or the request is
    /// dropped). What `f` reads is what it writes over, and nothing of it is left half done.
    ///
    /// A refusal that should undo the closure's earlier writes must be an `Err`: an `Ok` commits.
    pub async fn run_write<T>(
        &self,
        f: impl AsyncFnOnce(&mut crate::sql::Conn) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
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
    /// test run. A file, not an in-memory database: sqlx renames in-memory ones, so its pool and
    /// rusqlite's couldn't share one.
    #[cfg(test)]
    pub fn open_memory() -> Self {
        static TEMPLATE: std::sync::OnceLock<(tempfile::TempDir, PathBuf)> = std::sync::OnceLock::new();
        let (_, template) = TEMPLATE.get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("template.db");
            let mut conn = open_connection(&path).unwrap();
            migrate(&mut conn).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
            drop(conn);
            (dir, path)
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flow.db");
        std::fs::copy(template, &path).unwrap();
        let first = open_connection(&path).unwrap();
        Self {
            inner: Arc::new(Inner {
                path,
                idle: Mutex::new(vec![first]),
                permits: Semaphore::new(POOL_SIZE),
                pool: tokio::sync::OnceCell::new(),
                _dir: Some(dir),
            }),
        }
    }

    /// Runs `f` with a connection on a blocking thread.
    pub async fn call<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static,
    {
        let _permit = self.inner.permits.acquire().await.context("database closed")?;
        let mut conn = self.take()?;
        let inner = self.inner.clone();
        let (conn, result) = tokio::task::spawn_blocking(move || {
            let r = f(&mut conn);
            (conn, r)
        })
        .await
        .context("database task panicked")?;
        inner.idle.lock().unwrap_or_else(|e| e.into_inner()).push(conn);
        result
    }

    /// Runs `f` as one write: in a transaction that holds the write lock from its first statement,
    /// committed when `f` returns Ok and rolled back when it returns an error (or panics). What
    /// `f` reads is what it writes over, and nothing of it is left half done. `call` hands out a
    /// connection in autocommit: fine for queries and single statements, but there a read and
    /// the write that follows it are two steps another writer can get between.
    ///
    /// A refusal that should undo the closure's earlier writes must be an `Err`: an `Ok` commits.
    pub async fn write<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Transaction<'_>) -> anyhow::Result<T> + Send + 'static,
    {
        self.call(move |c| in_transaction(c, f)).await
    }

    /// `write` for code that isn't async.
    pub fn write_blocking<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        self.call_blocking(|c| in_transaction(c, f))
    }

    /// The same for code that isn't async (the CLI's local commands).
    pub fn call_blocking<T>(&self, f: impl FnOnce(&mut Connection) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let mut conn = self.take()?;
        let r = f(&mut conn);
        self.inner.idle.lock().unwrap_or_else(|e| e.into_inner()).push(conn);
        r
    }

    fn take(&self) -> anyhow::Result<Connection> {
        let pooled = self.inner.idle.lock().unwrap_or_else(|e| e.into_inner()).pop();
        match pooled {
            Some(c) => Ok(c),
            None => open_connection(&self.inner.path),
        }
    }
}

fn in_transaction<T>(
    conn: &mut Connection,
    f: impl FnOnce(&rusqlite::Transaction<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    // Immediate, like every transaction here (see `open_connection`).
    let tx = conn.transaction()?;
    let out = f(&tx)?;
    tx.commit()?;
    Ok(out)
}

/// Runs `f` as one unit on a connection that may or may not be in a transaction already: inside
/// one (a `Db::write`, a caller's own) it just runs, and the caller's commit or rollback decides;
/// in autocommit it gets a transaction of its own. For functions that read and then write, or
/// write several rows that belong together, whoever calls them.
pub fn atomic<T, E: From<rusqlite::Error>>(
    conn: &Connection,
    f: impl FnOnce(&Connection) -> Result<T, E>,
) -> Result<T, E> {
    if !conn.is_autocommit() {
        return f(conn);
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let out = f(&tx)?;
    tx.commit()?;
    Ok(out)
}

fn open_connection(path: &Path) -> anyhow::Result<Connection> {
    let mut conn = if path.to_string_lossy().starts_with("file:") {
        Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
                | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )?
    } else {
        Connection::open(path).with_context(|| format!("opening {}", path.display()))?
    };
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    // Every transaction takes the write lock when it begins, and so waits there for another
    // writer. A deferred one starts as a reader and fails outright ("database is locked") when
    // another write lands before its own: busy_timeout can't wait that out in WAL mode. Every
    // transaction here writes; usage.rs found this first (2026-11-17).
    conn.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;",
    )?;
    crate::prices::register(&conn)?;
    Ok(conn)
}

/// sqlx's pool on the SQLite database at `path`, connecting when first used, each connection set
/// up like rusqlite's (`open_connection`). WAL is the file's own mode, set when it was created.
fn sqlite_pool(path: &Path) -> anyhow::Result<sqlx::AnyPool> {
    sqlx::any::install_default_drivers();
    let url = format!("sqlite://{}", path.display());
    let pool = sqlx::any::AnyPoolOptions::new()
        .max_connections(POOL_SIZE as u32)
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

fn migrate(conn: &mut Connection) -> anyhow::Result<()> {
    // Up to date (every start but the first after an update): no write lock needed.
    if conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? as usize == MIGRATIONS.len() {
        return Ok(());
    }
    loop {
        // The version is read inside the transaction that runs the next migration, which holds
        // the write lock: two processes opening an old database at once (the server and a CLI
        // command during an install) take turns, and the second finds the work done instead of
        // running a migration again ("duplicate column name").
        let tx = conn.transaction()?;
        let done: usize = tx.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? as usize;
        if done > MIGRATIONS.len() {
            anyhow::bail!(
                "the database is from a newer AgentFlow (schema {done}, this one knows {})",
                MIGRATIONS.len()
            );
        }
        let Some(sql) = MIGRATIONS.get(done) else { return Ok(()) };
        tx.execute_batch(sql).with_context(|| format!("migration {}", done + 1))?;
        tx.execute_batch(&format!("PRAGMA user_version = {}", done + 1))?;
        tx.commit()?;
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
    use crate::q;

    /// While modules move to sqlx (M25.2), both reach the same database: what one writes the
    /// other reads, a transaction left without commit is undone, and a nested one is a savepoint.
    #[tokio::test]
    async fn sqlx_and_rusqlite_share_the_database() {
        let db = Db::open_memory();
        db.call(|c| Ok(c.execute("INSERT INTO projects (slug, name, created_at) VALUES ('a', 'A', 1)", [])?))
            .await
            .unwrap();
        let mut c = db.conn().await.unwrap();
        let (slug, at): (String, i64) = {
            let r = q!("SELECT slug, created_at FROM projects WHERE name = ?1", "A").row(&mut c).await.unwrap();
            (r.get(0).unwrap(), r.get(1).unwrap())
        };
        assert_eq!((slug.as_str(), at), ("a", 1));
        let id = q!("INSERT INTO projects (slug, name, created_at) VALUES (?1, ?2, ?3)", "b", "B", 2)
            .insert(&mut c)
            .await
            .unwrap();
        let seen: String = db
            .call(move |c| Ok(c.query_row("SELECT slug FROM projects WHERE id = ?1", [id], |r| r.get(0))?))
            .await
            .unwrap();
        assert_eq!(seen, "b");
        // Booleans, NULL and a missing row.
        let (yes, none): (bool, Option<String>) = {
            let r = q!("SELECT ?1 > 0, NULL", 3).row(&mut c).await.unwrap();
            (r.get(0).unwrap(), r.get(1).unwrap())
        };
        assert!(yes && none.is_none());
        let err = q!("SELECT 1 FROM projects WHERE slug = 'nope'").row(&mut c).await.unwrap_err();
        assert!(crate::sql::is_not_found(&err));
        assert_eq!(q!("SELECT slug FROM projects WHERE slug = 'nope'").opt_one::<String>(&mut c).await.unwrap(), None);
        // A transaction dropped without commit leaves nothing; a savepoint inside one that commits
        // is undone alone.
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
        db.call(|c| {
            c.execute("INSERT INTO projects (slug, name, created_at) VALUES ('p', 'P', 0)", [])?;
            Ok(())
        })
        .await
        .unwrap();
        // Hold several connections at once so the pool opens new ones.
        let futs =
            (0..8).map(|_| {
                let db = db.clone();
                async move {
                    db.call(|c| Ok(c.query_row("SELECT count(*) FROM projects", [], |r| r.get::<_, i64>(0))?)).await
                }
            });
        for n in futures::future::join_all(futs).await {
            assert_eq!(n.unwrap(), 1);
        }
    }

    #[test]
    fn reopening_keeps_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flow.db");
        Db::open(&path).unwrap();
        let db = Db::open(&path).unwrap();
        let v: i64 = db.call_blocking(|c| Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?)).unwrap();
        assert_eq!(v as usize, MIGRATIONS.len());
    }

    /// The PRs migration on a database from before it: Merge buttons from before PRs were merged
    /// on GitHub can't be pressed any more (D-294, 03-2), and the tags kept are those of the
    /// project's repository (03-4).
    #[test]
    fn upgrading_withdraws_old_merge_buttons_and_keeps_tags_with_their_repository() {
        let ours = MIGRATIONS.iter().position(|m| m.starts_with("-- Pull requests and tags")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut c = open_connection(&dir.path().join("flow.db")).unwrap();
        for sql in &MIGRATIONS[..ours] {
            c.execute_batch(sql).unwrap();
        }
        c.execute_batch(&format!(
            "PRAGMA user_version = {ours};
             INSERT INTO projects (slug, name, created_at, repo) VALUES ('v', 'V', 0, 'o/a');
             INSERT INTO records (project_id, kind, number, title, state, author, created_at, updated_at)
               VALUES (1, 'pr', 48, 'PR 48', 'open', 'v', 0, 0);
             INSERT INTO actions (record_id, label, kind, command, added_by, created_at, state) VALUES
               (1, 'Merge', 'merge', 'gh pr merge 48 -R o/a --merge --delete-branch', 'agentflow', 0, 'waiting'),
               (1, 'Merge', 'merge', 'gh pr merge 48 -R o/a --merge --delete-branch', 'agentflow', 0, 'done'),
               (1, 'Deploy', 'other', 'make deploy', 'v', 0, 'waiting');
             INSERT INTO repo_tags (project_id, name, at) VALUES (1, 'v0.1.0', 1);"
        ))
        .unwrap();
        migrate(&mut c).unwrap();
        let states: Vec<String> = c
            .prepare("SELECT state FROM actions ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(states, ["withdrawn", "done", "waiting"], "only the old Merge that could still be pressed");
        assert_eq!(crate::prs::sync::repo_tags(&c, 1, 8).unwrap().1, 1, "o/a's tag");
        c.execute("UPDATE projects SET repo = 'o/b' WHERE id = 1", []).unwrap();
        assert_eq!(crate::prs::sync::repo_tags(&c, 1, 8).unwrap().1, 0, "o/a's tag isn't o/b's");
    }

    /// Two writers at once: a transaction that reads before it writes waits for the other one.
    /// A deferred transaction failed with "database is locked" when another write landed between
    /// its read and its write, and busy_timeout doesn't help there.
    #[test]
    fn a_transaction_that_reads_first_waits_for_another_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flow.db");
        Db::open(&path).unwrap();
        let (mut a, b) = (open_connection(&path).unwrap(), open_connection(&path).unwrap());
        let (read, go) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || -> anyhow::Result<()> {
            let tx = a.transaction()?;
            tx.query_row("SELECT count(*) FROM projects", [], |r| r.get::<_, i64>(0))?;
            read.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
            tx.execute("INSERT INTO projects (slug, name, created_at) VALUES ('a', 'A', 0)", [])?;
            tx.commit()?;
            Ok(())
        });
        go.recv().unwrap();
        b.execute("INSERT INTO projects (slug, name, created_at) VALUES ('b', 'B', 0)", []).unwrap();
        writer.join().unwrap().unwrap();
        let n: i64 = b.query_row("SELECT count(*) FROM projects", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
    }

    /// A write that fails halfway leaves nothing; one that returns Ok is committed.
    #[tokio::test]
    async fn a_write_is_all_or_nothing() {
        let db = Db::open_memory();
        let add = "INSERT INTO projects (slug, name, created_at) VALUES (?1, ?1, 0)";
        let failed = db
            .write(move |tx| {
                tx.execute(add, ["a"])?;
                anyhow::ensure!(!tx.is_autocommit(), "a write is a transaction");
                tx.execute(add, ["a"])?; // the slug is taken: this one fails
                Ok(())
            })
            .await;
        assert!(failed.is_err());
        let count = |db: &Db| {
            db.call_blocking(|c| Ok(c.query_row("SELECT count(*) FROM projects", [], |r| r.get::<_, i64>(0))?))
        };
        assert_eq!(count(&db).unwrap(), 0, "the first insert was rolled back");
        db.write(move |tx| Ok(tx.execute(add, ["a"])?)).await.unwrap();
        assert_eq!(count(&db).unwrap(), 1);
        // `atomic` inside a write joins it; alone, it's a transaction of its own.
        let joined: anyhow::Result<()> = db.write_blocking(|tx| {
            atomic(tx, |c| anyhow::Ok(c.execute(add, ["b"])?))?;
            anyhow::bail!("refused after all")
        });
        assert!(joined.is_err());
        assert_eq!(count(&db).unwrap(), 1, "the caller's rollback took the inner unit with it");
        db.call_blocking(|c| atomic(c, |c| anyhow::Ok(c.execute(add, ["b"])?))).unwrap();
        assert_eq!(count(&db).unwrap(), 2);
    }

    /// The server and a CLI command opening an old database at the same moment: each migration
    /// runs once. Both used to read the version first and run the same migration ("duplicate
    /// column name" for the one that lost).
    #[test]
    fn two_processes_migrating_at_once_take_turns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flow.db");
        let conns: Vec<Connection> = (0..3).map(|_| open_connection(&path).unwrap()).collect();
        let start = std::sync::Arc::new(std::sync::Barrier::new(conns.len()));
        let threads: Vec<_> = conns
            .into_iter()
            .map(|mut c| {
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    migrate(&mut c)
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap().unwrap();
        }
        let c = open_connection(&path).unwrap();
        let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v as usize, MIGRATIONS.len());
    }
}
