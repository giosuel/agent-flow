//! Nightly local backup and Markdown export (the owner, 2026-11-11: "backup local for now").
//!
//! Once a day AgentFlow copies its database to `<data_dir>/backups/flow-<date>.db` (SQLite's
//! VACUUM INTO: a consistent copy while it keeps running) and checks the copy, keeping the last 30,
//! and writes every project as a Markdown file to `<data_dir>/export/<slug>.md`, readable without
//! AgentFlow. Beside each copy, `files-<date>/` holds the notes and screenshots it points at
//! (hard links: no extra space on the same disk) and `vapid.key`. Build archives and the log
//! archive are left out: builds are large and each names the commit it can be built from again.
//! `secret.key` is left out on purpose (src/secrets.rs): a backup alone never reveals the GitHub
//! tokens; it is kept apart, see the self-hosting docs. `agentflow restore` puts a backup back.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::records::{self, Kind, Record};
use crate::util::fmt_utc;

/// Daily backups kept.
pub const KEEP: usize = 30;
/// Backups made on request (`agentflow backup`, `flow backup`) kept, apart from the daily ones.
pub const KEEP_NAMED: usize = 20;

/// The data folder's files a backup keeps beside its database copy.
const FILE_DIRS: [&str; 2] = ["notes", "screenshots"];
/// Keys a backup keeps: without `vapid.key` every push subscription is dead. Not `secret.key`.
const KEY_FILES: [&str; 1] = ["vapid.key"];
/// A daily backup's name; the others are longer.
const DAILY: usize = "flow-2026-01-01.db".len();

/// Today's backup, unless it exists already. Returns its path when one was made.
pub fn backup(conn: &Connection, data_dir: &Path, date: &str) -> anyhow::Result<Option<PathBuf>> {
    let dir = data_dir.join("backups");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("flow-{date}.db"));
    if path.exists() {
        return Ok(None);
    }
    make(conn, data_dir, &dir, &path)?;
    prune(&dir);
    Ok(Some(path))
}

/// A backup on request (`agentflow backup`, e.g. before an install; the owner, 2026-11-17: "a
/// script (or a small server cli) that backs up the database that is shipped with agentflow"):
/// `backups/flow-<date>-<time>-<what>.db`, mode 600, with its files. The database is opened
/// read-only, so the program that makes it never migrates it (an install runs the new program
/// before the old server stops). The newest 20 of these are kept, apart from the daily ones.
pub fn backup_named(data_dir: &Path, db_path: &Path, what: &str) -> anyhow::Result<PathBuf> {
    let what: String = what
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '-' })
        .take(60)
        .collect();
    let conn =
        Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    let dir = data_dir.join("backups");
    std::fs::create_dir_all(&dir)?;
    let stamp = stamp();
    let path = dir.join(if what.is_empty() { format!("flow-{stamp}.db") } else { format!("flow-{stamp}-{what}.db") });
    make(&conn, data_dir, &dir, &path)?;
    prune(&dir);
    Ok(path)
}

/// "2026-11-17-1230" in UTC.
fn stamp() -> String {
    let t = time::OffsetDateTime::from_unix_timestamp_nanos(crate::util::now_ms() as i128 * 1_000_000)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    t.format(time::macros::format_description!("[year]-[month]-[day]-[hour][minute]")).unwrap_or_default()
}

/// The folder of a backup's files: `files-<date>` beside `flow-<date>.db`.
fn files_of(db: &Path) -> Option<PathBuf> {
    let name = db.file_name()?.to_str()?;
    let stem = name.strip_prefix("flow-")?.strip_suffix(".db")?;
    Some(db.with_file_name(format!("files-{stem}")))
}

/// Keeps the newest daily backups and the newest others, each with its files folder, so backups
/// never pile up on the disk shared with production.
fn prune(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut all: Vec<String> = rd
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("flow-") && n.ends_with(".db"))
        .collect();
    all.sort();
    let (daily, named): (Vec<String>, Vec<String>) = all.into_iter().partition(|n| n.len() == DAILY);
    for (list, keep) in [(daily, KEEP), (named, KEEP_NAMED)] {
        let excess = list.len().saturating_sub(keep);
        for old in &list[..excess] {
            let path = dir.join(old);
            let _ = std::fs::remove_file(&path);
            if let Some(files) = files_of(&path) {
                let _ = std::fs::remove_dir_all(files);
            }
        }
    }
}

