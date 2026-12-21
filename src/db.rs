//! The database, through sqlx (M25, D-316): SQLite in WAL mode by default, or Postgres, MySQL or
//! MariaDB at a URL (`[database]` in the config, D-312). Writers take turns on every database:
//! SQLite's own write lock (busy timeout, transactions IMMEDIATE), an advisory lock on Postgres, a
//! row lock on MySQL (`crate::sql::Dialect::take_write_turn`). That is plenty for
//! about 15 agents and one owner, and code that reads before it writes needn't care which
//! database it runs on. Queries go through `crate::sql`; `run` hands a closure a connection from
//! the pool, `run_write` one in a transaction.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use sqlx::AssertSqlSafe;

use crate::q;
use crate::sql::{Conn, Dialect};

/// Where the data lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A SQLite file, made when missing.
    Sqlite(PathBuf),
    /// A database on a server, its password in the URL.
    Server { url: String, dialect: Dialect },
}

impl Target {
    /// `[database] url`, with the password from `password_file` when there is one.
    pub fn parse(url: &str, password: Option<&str>) -> anyhow::Result<Target> {
        let mut u = url::Url::parse(url).context("[database] url isn't a URL")?;
        let dialect = match u.scheme() {
            "sqlite" => {
                if password.is_some() {
                    anyhow::bail!("[database] password_file is for a database server, not a SQLite file");
                }
                let path = PathBuf::from(u.path());
                if !path.is_absolute() || u.path() == "/" {
                    anyhow::bail!(
                        "[database] url: a SQLite file needs its whole path, as sqlite:///srv/agentflow/flow.db"
                    );
                }
                return Ok(Target::Sqlite(path));
            }
            "postgres" | "postgresql" => Dialect::Postgres,
            "mysql" => Dialect::Mysql,
            "mariadb" => {
                // The same protocol; sqlx knows it as mysql://.
                u = url::Url::parse(&format!("mysql{}", &url["mariadb".len()..])).context("[database] url")?;
                Dialect::Mysql
            }
            other => anyhow::bail!(
                "[database] url: {other}:// isn't a database AgentFlow knows (postgres://, mysql://, mariadb:// or sqlite://)"
            ),
        };
        if let Some(p) = password {
            u.set_password(Some(p)).map_err(|()| anyhow::anyhow!("[database] url can't take a password"))?;
        }
        Ok(Target::Server { url: u.into(), dialect })
    }

    pub fn dialect(&self) -> Dialect {
        match self {
            Target::Sqlite(_) => Dialect::Sqlite,
            Target::Server { dialect, .. } => *dialect,
        }
    }

    /// For logs and messages: the URL without its password.
    pub fn describe(&self) -> String {
        match self {
            Target::Sqlite(p) => p.display().to_string(),
            Target::Server { url, .. } => match url::Url::parse(url) {
                Ok(mut u) => {
                    if u.password().is_some() {
                        let _ = u.set_password(Some("…"));
                    }
                    u.into()
                }
                Err(_) => "(a database URL)".into(),
            },
        }
    }
}

impl From<&Path> for Target {
    fn from(p: &Path) -> Target {
        Target::Sqlite(p.to_owned())
    }
}
impl From<&PathBuf> for Target {
    fn from(p: &PathBuf) -> Target {
        Target::Sqlite(p.clone())
    }
}
impl From<PathBuf> for Target {
    fn from(p: PathBuf) -> Target {
        Target::Sqlite(p)
    }
}
impl From<&Target> for Target {
    fn from(t: &Target) -> Target {
        t.clone()
    }
}

/// Schema migrations, applied in order. `PRAGMA user_version` holds how many have run (on a
/// database server, the table `schema_version`).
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
    include_str!("../migrations/040_portable_names.sql"),
    include_str!("../migrations/041_login_link_ids.sql"),
    include_str!("../migrations/042_event_about.sql"),
    include_str!("../migrations/043_push_tag_label.sql"),
    include_str!("../migrations/044_project_builders.sql"),
];

