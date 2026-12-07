//! SQLite access. A handful of connections in WAL mode, used from blocking threads so a slow query
//! never stalls the async runtime. Writers queue on SQLite's own lock (busy timeout, transactions
//! IMMEDIATE), which is plenty for about 15 agents and one owner.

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
    /// A test's in-memory database lives while this connection is open; never handed out.
    #[cfg(test)]
    _keep: Option<Mutex<Connection>>,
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
                #[cfg(test)]
                _keep: None,
            }),
        })
    }

    /// An in-memory database for tests. Shared cache, so every pooled connection sees the same data.
    #[cfg(test)]
    pub fn open_memory() -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "file:agentflow-test-{}-{}?mode=memory&cache=shared",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        );
        let mut first = open_connection(Path::new(&name)).unwrap();
        migrate(&mut first).unwrap();
        // Keep one connection open for the database's lifetime: a shared in-memory database
        // disappears when its last connection closes. Outside the pool: a call whose request was
        // dropped (a test's client gave up) closes the connection it had, and the pool only opens
        // one when it's empty, so the one kept there went the same way and the tables with it.
        let keep = open_connection(Path::new(&name)).unwrap();
        Self {
            inner: Arc::new(Inner {
                path: name.into(),
                idle: Mutex::new(vec![first]),
                permits: Semaphore::new(POOL_SIZE),
                _keep: Some(Mutex::new(keep)),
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
        assert_eq!(crate::prs::repo_tags(&c, 1, 8).unwrap().1, 1, "o/a's tag");
        c.execute("UPDATE projects SET repo = 'o/b' WHERE id = 1", []).unwrap();
        assert_eq!(crate::prs::repo_tags(&c, 1, 8).unwrap().1, 0, "o/a's tag isn't o/b's");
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