/// The database copy and then its files; the copy gets its name last, so a backup that is there
/// is whole.
fn make(conn: &Connection, data_dir: &Path, dir: &Path, path: &Path) -> anyhow::Result<()> {
    let owner = std::fs::metadata(data_dir).ok();
    let tmp = copy_into(conn, dir, path)?;
    own_like(&tmp, owner.as_ref());
    let files = files_of(path).context("a backup is named flow-<…>.db")?;
    let done = copy_files(data_dir, &files, owner.as_ref())
        .and_then(|_| std::fs::rename(&tmp, path).with_context(|| format!("naming {}", path.display())));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_dir_all(&files);
    }
    done
}

/// A consistent copy (SQLite's VACUUM INTO, fine while the server writes), mode 600, checked
/// whole. Returns it under its temporary name.
fn copy_into(conn: &Connection, dir: &Path, path: &Path) -> anyhow::Result<PathBuf> {
    let size: i64 =
        conn.query_row("SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()", [], |r| r.get(0))?;
    room_for(dir, size as u64).context("not backing up")?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("flow.db");
    let tmp = dir.join(format!(".{name}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    conn.execute("VACUUM INTO ?1", [tmp.to_string_lossy()])?;
    // Only the server's user reads it, whatever the umask of whoever ran the backup.
    std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    if let Err(e) = check(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(tmp)
}

/// The disk is shared with production: a copy needs room for itself and 5 GB to spare.
fn room_for(dir: &Path, bytes: u64) -> anyhow::Result<()> {
    let free = rustix::fs::statvfs(dir).map(|s| s.f_bavail.saturating_mul(s.f_frsize)).unwrap_or(0);
    if free < bytes + 5 * 1024 * 1024 * 1024 {
        bail!("{} GB free on the disk is too little: a copy needs its size and 5 GB to spare", free >> 30);
    }
    Ok(())
}

/// Checks all of a database copy of ours: a backup that doesn't open is no backup. Returns its
/// schema version. Opened to write (never to create), so closing it leaves no -wal or -shm beside
/// it, whatever journal mode the copy has.
pub fn check(path: &Path) -> anyhow::Result<i64> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    let result: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .with_context(|| format!("{} doesn't open as a database", path.display()))?;
    if result != "ok" {
        bail!("{} is damaged: {result}", path.display());
    }
    let tables: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name IN ('projects', 'records')",
        [],
        |r| r.get(0),
    )?;
    if tables != 2 {
        bail!("{} isn't an AgentFlow database", path.display());
    }
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

/// The notes and screenshots beside a backup, hard-linked: a stored file is never rewritten, only
/// replaced by a new one, so a link keeps it as it was, and takes no space on the same disk.
/// Copied when a link can't be made (another disk). `vapid.key` is copied.
fn copy_files(data_dir: &Path, to: &Path, owner: Option<&std::fs::Metadata>) -> anyhow::Result<()> {
    let name = to.file_name().and_then(|n| n.to_str()).unwrap_or("files");
    let tmp = to.with_file_name(format!(".{name}.tmp"));
    let _ = std::fs::remove_dir_all(&tmp);
    let made = (|| {
        make_dir(&tmp, owner)?;
        for d in FILE_DIRS {
            let from = data_dir.join(d);
            if from.is_dir() {
                link_tree(&from, &tmp.join(d), owner)?;
            }
        }
        for k in KEY_FILES {
            let from = data_dir.join(k);
            if from.is_file() {
                copy_private(&from, &tmp.join(k), owner)?;
            }
        }
        // Left by a backup of the same name that stopped before its database copy was named.
        let _ = std::fs::remove_dir_all(to);
        std::fs::rename(&tmp, to)?;
        anyhow::Ok(())
    })();
    if made.is_err() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    made.context("keeping the notes and screenshots with the backup")
}

/// A folder only the server's user opens.
fn make_dir(path: &Path, owner: Option<&std::fs::Metadata>) -> anyhow::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    own_like(path, owner);
    Ok(())
}

/// A folder's files linked (or copied) into `to`, folders made alike. Unfinished uploads
/// (`.incoming`) and anything that isn't a plain file or folder are left out.
fn link_tree(from: &Path, to: &Path, owner: Option<&std::fs::Metadata>) -> anyhow::Result<()> {
    make_dir(to, owner)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let name = e.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let (src, dst) = (e.path(), to.join(&name));
        let kind = e.file_type()?;
        if kind.is_dir() {
            link_tree(&src, &dst, owner)?;
        } else if kind.is_file() && std::fs::hard_link(&src, &dst).is_err() {
            room_for(to, e.metadata()?.len())?;
            std::fs::copy(&src, &dst).with_context(|| format!("copying {}", src.display()))?;
            own_like(&dst, owner);
        }
    }
    Ok(())
}