/// A database server (Postgres, MySQL) starts at the schema SQLite has after this many
/// migrations, made in one go from its baseline; later migrations run on it as on SQLite.
const SERVER_BASELINE: usize = 41;
const POSTGRES_BASELINE: &str = include_str!("../migrations/postgres/041_baseline.sql");
const MYSQL_BASELINE: &str = include_str!("../migrations/mysql/041_baseline.sql");

/// What every MySQL connection sets first: names in double quotes (as SQLite and Postgres write
/// them), a backslash that is only a backslash (the searches' `ESCAPE '\'`), and reads that see
/// what was committed before each statement, as on Postgres, and group_concat as long as SQLite's
/// (MySQL cuts it at 1024 bytes). sqlx adds `||` as concatenation.
const MYSQL_SESSION: &str = "SET SESSION sql_mode = CONCAT(@@sql_mode, ',ANSI_QUOTES,NO_BACKSLASH_ESCAPES'); \
                             SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED; \
                             SET SESSION group_concat_max_len = 16777216;";
/// Later migrations whose SQLite SQL doesn't fit a database server, by number: their variant
/// for it.
const SERVER_MIGRATIONS: &[(usize, &str)] = &[];

const POOL_SIZE: u32 = 6;

#[derive(Clone)]
pub struct Db {
    inner: Arc<Inner>,
}

struct Inner {
    target: Target,
    /// Made when first used: sqlx needs the async runtime for it, and a test's `Db` may be made
    /// before.
    pool: tokio::sync::OnceCell<sqlx::AnyPool>,
    /// A test's database, removed when the last handle goes (after the pool, declared above).
    #[cfg(test)]
    _scratch: Option<test_db::Scratch>,
}

impl Db {
    /// Opens the database (a SQLite file is made when missing) and brings its schema up to date.
    pub async fn open(target: impl Into<Target>) -> anyhow::Result<Self> {
        let target = target.into();
        if let Target::Sqlite(path) = &target
            && let Some(dir) = path.parent()
        {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            restrict_permissions(dir);
        }
        let db = Self::at(target);
        {
            let mut c = db.conn().await?;
            if let Target::Sqlite(_) = db.inner.target {
                wal(&mut c).await?;
            }
            migrate(&mut c).await?;
        }
        if let Target::Sqlite(path) = &db.inner.target {
            restrict_permissions(path);
        }
        Ok(db)
    }

    fn at(target: Target) -> Self {
        Self {
            inner: Arc::new(Inner {
                target,
                pool: tokio::sync::OnceCell::new(),
                #[cfg(test)]
                _scratch: None,
            }),
        }
    }

    pub fn target(&self) -> &Target {
        &self.inner.target
    }

    /// A connection from the pool.
    pub async fn conn(&self) -> anyhow::Result<sqlx::pool::PoolConnection<sqlx::Any>> {
        let target = &self.inner.target;
        let pool = self.inner.pool.get_or_try_init(|| async move { pool(target) }).await?;
        pool.acquire().await.with_context(|| format!("no connection to the database at {}", target.describe()))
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
        let d = Dialect::of(&conn);
        let mut tx = sqlx::Transaction::begin(conn, Some(d.begin().into_sql_str())).await?;
        d.take_write_turn(&mut tx).await?;
        Ok(tx)
    }

    /// A database of its own for a test: a copy of one migrated once per test run. SQLite in a
    /// temporary folder, or with `AGENTFLOW_TEST_DATABASE=postgres://…` a database of its own on
    /// that server (see `test_db`).
    #[cfg(test)]
    pub fn open_memory() -> Self {
        let (target, scratch) = test_db::fresh();
        Self { inner: Arc::new(Inner { target, pool: tokio::sync::OnceCell::new(), _scratch: Some(scratch) }) }
    }

    /// Closes the pool's connections (a test's template before it's copied).
    #[cfg(test)]
    async fn close(&self) {
        if let Some(p) = self.inner.pool.get() {
            p.close().await;
        }
    }
}

/// One connection of its own, outside the pool, to a database that exists: read-only for what
/// reads beside the server without ever migrating (`agentflow export`).
pub async fn connect(target: &Target, read_only: bool) -> anyhow::Result<sqlx::AnyConnection> {
    use sqlx::Connection as _;
    sqlx::any::install_default_drivers();
    let url = match target {
        Target::Sqlite(path) => format!("sqlite://{}?mode={}", path.display(), if read_only { "ro" } else { "rw" }),
        Target::Server { url, .. } => url.clone(),
    };
    let mut c = sqlx::AnyConnection::connect(&url).await.with_context(|| format!("opening {}", target.describe()))?;
    match target.dialect() {
        Dialect::Sqlite => {
            q!("PRAGMA busy_timeout = 10000").rows(&mut c).await?;
        }
        Dialect::Postgres if read_only => {
            q!("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY").exec(&mut c).await?;
        }
        Dialect::Postgres => {}
        Dialect::Mysql => {
            sqlx::raw_sql(MYSQL_SESSION).execute(&mut c).await?;
            if read_only {
                q!("SET SESSION TRANSACTION READ ONLY").exec(&mut c).await?;
            }
        }
    }
    Ok(c)
}

/// Runs `f` to the end from code that isn't async (the command line), on a thread and runtime of
/// its own, so it works whether or not the caller is inside a runtime.
pub fn blocking<T: Send + 'static>(f: impl Future<Output = anyhow::Result<T>> + Send + 'static) -> anyhow::Result<T> {
    std::thread::spawn(move || tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(f))
        .join()
        .map_err(|_| anyhow::anyhow!("the database thread panicked"))?
}

/// sqlx's pool on the database, connecting when first used. WAL is a SQLite file's own mode, set
/// when `open` first ran.
fn pool(target: &Target) -> anyhow::Result<sqlx::AnyPool> {
    sqlx::any::install_default_drivers();
    let options = sqlx::any::AnyPoolOptions::new().max_connections(POOL_SIZE);
    let pool = match target {
        Target::Sqlite(path) => options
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
            .connect_lazy(&format!("sqlite://{}?mode=rwc", path.display()))?,
        Target::Server { url, dialect: Dialect::Mysql } => options
            .after_connect(|c, _| {
                Box::pin(async move {
                    use sqlx::Executor as _;
                    c.execute(MYSQL_SESSION).await?;
                    Ok(())
                })
            })
            .connect_lazy(url)?,
        Target::Server { url, .. } => options.connect_lazy(url)?,
    };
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
    let v: i64 = match Dialect::of(c) {
        Dialect::Sqlite => q!("PRAGMA user_version").one(c).await?,
        _ => q!("SELECT coalesce(max(version), 0) FROM schema_version").one(c).await?,
    };
    Ok(v as usize)
}

async fn set_schema_version(c: &mut Conn, v: usize) -> anyhow::Result<()> {
    match Dialect::of(c) {
        Dialect::Sqlite => {
            sqlx::raw_sql(AssertSqlSafe(format!("PRAGMA user_version = {v}"))).execute(&mut *c).await?;
        }
        _ => {
            q!("DELETE FROM schema_version").exec(c).await?;
            q!("INSERT INTO schema_version (version) VALUES (?1)", v as i64).exec(c).await?;
        }
    }
    Ok(())
}

/// The SQL that brings a database from `done` migrations to the next version, and that version.
fn next_migration(d: Dialect, done: usize) -> anyhow::Result<Option<(&'static str, usize)>> {
    if d == Dialect::Sqlite || done >= SERVER_BASELINE {
        let sql = SERVER_MIGRATIONS.iter().find(|(n, _)| d != Dialect::Sqlite && *n == done + 1).map(|(_, s)| *s);
        return Ok(MIGRATIONS.get(done).map(|m| (sql.unwrap_or(m), done + 1)));
    }
    match (d, done) {
        (Dialect::Postgres, 0) => Ok(Some((POSTGRES_BASELINE, SERVER_BASELINE))),
        (Dialect::Mysql, 0) => Ok(Some((MYSQL_BASELINE, SERVER_BASELINE))),
        _ => anyhow::bail!("schema {done} on {d:?}: a database server starts at {SERVER_BASELINE}"),
    }
}