fn copy_private(from: &Path, to: &Path, owner: Option<&std::fs::Metadata>) -> anyhow::Result<()> {
    std::fs::copy(from, to).with_context(|| format!("copying {}", from.display()))?;
    std::fs::set_permissions(to, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    own_like(to, owner);
    Ok(())
}

/// What root writes (`sudo agentflow backup`, `restore`) goes to the data folder's owner, so the
/// server can read it, prune it, and use what was restored.
fn own_like(path: &Path, owner: Option<&std::fs::Metadata>) {
    use std::os::unix::fs::MetadataExt;
    if let Some(o) = owner
        && rustix::process::geteuid().is_root()
    {
        let _ = std::os::unix::fs::chown(path, Some(o.uid()), Some(o.gid()));
    }
}

/// AgentFlow answering on its address or on its admin socket means it runs: a restore under it
/// would be overwritten by the next write, or break it. The socket answers too when `listen` was
/// changed since the server started or its address is down.
pub fn refuse_if_running(listen: std::net::SocketAddr, admin_socket: &Path) -> anyhow::Result<()> {
    let answers = if std::net::TcpStream::connect_timeout(&listen, std::time::Duration::from_secs(2)).is_ok() {
        Some(listen.to_string())
    } else if std::os::unix::net::UnixStream::connect(admin_socket).is_ok() {
        Some(admin_socket.display().to_string())
    } else {
        None
    };
    if let Some(at) = answers {
        bail!("AgentFlow is running (it answers on {at}). {STOP_FIRST}");
    }
    Ok(())
}

const STOP_FIRST: &str =
    "Stop it first: sudo systemctl stop agentflow (as its own user) or systemctl --user stop agentflow";

/// Refuses while any process has the database open, whatever address it answers on (another
/// config, a server still starting): moved aside under it, its open connections would go on
/// writing into the kept file and its new ones into the restored one. In WAL mode every open
/// connection holds a shared lock on the file, so SQLite's exclusive lock tells. Getting it also
/// writes the -wal into the database, so the file that is kept is whole by itself. A database
/// that doesn't open at all is no reason to refuse: that is what a restore is for.
fn refuse_if_open(db_path: &Path) -> anyhow::Result<()> {
    if !db_path.is_file() {
        return Ok(());
    }
    let locked = (|| {
        let conn =
            Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.busy_timeout(std::time::Duration::from_secs(1))?;
        conn.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |_| Ok(()))?;
        conn.execute_batch("BEGIN EXCLUSIVE; ROLLBACK")
    })();
    match locked {
        Err(e)
            if matches!(
                e.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            ) =>
        {
            bail!("{} is open in another program, most likely AgentFlow. {STOP_FIRST}", db_path.display())
        }
        _ => Ok(()),
    }
}

/// What a restore did.
#[derive(Debug)]
pub struct Restored {
    /// Where the database it replaced was moved, with its -wal and -shm; None when there was none.
    pub before: Option<PathBuf>,
    /// The backup's files folder, when it had one and its notes, screenshots and keys were put back.
    pub files: Option<PathBuf>,
    /// Notes and screenshots the restored database names whose file isn't there, e.g. "vinculum N-4".
    pub missing: Vec<String>,
}