async fn migrate(c: &mut Conn) -> anyhow::Result<()> {
    let d = Dialect::of(c);
    if d != Dialect::Sqlite {
        q!("CREATE TABLE IF NOT EXISTS schema_version (version BIGINT NOT NULL)").exec(c).await?;
    }
    if d == Dialect::Mysql {
        // The row writers lock to take turns (`Dialect::take_write_turn`).
        q!("CREATE TABLE IF NOT EXISTS write_turn (id BIGINT NOT NULL PRIMARY KEY)").exec(c).await?;
        q!("INSERT INTO write_turn (id) VALUES (1) ON CONFLICT DO NOTHING").exec(c).await?;
    }
    // Up to date (every start but the first after an update): no write lock needed.
    if schema_version(c).await? == MIGRATIONS.len() {
        return Ok(());
    }
    if d == Dialect::Mysql {
        // MySQL commits before every change to the schema, which ends the transaction and its
        // write turn: migrations take turns on a lock of the connection's instead.
        let got: Option<i64> = q!("SELECT GET_LOCK('agentflow_migrate', 600)").one(c).await?;
        anyhow::ensure!(got == Some(1), "waited 10 minutes for another process's migration");
        let out = migrate_steps(c, d).await;
        q!("SELECT RELEASE_LOCK('agentflow_migrate')").rows(c).await?;
        return out;
    }
    migrate_steps(c, d).await
}

async fn migrate_steps(c: &mut Conn, d: Dialect) -> anyhow::Result<()> {
    loop {
        // The version is read inside the transaction that runs the next migration, which holds
        // the write turn: two processes opening an old database at once (the server and a CLI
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
        let Some((sql, version)) = next_migration(d, done)? else { return Ok(()) };
        sqlx::raw_sql(AssertSqlSafe(sql)).execute(&mut *tx).await.with_context(|| format!("migration {version}"))?;
        set_schema_version(&mut tx, version).await?;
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

/// Tests' databases: SQLite files copied from one migrated once, or with
/// `AGENTFLOW_TEST_DATABASE` set to a database server, a database per test on it, for a user
/// that may create databases. On Postgres (`postgres://user:pw@host/postgres`) each is made from a
/// template database migrated once and kept for the next run while the migrations stay the same;
/// MySQL and MariaDB (`mysql://root:pw@host/mysql`) have no templates, and each starts from the
/// baseline.
#[cfg(test)]
mod test_db {
    use super::*;

    pub enum Scratch {
        Dir(#[allow(dead_code)] tempfile::TempDir),
        Server { admin: String, name: String },
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            if let Scratch::Server { admin, name } = self {
                let (admin, name) = (admin.clone(), name.clone());
                let _ = blocking(async move {
                    if admin.starts_with("postgres") {
                        return on_admin(&admin, &format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await;
                    }
                    // MySQL: the pool's connections first, as Postgres's FORCE ends them. One whose
                    // transaction was dropped keeps its locks until it's used again, and DROP
                    // DATABASE would wait for them.
                    use sqlx::Connection as _;
                    sqlx::any::install_default_drivers();
                    let mut c = sqlx::AnyConnection::connect(&admin).await?;
                    let ids: Vec<i64> = q!(
                        "SELECT CAST(id AS SIGNED) FROM information_schema.processlist WHERE db = ?1 AND id != CONNECTION_ID()",
                        &name
                    )
                    .col(&mut c)
                    .await?;
                    for id in ids {
                        let _ = sqlx::raw_sql(AssertSqlSafe(format!("KILL {id}"))).execute(&mut c).await;
                    }
                    sqlx::raw_sql(AssertSqlSafe(format!("DROP DATABASE IF EXISTS {name}"))).execute(&mut c).await?;
                    c.close().await?;
                    Ok(())
                });
            }
        }
    }

    async fn on_admin(admin: &str, sql: &str) -> anyhow::Result<()> {
        use sqlx::Connection as _;
        sqlx::any::install_default_drivers();
        let mut c = sqlx::AnyConnection::connect(admin).await?;
        sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).execute(&mut c).await?;
        c.close().await?;
        Ok(())
    }

    fn with_db(admin: &str, name: &str) -> String {
        let mut u = url::Url::parse(admin).expect("AGENTFLOW_TEST_DATABASE is a URL");
        u.set_path(name);
        u.into()
    }

    pub fn fresh() -> (Target, Scratch) {
        match std::env::var("AGENTFLOW_TEST_DATABASE") {
            Ok(admin) if admin.starts_with("mysql") || admin.starts_with("mariadb") => mysql(admin),
            Ok(admin) if !admin.is_empty() => server(admin),
            _ => sqlite(),
        }
    }

    fn mysql(admin: String) -> (Target, Scratch) {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let name = format!("af_t_{}_{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let (a, n) = (admin.clone(), name.clone());
        blocking(async move { on_admin(&a, &format!("CREATE DATABASE {n}")).await }).unwrap();
        let Ok(Target::Server { url, dialect }) = Target::parse(&with_db(&admin, &name), None) else {
            panic!("AGENTFLOW_TEST_DATABASE isn't a MySQL URL")
        };
        let target = Target::Server { url, dialect };
        let t = target.clone();
        blocking(async move {
            let db = Db::open(t).await?;
            db.close().await;
            Ok(())
        })
        .unwrap();
        (target, Scratch::Server { admin, name })
    }

    fn sqlite() -> (Target, Scratch) {
        static TEMPLATE: std::sync::OnceLock<(tempfile::TempDir, PathBuf)> = std::sync::OnceLock::new();
        let (_, template) = TEMPLATE.get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("template.db");
            let p = path.clone();
            blocking(async move {
                let db = Db::open(&p).await?;
                let mut c = db.conn().await?;
                q!("PRAGMA wal_checkpoint(TRUNCATE)").rows(&mut c).await?;
                drop(c);
                db.close().await;
                Ok(())
            })
            .unwrap();
            (dir, path)
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flow.db");
        std::fs::copy(template, &path).unwrap();
        (Target::Sqlite(path), Scratch::Dir(dir))
    }

    fn server(admin: String) -> (Target, Scratch) {
        static TEMPLATE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let template = TEMPLATE.get_or_init(|| {
            // Named after the schema it holds: a run with other migrations makes its own.
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for m in MIGRATIONS.iter().chain([&POSTGRES_BASELINE]).chain(SERVER_MIGRATIONS.iter().map(|(_, s)| s)) {
                for b in m.bytes() {
                    h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
                }
            }
            let name = format!("af_test_{h:016x}");
            let (admin, n) = (admin.clone(), name.clone());
            blocking(async move {
                use sqlx::Connection as _;
                sqlx::any::install_default_drivers();
                let mut c = sqlx::AnyConnection::connect(&admin).await?;
                q!("SELECT pg_advisory_lock(?1)", 0x4146_0002_i64).exec(&mut c).await?;
                let there: i64 = q!("SELECT count(*) FROM pg_database WHERE datname = ?1", &n).one(&mut c).await?;
                if there == 0 {
                    let making = format!("{n}_making");
                    sqlx::raw_sql(AssertSqlSafe(format!("DROP DATABASE IF EXISTS {making} WITH (FORCE)")))
                        .execute(&mut c)
                        .await?;
                    sqlx::raw_sql(AssertSqlSafe(format!("CREATE DATABASE {making}"))).execute(&mut c).await?;
                    let db =
                        Db::open(Target::Server { url: with_db(&admin, &making), dialect: Dialect::Postgres }).await?;
                    db.close().await;
                    drop(db);
                    sqlx::raw_sql(AssertSqlSafe(format!("ALTER DATABASE {making} RENAME TO {n}")))
                        .execute(&mut c)
                        .await?;
                }
                c.close().await?;
                Ok(())
            })
            .unwrap();
            name
        });
        let name = format!("af_t_{}_{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let (a, n, t) = (admin.clone(), name.clone(), template.clone());
        blocking(async move { on_admin(&a, &format!("CREATE DATABASE {n} TEMPLATE {t}")).await }).unwrap();
        let target = Target::Server { url: with_db(&admin, &name), dialect: Dialect::Postgres };
        (target, Scratch::Server { admin, name })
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
        let db = Db::at(dir.path().join("flow.db").into());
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
        assert_eq!(crate::prs::project_tags(&mut c, 1).await.unwrap().len(), 1, "o/a's tag");
        q!("UPDATE projects SET repo = 'o/b' WHERE id = 1").exec(&mut c).await.unwrap();
        assert_eq!(crate::prs::project_tags(&mut c, 1).await.unwrap().len(), 0, "o/a's tag isn't o/b's");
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