/// `agentflow restore <backup>`, with AgentFlow stopped: checks the backup, then puts it in place
/// of the database. What it replaces is kept as `<name>.before-restore-<time>`: the database with
/// its -wal and -shm (a -wal left beside another database would be applied to it), and, when the
/// backup has its files folder, the notes and screenshots folders and `vapid.key`, which come from
/// the backup instead. `secret.key` is never touched. An older backup is brought up to date when
/// AgentFlow starts.
pub fn restore(data_dir: &Path, db_path: &Path, from: &Path) -> anyhow::Result<Restored> {
    make_dir(data_dir, None)?;
    refuse_if_open(db_path)?;
    let owner = std::fs::metadata(data_dir).ok();
    let with = |p: &Path, suffix: &str| {
        let mut s = p.as_os_str().to_owned();
        s.push(suffix);
        PathBuf::from(s)
    };
    // Everything is made ready under temporary names first: the database copy, checked there (the
    // backup itself is never opened), and the backup's notes, screenshots and key. A damaged
    // backup or a full disk then leaves the data folder as it was, and what follows is renames.
    let tmp = data_dir.join(".flow.db.restore.tmp");
    let tmp_of = |name: &str| data_dir.join(format!(".{name}.restore.tmp"));
    let files = files_of(from).filter(|f| f.is_dir());
    // (the temporary name or None when the backup has none, its place): what comes from the backup.
    let mut ready: Vec<(Option<PathBuf>, PathBuf)> = Vec::new();
    let prepared = (|| -> anyhow::Result<()> {
        copy_private(from, &tmp, owner.as_ref())?;
        let schema = check(&tmp)?;
        if schema as usize > crate::db::MIGRATIONS.len() {
            bail!("{} is from a newer AgentFlow (schema {schema}); restore it with that version", from.display());
        }
        // On disk before it gets the database's name: a power cut must not leave an empty flow.db.
        std::fs::File::open(&tmp)?.sync_all()?;
        let Some(f) = &files else { return Ok(()) };
        for d in FILE_DIRS {
            let (src, part) = (f.join(d), tmp_of(d));
            // Left by a restore that was stopped.
            let _ = std::fs::remove_dir_all(&part);
            ready.push((src.is_dir().then(|| part.clone()), data_dir.join(d)));
            if src.is_dir() {
                link_tree(&src, &part, owner.as_ref())?;
            }
        }
        for k in KEY_FILES {
            let (src, dst, part) = (f.join(k), data_dir.join(k), tmp_of(k));
            if src.is_file() && std::fs::read(&src).ok() != std::fs::read(&dst).ok() {
                copy_private(&src, &part, owner.as_ref())?;
                ready.push((Some(part), dst));
            }
        }
        Ok(())
    })();
    if let Err(e) = prepared {
        let _ = std::fs::remove_file(&tmp);
        for d in FILE_DIRS {
            let _ = std::fs::remove_dir_all(tmp_of(d));
        }
        for k in KEY_FILES {
            let _ = std::fs::remove_file(tmp_of(k));
        }
        return Err(e.context(format!("not restoring {} (nothing was changed)", from.display())));
    }
    // One suffix for everything this restore moves aside, and one no earlier restore used.
    let mut names = vec![db_path.to_owned(), with(db_path, "-wal"), with(db_path, "-shm")];
    names.extend(FILE_DIRS.iter().chain(&KEY_FILES).map(|n| data_dir.join(n)));
    let base = format!(".before-restore-{}", stamp());
    let aside = (1..)
        .map(|n| if n == 1 { base.clone() } else { format!("{base}-{n}") })
        .find(|a| names.iter().all(|p| !with(p, a).exists()))
        .unwrap_or(base);
    let aside_of = |p: &Path| with(p, &aside);
    let before = db_path.exists().then(|| aside_of(db_path));
    let mut moved: Vec<String> = Vec::new();
    let mut swap = || {
        let mut put_aside = |p: &Path| {
            if p.symlink_metadata().is_ok() {
                std::fs::rename(p, aside_of(p)).with_context(|| format!("moving {} aside", p.display()))?;
                moved.push(format!("{} is now {}", p.display(), aside_of(p).display()));
            }
            anyhow::Ok(())
        };
        // The -wal and -shm go aside even without their database (it was removed by hand, or an
        // earlier restore stopped here): a -wal left beside the restored one would be applied to it.
        for p in &names[..3] {
            put_aside(p)?;
        }
        std::fs::rename(&tmp, db_path).with_context(|| format!("naming {}", db_path.display()))?;
        for (part, dst) in &ready {
            put_aside(dst)?;
            if let Some(part) = part {
                std::fs::rename(part, dst).with_context(|| format!("naming {}", dst.display()))?;
            }
        }
        anyhow::Ok(())
    };
    if let Err(e) = swap() {
        // Stopped between renames: nothing is lost, but the data folder is half the backup's.
        return Err(e.context(format!(
            "the restore of {} stopped midway. Moved so far: {}. Don't start AgentFlow on this; run the same \
             restore again to finish it",
            from.display(),
            if moved.is_empty() { "nothing".to_owned() } else { moved.join(", ") }
        )));
    }
    Ok(Restored { before, files, missing: missing_files(data_dir, db_path)? })
}

/// Notes and screenshots a database names whose file isn't in the data folder.
pub fn missing_files(data_dir: &Path, db_path: &Path) -> anyhow::Result<Vec<String>> {
    // AgentFlow is stopped: opened to write, so closing it leaves no -wal or -shm behind.
    let conn =
        Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    let mut stmt = conn.prepare(
        "SELECT p.slug, r.kind, r.number, coalesce(json_extract(r.data, '$.ext'), '')
         FROM records r JOIN projects p ON p.id = r.project_id
         WHERE r.kind IN ('note', 'screenshot') ORDER BY p.slug, r.kind, r.number",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?))
    })?;
    let mut missing = Vec::new();
    for row in rows {
        let (slug, kind, number, ext) = row?;
        // A text note has no file.
        if ext.is_empty() {
            continue;
        }
        let (path, letter) = if kind == "note" {
            (crate::notes::path(data_dir, &slug, number, &ext, 0), "N")
        } else {
            (crate::screenshots::path(data_dir, &slug, number, &ext), "S")
        };
        if !path.is_file() {
            missing.push(format!("{slug} {letter}-{number}"));
        }
    }
    Ok(missing)
}

fn record_md(out: &mut String, r: &Record) {
    let _ = writeln!(out, "### {} {} ({})\n", r.short_id(), r.title, r.state);
    let _ = writeln!(out, "_{} · {}_\n", r.author, fmt_utc(r.created_at));
    if !r.body.trim().is_empty() {
        let _ = writeln!(out, "{}\n", r.body.trim());
    }
    for (key, label) in [
        ("owner_words", "Owner's words"),
        ("answer_option_title", "Chosen"),
        ("answer", "Answer"),
        ("url", "Link"),
        ("tag", "Tag"),
        ("name", "Build"),
        ("estimate", "Estimate"),
    ] {
        let v = r.str(key);
        if !v.is_empty() {
            let _ = writeln!(out, "- {label}: {v}");
        }
    }
    if let Some(Value::Array(features)) = r.data.get("features") {
        for f in features {
            let _ = writeln!(out, "- Try: {}", f.get("title").and_then(Value::as_str).unwrap_or(""));
        }
    }
    out.push('\n');
}

/// One project as Markdown: its details, milestones and every record by kind.
pub fn project_md(conn: &Connection, p: &crate::projects::Project) -> anyhow::Result<String> {
    let mut out = String::new();
    let _ = writeln!(out, "# {}\n", p.name);
    if !p.description.is_empty() {
        let _ = writeln!(out, "{}\n", p.description);
    }
    for (label, v) in [("Repository", &p.repo), ("Checkout", &p.checkout), ("Status", &p.status)] {
        if !v.is_empty() {
            let _ = writeln!(out, "- {label}: {v}");
        }
    }
    out.push('\n');
    let ms = crate::projects::milestones(conn, p.id)?;
    if !ms.is_empty() {
        out.push_str("## Milestones\n\n");
        for m in &ms {
            let indent = if m.parent_id.is_some() { "  " } else { "" };
            let _ = writeln!(out, "{indent}- {} {} ({})", m.name, m.title, m.state);
        }
        out.push('\n');
    }
    let all = records::query(conn, &records::Query { project_id: Some(p.id), limit: 0, ..Default::default() })?;
    for kind in Kind::ALL {
        let mut list: Vec<&Record> = all.iter().filter(|r| r.kind == kind).collect();
        if list.is_empty() {
            continue;
        }
        list.sort_by_key(|r| r.number);
        let _ = writeln!(out, "## {}\n", kind.label());
        for r in list {
            record_md(&mut out, r);
        }
    }
    Ok(out)
}

/// Writes every project's Markdown; returns how many.
pub fn export(conn: &Connection, data_dir: &Path) -> anyhow::Result<usize> {
    let dir = data_dir.join("export");
    std::fs::create_dir_all(&dir)?;
    let list = crate::projects::list(conn)?;
    for p in &list {
        let tmp = dir.join(format!(".{}.md.tmp", p.slug));
        std::fs::write(&tmp, project_md(conn, p)?)?;
        std::fs::rename(&tmp, dir.join(format!("{}.md", p.slug)))?;
    }
    Ok(list.len())
}

/// Checks every hour whether today's backup exists, and makes it (with the export) if not.
pub fn spawn(state: crate::web::AppState) {
    let every = std::time::Duration::from_secs(3600);
    crate::background::supervise(state, "backup", Some(every), move |state, beat| async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let data = state.config.data_dir();
            let date = crate::util::fmt_date(crate::util::now_ms());
            let result = state
                .db
                .call(move |c| {
                    let made = backup(c, &data, &date)?;
                    // Exported apart from the backup, so a failed export is tried again next hour.
                    let marker = data.join("export").join(".last");
                    let exported = if std::fs::read_to_string(&marker).ok().as_deref() != Some(date.as_str()) {
                        let n = export(c, &data)?;
                        std::fs::write(&marker, &date)?;
                        n
                    } else {
                        0
                    };
                    Ok((made, exported))
                })
                .await;
            match result {
                Ok((Some(path), n)) => tracing::info!("backed up to {} and exported {n} projects", path.display()),
                Ok((None, n)) if n > 0 => tracing::info!("exported {n} projects"),
                Ok((None, _)) => {}
                Err(e) => tracing::warn!("backup: {e:#}"),
            }
            beat.round();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_named_backup_is_read_only_private_and_kept_apart_from_the_daily_ones() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("flow.db");
        drop(crate::db::Db::open(&db_path).unwrap());
        let a = backup_named(dir.path(), &db_path, "pre install/../x").unwrap();
        let name = a.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(name.starts_with("flow-") && name.ends_with("-pre-install-..-x.db") && !name.contains('/'), "{name}");
        assert_eq!(std::fs::metadata(&a).unwrap().permissions().mode() & 0o777, 0o600);
        let copy = Connection::open(&a).unwrap();
        let n: i64 =
            copy.query_row("SELECT count(*) FROM sqlite_master WHERE name = 'projects'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "a whole database");
    }

    #[test]
    fn backups_and_exports() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flow.db");
        let db = crate::db::Db::open(&path).unwrap();
        let d = dir.path().to_owned();
        db.call_blocking(move |c| {
            let p = crate::projects::create(c, "vinculum", "Vinculum", "t")?;
            records::create(
                c,
                p.id,
                "vinculum",
                records::NewRecord {
                    kind: Some(Kind::Decision),
                    title: "Tabs on the left".into(),
                    body: "Fits 11 categories.".into(),
                    ..Default::default()
                },
            )?;
            let made = backup(c, &d, "2026-11-11")?.unwrap();
            assert!(backup(c, &d, "2026-11-11")?.is_none(), "once a day");
            let copy = Connection::open(&made)?;
            let n: i64 = copy.query_row("SELECT count(*) FROM records", [], |r| r.get(0))?;
            assert_eq!(n, 1);
            for day in 1..=KEEP + 2 {
                backup(c, &d, &format!("2026-10-{day:02}"))?;
            }
            let names = |prefix: &str| -> Vec<String> {
                let mut v: Vec<String> = std::fs::read_dir(d.join("backups"))
                    .unwrap()
                    .filter_map(|e| e.unwrap().file_name().into_string().ok())
                    .filter(|n| n.starts_with(prefix))
                    .collect();
                v.sort();
                v
            };
            assert_eq!(names("flow-").len(), KEEP);
            assert_eq!(names("files-").len(), KEEP, "each with its files, pruned together");
            assert!(d.join("backups/flow-2026-11-11.db").exists(), "the newest stay");
            // Backups on request (`flow backup`'s are named by the minute) are kept apart and
            // pruned too, not left to pile up.
            for minute in 0..KEEP_NAMED + 5 {
                backup(c, &d, &format!("2026-11-30-12{minute:02}"))?;
            }
            assert_eq!(names("flow-").len(), KEEP + KEEP_NAMED);
            assert_eq!(names("files-").len(), KEEP + KEEP_NAMED);
            assert!(!names("flow-").contains(&"flow-2026-11-30-1204.db".to_owned()), "the oldest went");
            assert_eq!(export(c, &d)?, 1);
            let md = std::fs::read_to_string(d.join("export/vinculum.md"))?;
            assert!(
                md.starts_with("# Vinculum") && md.contains("Tabs on the left (current)") && md.contains("Fits 11")
            );
            Ok(())
        })
        .unwrap();
    }

    /// A data folder with a project, a note with its file, a screenshot and both keys.
    fn data_folder() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("flow.db");
        let db = crate::db::Db::open(&db_path).unwrap();
        db.call_blocking(|c| {
            let p = crate::projects::create(c, "vinculum", "Vinculum", "t")?;
            for (kind, ext) in [(Kind::Note, "md"), (Kind::Screenshot, "png")] {
                let mut data = serde_json::Map::new();
                data.insert("ext".into(), ext.into());
                let new = records::NewRecord { kind: Some(kind), title: "x".into(), data, ..Default::default() };
                records::create(c, p.id, "vinculum", new)?;
            }
            Ok(())
        })
        .unwrap();
        drop(db);
        let d = dir.path();
        for (path, text) in [
            ("notes/vinculum/N-1.md", "report"),
            ("notes/.incoming/abc.md", "half"),
            ("screenshots/vinculum/S-1.png", "png"),
            ("vapid.key", "push key"),
            ("secret.key", "token key"),
        ] {
            std::fs::create_dir_all(d.join(path).parent().unwrap()).unwrap();
            std::fs::write(d.join(path), text).unwrap();
        }
        (dir, db_path)
    }

    /// A-5: a backup is checked, and keeps the files its database points at and the push key,
    /// but never the key the GitHub tokens are encrypted with.
    #[test]
    fn a_backup_keeps_notes_screenshots_and_the_push_key_but_not_the_secret_key() {
        use std::os::unix::fs::MetadataExt;
        let (dir, db_path) = data_folder();
        let d = dir.path();
        let made = backup_named(d, &db_path, "test").unwrap();
        check(&made).unwrap();
        let files = files_of(&made).unwrap();
        let note = files.join("notes/vinculum/N-1.md");
        assert_eq!(std::fs::read_to_string(&note).unwrap(), "report");
        assert_eq!(
            std::fs::metadata(&note).unwrap().ino(),
            std::fs::metadata(d.join("notes/vinculum/N-1.md")).unwrap().ino(),
            "a hard link: no extra space"
        );
        assert!(files.join("screenshots/vinculum/S-1.png").is_file());
        assert!(!files.join("notes/.incoming").exists(), "unfinished uploads stay out");
        assert_eq!(std::fs::read_to_string(files.join("vapid.key")).unwrap(), "push key");
        let all = std::process::Command::new("find").arg(d.join("backups")).output().unwrap();
        assert!(!String::from_utf8_lossy(&all.stdout).contains("secret"), "secret.key is kept apart");
    }

    /// A-5: a copy that doesn't open, or isn't AgentFlow's, is no backup.
    #[test]
    fn a_damaged_or_foreign_copy_fails_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk.db");
        std::fs::write(&junk, vec![7u8; 8192]).unwrap();
        assert!(check(&junk).is_err());
        let other = dir.path().join("other.db");
        Connection::open(&other).unwrap().execute_batch("CREATE TABLE t (x)").unwrap();
        assert!(check(&other).unwrap_err().to_string().contains("isn't an AgentFlow database"));
    }

    /// A-5: a restore puts the database, notes, screenshots and push key back as they were, keeps
    /// what it replaced, says which files are missing, and refuses a damaged backup.
    #[test]
    fn a_backup_is_restored_with_its_files() {
        let (dir, db_path) = data_folder();
        let d = dir.path();
        let made = backup_named(d, &db_path, "").unwrap();
        // Afterwards: another record, a lost note file, a new push key.
        let db = crate::db::Db::open(&db_path).unwrap();
        db.call_blocking(|c| {
            let p = crate::projects::get(c, "vinculum")?.context("the project")?;
            let later = records::NewRecord { kind: Some(Kind::Task), title: "later".into(), ..Default::default() };
            records::create(c, p.id, "vinculum", later)?;
            Ok(())
        })
        .unwrap();
        drop(db);
        std::fs::remove_file(d.join("notes/vinculum/N-1.md")).unwrap();
        std::fs::write(d.join("vapid.key"), "another").unwrap();

        let junk = d.join("backups/flow-junk.db");
        std::fs::write(&junk, b"not a database").unwrap();
        assert!(restore(d, &db_path, &junk).is_err());
        let names = || -> Vec<String> {
            std::fs::read_dir(d).unwrap().filter_map(|e| e.unwrap().file_name().into_string().ok()).collect()
        };
        assert!(!names().iter().any(|n| n.contains("before-restore") || n.contains(".tmp")), "{:?}", names());

        let r = restore(d, &db_path, &made).unwrap();
        assert_eq!(r.missing, Vec::<String>::new(), "{r:?}");
        assert_eq!(r.files, files_of(&made));
        let n: i64 =
            Connection::open(&db_path).unwrap().query_row("SELECT count(*) FROM records", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "the records of the backup");
        let before = r.before.unwrap();
        let n: i64 =
            Connection::open(&before).unwrap().query_row("SELECT count(*) FROM records", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3, "the database it replaced is kept");
        assert_eq!(std::fs::read_to_string(d.join("notes/vinculum/N-1.md")).unwrap(), "report");
        assert_eq!(std::fs::read_to_string(d.join("vapid.key")).unwrap(), "push key");
        assert_eq!(std::fs::read_to_string(d.join("secret.key")).unwrap(), "token key", "never touched");
        let kept: Vec<String> = names().into_iter().filter(|n| n.contains(".before-restore-")).collect();
        assert!(
            kept.iter().any(|n| n.starts_with("notes.")) && kept.iter().any(|n| n.starts_with("vapid.key.")),
            "{kept:?}"
        );

        // A backup without its files folder: the database alone, and what's missing is listed.
        std::fs::remove_dir_all(files_of(&made).unwrap()).unwrap();
        std::fs::remove_file(d.join("screenshots/vinculum/S-1.png")).unwrap();
        let r = restore(d, &db_path, &made).unwrap();
        assert_eq!((r.files, r.missing), (None, vec!["vinculum S-1".to_owned()]));
    }

    /// Review of #191, item 1: a -wal left without its database (the database removed by hand, or
    /// a restore stopped between its renames) isn't applied to the restored one.
    #[test]
    fn a_wal_left_without_its_database_isnt_applied_to_the_restored_one() {
        let (dir, db_path) = data_folder();
        let d = dir.path();
        let made = backup_named(d, &db_path, "").unwrap();
        // A write that stays in the -wal: the file is copied while the connection is open.
        let conn = Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch("CREATE TABLE later (x); INSERT INTO later VALUES (zeroblob(100000))").unwrap();
        let wal = d.join("flow.db-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0, "the write is in the -wal");
        std::fs::copy(&wal, d.join("kept-wal")).unwrap();
        drop(conn);
        std::fs::remove_file(&db_path).unwrap();
        let _ = std::fs::remove_file(d.join("flow.db-shm"));
        std::fs::rename(d.join("kept-wal"), &wal).unwrap();

        let r = restore(d, &db_path, &made).unwrap();
        assert_eq!(r.before, None, "there was no database");
        assert_eq!(check(&db_path).unwrap(), check(&made).unwrap());
        let conn = Connection::open(&db_path).unwrap();
        let later: i64 =
            conn.query_row("SELECT count(*) FROM sqlite_master WHERE name = 'later'", [], |r| r.get(0)).unwrap();
        assert_eq!(later, 0, "the old -wal wasn't replayed");
        let kept = std::fs::read_dir(d).unwrap().filter_map(|e| e.unwrap().file_name().into_string().ok());
        assert!(kept.into_iter().any(|n| n.starts_with("flow.db-wal.before-restore-")), "the -wal is kept aside");
    }

    /// Review of #191, item 2: a restore that can't get the backup's files ready changes nothing.
    #[test]
    fn a_restore_that_fails_while_preparing_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, db_path) = data_folder();
        let d = dir.path();
        let made = backup_named(d, &db_path, "").unwrap();
        // A newer note, as the server writes one: a new file (the backup holds a link to the old).
        std::fs::remove_file(d.join("notes/vinculum/N-1.md")).unwrap();
        std::fs::write(d.join("notes/vinculum/N-1.md"), "newer").unwrap();
        // The backup's screenshots can't be read (notes, the first folder, can).
        let shots = files_of(&made).unwrap().join("screenshots");
        std::fs::set_permissions(&shots, std::fs::Permissions::from_mode(0o000)).unwrap();
        let failed = std::fs::read_dir(&shots).is_err().then(|| restore(d, &db_path, &made));
        std::fs::set_permissions(&shots, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Root reads the folder anyway: nothing to test then.
        let Some(failed) = failed else { return };
        let e = format!("{:#}", failed.unwrap_err());
        assert!(e.contains("nothing was changed"), "{e}");
        let names: Vec<String> =
            std::fs::read_dir(d).unwrap().filter_map(|e| e.unwrap().file_name().into_string().ok()).collect();
        assert!(!names.iter().any(|n| n.contains("before-restore") || n.contains(".tmp")), "{names:?}");
        assert_eq!(std::fs::read_to_string(d.join("notes/vinculum/N-1.md")).unwrap(), "newer");
        // And then it goes through.
        restore(d, &db_path, &made).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("notes/vinculum/N-1.md")).unwrap(), "report");
    }

    #[test]
    fn a_restore_waits_for_the_server_to_stop() {
        let none = Path::new("/nonexistent/admin.sock");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(refuse_if_running(addr, none).is_err());
        drop(listener);
        // Nothing answers on port 1. (Not the port just freed: in a parallel test run another
        // test's server can take it at once.)
        let nowhere: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert!(refuse_if_running(nowhere, none).is_ok());
        // Review of #191, item 3: a server that answers only on its admin socket runs too.
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("admin.sock");
        let _server = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let e = refuse_if_running(nowhere, &socket).unwrap_err().to_string();
        assert!(e.contains("admin.sock"), "{e}");
    }

    /// Review of #191, item 3: a database some process has open isn't moved from under it,
    /// whatever address that process answers on.
    #[test]
    fn a_restore_refuses_while_the_database_is_open() {
        let (dir, db_path) = data_folder();
        let d = dir.path();
        let made = backup_named(d, &db_path, "").unwrap();
        let server = crate::db::Db::open(&db_path).unwrap();
        let e = restore(d, &db_path, &made).unwrap_err().to_string();
        assert!(e.contains("is open in another program"), "{e}");
        let names: Vec<String> =
            std::fs::read_dir(d).unwrap().filter_map(|e| e.unwrap().file_name().into_string().ok()).collect();
        assert!(!names.iter().any(|n| n.contains("before-restore") || n.contains(".tmp")), "{names:?}");
        drop(server);
        restore(d, &db_path, &made).unwrap();
        // A database that doesn't open is what a restore is for.
        std::fs::write(&db_path, b"not a database").unwrap();
        restore(d, &db_path, &made).unwrap();
    }
}
