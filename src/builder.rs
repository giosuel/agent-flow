//! `agentflow-builder`: the builder's side (see `crate::builders`). It connects out to the server
//! over a WebSocket and keeps reconnecting; it runs what the server asks in the builder user's home
//! (scripts, a job's command), brings a project's work folder to a snapshot from the server's
//! content store, and sends results back over HTTPS.
//!
//! Answers go through an outbox that outlives a connection: a job keeps running when the network
//! drops, and its lines and end are sent when the builder is back (the owner, 2026-11-13).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::blobs::{Manifest, Store};
use crate::builders::{Reply, Request};
use crate::util::expand_home;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// The AgentFlow server, e.g. https://flow.example
    pub url: String,
    /// This builder's name there.
    pub name: String,
    /// Its token (default ~/.config/agentflow/builder.token).
    #[serde(default)]
    pub token_file: String,
    /// Where it works and keeps its files; its user's home when left out (tests set it).
    #[serde(skip)]
    pub home: Option<PathBuf>,
}

impl Config {
    pub fn default_path() -> PathBuf {
        expand_home("~/.config/agentflow/builder.toml")
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading {} (flow builder add writes it)", path.display()))?;
        let c: Config = toml::from_str(&text)?;
        Ok(c)
    }

    fn token_path(&self) -> PathBuf {
        if self.token_file.is_empty() {
            expand_home("~/.config/agentflow/builder.token")
        } else {
            expand_home(&self.token_file)
        }
    }

    fn token(&self) -> anyhow::Result<String> {
        let path = self.token_path();
        let t = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        Ok(t.trim().to_owned())
    }
}

impl Config {
    /// Its home: where scripts and jobs run and work folders lie.
    fn home(&self) -> PathBuf {
        self.home.clone().unwrap_or_else(crate::util::home_dir)
    }

    /// Where the builder keeps files by content.
    fn store(&self) -> Store {
        Store::new(self.home().join(".local/share/agentflow-builder/store"))
    }
}

#[derive(Default)]
struct Outbox {
    queue: Mutex<VecDeque<Reply>>,
    wake: tokio::sync::Notify,
}

/// Lines kept while the server is away; older lines go first (a job's end never does).
const MAX_QUEUED_LINES: usize = 200_000;

impl Outbox {
    fn push(&self, r: Reply) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(r, Reply::Line { .. })
            && q.len() >= MAX_QUEUED_LINES
            && let Some(i) = q.iter().position(|x| matches!(x, Reply::Line { .. }))
        {
            q.remove(i);
        }
        q.push_back(r);
        drop(q);
        self.wake.notify_one();
    }
}

struct Builder {
    cfg: Config,
    token: String,
    out: Outbox,
    /// Streamed scripts that can be stopped, by request id.
    kills: Mutex<HashMap<u64, tokio::sync::oneshot::Sender<()>>>,
    /// On Windows, everything it starts, and its name: it ends with the builder.
    #[cfg(windows)]
    builds: (crate::windows::Job, String),
}

impl Builder {
    fn new(cfg: Config, token: String) -> anyhow::Result<Self> {
        Ok(Builder {
            cfg,
            token,
            out: Outbox::default(),
            kills: Mutex::new(HashMap::new()),
            #[cfg(windows)]
            builds: {
                static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let name = format!("af-builds-{}-{n}", std::process::id());
                let job = crate::windows::Job::new(Some(&name))?;
                job.limit(None)?;
                (job, name)
            },
        })
    }
}

/// Runs forever: connect, serve, reconnect with a growing pause.
pub async fn run(cfg: Config) -> anyhow::Result<()> {
    let token = cfg.token()?;
    let me = Arc::new(Builder::new(cfg, token)?);
    // Blobs no snapshot used for two weeks go (checked daily).
    let gc_cfg = me.cfg.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(86400));
        loop {
            tick.tick().await;
            let st = gc_cfg.store();
            let _ = tokio::task::spawn_blocking(move || st.gc(Duration::from_secs(14 * 86400))).await;
        }
    });
    let mut pause = 1u64;
    loop {
        match session(&me).await {
            Ok(()) => {
                eprintln!("disconnected; connecting again");
                pause = 1;
            }
            Err(e) => eprintln!("{e:#}; trying again in {pause} s"),
        }
        tokio::time::sleep(Duration::from_secs(pause)).await;
        // Short pauses: a server that restarts (an install) is back within seconds, and jobs wait.
        pause = (pause * 2).min(5);
    }
}

fn ws_url(base: &str) -> String {
    let base = base.trim_end_matches('/');
    let ws = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_owned()
    };
    format!("{ws}/api/builders/connect")
}

async fn session(me: &Arc<Builder>) -> anyhow::Result<()> {
    let mut req = ws_url(&me.cfg.url).into_client_request()?;
    req.headers_mut().insert("authorization", format!("Bearer {}", me.token).parse()?);
    let (socket, _) = tokio_tungstenite::connect_async(req).await.context("connecting")?;
    eprintln!("connected to {} as {}", me.cfg.url, me.cfg.name);
    let (mut sink, mut stream) = socket.split();
    let (threads, memory_gb) = crate::machine::threads_and_memory();
    let hello = Reply::Hello { name: me.cfg.name.clone(), version: env!("APP_VERSION").into(), threads, memory_gb };
    sink.send(Message::Text(serde_json::to_string(&hello)?.into())).await?;
    loop {
        // Send everything waiting, keeping what couldn't go for the next connection.
        loop {
            let next = me.out.queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
            let Some(r) = next else { break };
            let text = serde_json::to_string(&r)?;
            if let Err(e) = sink.send(Message::Text(text.into())).await {
                me.out.queue.lock().unwrap_or_else(|e| e.into_inner()).push_front(r);
                return Err(e.into());
            }
        }
        tokio::select! {
            msg = stream.next() => match msg {
                Some(Ok(Message::Text(t))) => match serde_json::from_str::<Request>(&t) {
                    Ok(r) => handle(me.clone(), r),
                    Err(e) => eprintln!("an odd request: {e}"),
                },
                Some(Ok(Message::Ping(p))) => sink.send(Message::Pong(p)).await?,
                Some(Ok(Message::Close(_))) | None => return Ok(()),
                Some(Err(e)) => return Err(e.into()),
                _ => {}
            },
            _ = me.out.wake.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(60)) => {
                sink.send(Message::Ping(Vec::new().into())).await?;
            }
        }
    }
}

fn handle(me: Arc<Builder>, req: Request) {
    match req {
        Request::Kill { id } => {
            if let Some(tx) = me.kills.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) {
                let _ = tx.send(());
            }
        }
        Request::Sh { id, script, stream, timeout_s } => {
            tokio::spawn(async move {
                let reply = match sh(&me, id, &script, stream, timeout_s).await {
                    Ok(r) => r,
                    Err(e) => Reply::Failed { re: id, error: format!("{e:#}") },
                };
                me.out.push(reply);
            });
        }
        Request::Sync { id, work, manifest, bundle, commit: _, shared, seed } => {
            let me2 = me.clone();
            tokio::spawn(async move {
                let got =
                    tokio::task::spawn_blocking(move || sync(&me2, &work, &manifest, &bundle, &shared, &seed)).await;
                let reply = match got {
                    Ok(Ok(report)) => {
                        Reply::Done { re: id, code: 0, stdout: report.to_string(), stderr: String::new() }
                    }
                    Ok(Err(e)) => Reply::Done { re: id, code: 1, stdout: String::new(), stderr: format!("{e:#}") },
                    Err(e) => Reply::Failed { re: id, error: e.to_string() },
                };
                me.out.push(reply);
            });
        }
        Request::Upload { id, job, from, name } => {
            let me2 = me.clone();
            tokio::spawn(async move {
                let got = tokio::task::spawn_blocking(move || upload(&me2, job, &from, &name)).await;
                let reply = match got {
                    Ok(Ok(())) => Reply::Done { re: id, code: 0, stdout: String::new(), stderr: String::new() },
                    Ok(Err(e)) => Reply::Done { re: id, code: 1, stdout: String::new(), stderr: format!("{e:#}") },
                    Err(e) => Reply::Failed { re: id, error: e.to_string() },
                };
                me.out.push(reply);
            });
        }
    }
}

/// The most of a script's output kept for a whole answer.
const MAX_OUTPUT: usize = 4 * 1024 * 1024;

/// The longest line a job's output sends whole; a longer one goes in pieces, so a job printing
/// without newlines neither grows the builder's memory nor needs a message larger than the server
/// takes (02-2).
const MAX_LINE: usize = 64 * 1024;

/// How far back from a full piece's end a place to cut is looked for: longer than any token.
const TOKEN_MARGIN: usize = 256;

/// A byte a token can have (`activity::redact` takes the same for one).
fn token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// The next line of a stream (without its newline), cut at MAX_LINE; None at its end. Bytes that
/// aren't UTF-8 are replaced, not an error: that ended the job's output while the job ran on,
/// stuck writing into a pipe nobody read. Cancel-safe: what was read stays in `buf`.
async fn next_line<R: tokio::io::AsyncBufRead + Unpin>(
    r: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<String>> {
    if buf.len() < MAX_LINE {
        let n = (&mut *r).take((MAX_LINE - buf.len()) as u64).read_until(b'\n', buf).await?;
        if n == 0 && buf.is_empty() {
            return Ok(None);
        }
    }
    let mut line = std::mem::take(buf);
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    } else if line.len() >= MAX_LINE
        && let Some(i) = line[line.len() - TOKEN_MARGIN..].iter().rposition(|b| b.is_ascii() && !token_byte(*b))
        && line.len() - TOKEN_MARGIN + i + 1 < line.len()
    {
        // A full piece: cut where no token can be (after the last byte near its end that isn't a
        // token's), and what follows starts the next piece. The server redacts each piece by
        // itself, so a token cut in two would get through in halves (review of #196).
        *buf = line.split_off(line.len() - TOKEN_MARGIN + i + 1);
    } else if let Err(e) = std::str::from_utf8(&line)
        && e.error_len().is_none()
        && e.valid_up_to() > 0
    {
        // Cut inside a character: its first bytes start the next piece.
        *buf = line.split_off(e.valid_up_to());
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

async fn sh(me: &Arc<Builder>, id: u64, script: &str, stream: bool, timeout_s: u64) -> anyhow::Result<Reply> {
    #[cfg(not(windows))]
    let mut cmd = tokio::process::Command::new("sh");
    // Git's, on Windows, where the server's scripts call this program for what systemd does on
    // Linux (`windows_builder`).
    #[cfg(windows)]
    let mut cmd = {
        use crate::windows_builder as w;
        let mut c = tokio::process::Command::from(w::shell()?);
        c.env(w::BUILDS, &me.builds.1).env(w::PROGRAM, builder_program()?);
        c
    };
    // On a Mac every script leads a process group of its own: a job's is how the server pauses
    // and stops it there (`remote::job_script_mac`), as a systemd unit is on Linux.
    #[cfg(target_os = "macos")]
    cmd.process_group(0);
    cmd.arg("-s")
        .current_dir(me.cfg.home())
        .env("HOME", me.cfg.home())
        // For the server's job script, which hides the token from a job's unit
        // (`remote::job_script`): where it is, when that isn't its usual place.
        .env("AGENTFLOW_BUILDER_TOKEN_FILE", me.cfg.token_path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // In a test's home, its stand-ins for systemd come first. (Not in a real one: scripts run
    // with the builder's token in reach, and jobs write to the home's folders.)
    if let Some(home) = &me.cfg.home
        && cfg!(unix)
    {
        let mut path = vec![home.join(".local/bin")];
        path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
        cmd.env("PATH", std::env::join_paths(path)?);
    }
    let mut child = cmd.spawn().context("starting sh")?;
    // Before it gets its script, so nothing it starts is outside. Its own job object ends what is
    // left of it when this function is over (Windows ends no process with its parent).
    #[cfg(windows)]
    let _own = {
        let h = child.raw_handle().context("sh ended at once")?;
        // SAFETY: the child keeps it open, and lives longer than this block.
        let h = unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(h) };
        me.builds.0.add(h).context("sh's job object")?;
        let own = crate::windows::Job::new(None)?;
        own.limit(None)?;
        own.add(h).context("sh's own job object")?;
        own
    };
    let mut stdin = child.stdin.take().context("stdin")?;
    stdin.write_all(script.as_bytes()).await?;
    drop(stdin);
    let (mut so, mut se) = (child.stdout.take().context("stdout")?, child.stderr.take().context("stderr")?);
    if !stream {
        let read = async {
            let (mut a, mut b) = (Vec::new(), Vec::new());
            let (mut ta, mut tb) = ((&mut so).take(MAX_OUTPUT as u64), (&mut se).take(MAX_OUTPUT as u64));
            let _ = tokio::join!(ta.read_to_end(&mut a), tb.read_to_end(&mut b));
            let status = child.wait().await?;
            anyhow::Ok((status, a, b))
        };
        let (status, a, b) = match timeout_s {
            0 => read.await?,
            t => tokio::time::timeout(Duration::from_secs(t), read).await.context("took too long")??,
        };
        return Ok(Reply::Done {
            re: id,
            code: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&a).into_owned(),
            stderr: String::from_utf8_lossy(&b).into_owned(),
        });
    }
    let (tx, mut stop) = tokio::sync::oneshot::channel();
    me.kills.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
    let (mut out, mut err) = (tokio::io::BufReader::new(so), tokio::io::BufReader::new(se));
    let (mut out_buf, mut err_buf) = (Vec::new(), Vec::new());
    let mut err_open = true;
    let mut last_err = VecDeque::new();
    let status = loop {
        tokio::select! {
            l = next_line(&mut out, &mut out_buf) => match l {
                Ok(Some(text)) => me.out.push(Reply::Line { re: id, text, err: false }),
                _ => {
                    // stdout is done: what stderr still holds comes before the end.
                    while err_open {
                        match tokio::time::timeout(Duration::from_secs(5), next_line(&mut err, &mut err_buf)).await {
                            Ok(Ok(Some(text))) => {
                                last_err.push_back(text.clone());
                                if last_err.len() > 20 { last_err.pop_front(); }
                                me.out.push(Reply::Line { re: id, text, err: true });
                            }
                            _ => err_open = false,
                        }
                    }
                    break child.wait().await.ok();
                }
            },
            l = next_line(&mut err, &mut err_buf), if err_open => match l {
                Ok(Some(text)) => {
                    last_err.push_back(text.clone());
                    if last_err.len() > 20 { last_err.pop_front(); }
                    me.out.push(Reply::Line { re: id, text, err: true });
                }
                _ => err_open = false,
            },
            _ = &mut stop => {
                let _ = child.kill().await;
                break None;
            }
        }
    };
    me.kills.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    Ok(Reply::Done {
        re: id,
        code: status.and_then(|s| s.code()).unwrap_or(-1),
        stdout: String::new(),
        stderr: last_err.into_iter().collect::<Vec<_>>().join("\n"),
    })
}

/// This program, for the scripts; in a test the one cargo built.
#[cfg(windows)]
fn builder_program() -> anyhow::Result<PathBuf> {
    let me = std::env::current_exe()?;
    if cfg!(test) {
        // (In target/debug; how deep below it the test's own program is depends on cargo's version.)
        let next = me.ancestors().skip(1).map(|d| d.join("agentflow-builder.exe")).find(|p| p.is_file());
        return next.context("cargo build --bin agentflow-builder first");
    }
    Ok(me)
}

/// A folder under the builder's home, from the server: relative and plain.
fn under_home(me: &Builder, rel: &str) -> anyhow::Result<PathBuf> {
    let r = crate::builds::safe_relative(Path::new(rel))
        .with_context(|| format!("{rel:?} isn't a folder in the builder's home"))?;
    Ok(me.cfg.home().join(r))
}

fn client(me: &Builder) -> crate::cli::Client {
    crate::cli::Client::with_token(&me.cfg.url, &me.token).with_timeout(Duration::from_secs(1800))
}

/// Downloads what the store lacks, checking each blob. Returns the bytes received.
fn fetch_blobs(me: &Builder, shas: &[String]) -> anyhow::Result<u64> {
    let st = me.cfg.store();
    let missing = st.missing(shas.iter().map(String::as_str));
    if missing.is_empty() {
        return Ok(0);
    }
    let c = client(me);
    let tmp = tempfile::NamedTempFile::new()?;
    let res = c
        .http
        .post(format!("{}/api/builders/blobs", c.base))
        .bearer_auth(&me.token)
        .json(&json!({"shas": missing}))
        .send()?;
    if !res.status().is_success() {
        bail!("{}: the server didn't send the files", res.status());
    }
    let mut f = std::fs::File::create(tmp.path())?;
    let mut res = res;
    let n = std::io::copy(&mut res, &mut f)?;
    st.unpack(std::fs::File::open(tmp.path())?)?;
    Ok(n)
}

/// Git as the builder runs it on a work folder. Jobs write to that folder (and to the home) as
/// the builder's own user, and the builder runs outside a job's unit, with its token in reach
/// (T-168): so nothing a job left there may run with it. No hooks, no fsmonitor, no user-wide
/// config (`~/.gitconfig` is the jobs' to write), nothing but local files to fetch from, and no
/// fetch into submodules, whose own git folders are the jobs' too. The folder's own config is
/// cleaned first (`plain_git_config`).
fn git_at(repo: &Path) -> std::process::Command {
    let mut c = std::process::Command::new("git");
    c.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .env("GIT_SSH_COMMAND", "false")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat");
    for set in [
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        "core.sshCommand=false",
        "core.pager=cat",
        "credential.helper=",
        "fetch.recurseSubmodules=false",
        "submodule.recurse=false",
    ] {
        c.args(["-c", set]);
    }
    // Git for Windows changes line ends unless told not to; the files are the agent's own.
    if cfg!(windows) {
        c.args(["-c", "core.autocrlf=false", "-c", "core.longpaths=true"]);
    }
    c.arg("-C").arg(repo);
    c
}

/// A git setting the builder leaves in a work folder's config: what `git init` writes and what
/// says how the repository is stored, and the sections that are only data to the builder's own
/// git calls (it never names a remote, a branch's upstream or a submodule).
fn kept_git_setting(key: &str) -> bool {
    matches!(
        key,
        "core.repositoryformatversion"
            | "core.filemode"
            | "core.bare"
            | "core.logallrefupdates"
            | "core.ignorecase"
            | "core.symlinks"
            | "core.precomposeunicode"
            | "extensions.objectformat"
            | "extensions.refstorage"
    ) || ["user.", "branch.", "remote.", "submodule."].iter().any(|section| key.starts_with(section))
}

/// Takes out of a git folder's config every setting but the plain ones, and returns their names.
/// Many settings name a program git runs (`core.fsmonitor`, `core.alternateRefsCommand`,
/// `filter.*.clean`, `gc.recentObjectsHook`, `url.*.insteadOf` with `ext::`, `include.path` for
/// any of them, …), a job can write them, and several can't be overridden from the command line,
/// so the list is of what stays. Editing the config runs nothing. Files that point git at
/// another config go too.
fn plain_git_config(git_dir: &Path) -> Vec<String> {
    for other in ["commondir", "config.worktree"] {
        let _ = std::fs::remove_file(git_dir.join(other));
    }
    let config = git_dir.join("config");
    let edit = |args: &[&str]| {
        std::process::Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["config", "--file"])
            .arg(&config)
            .args(args)
            .output()
    };
    let Ok(listed) = edit(&["--name-only", "--list", "-z"]) else { return Vec::new() };
    let mut removed: Vec<String> = Vec::new();
    for key in String::from_utf8_lossy(&listed.stdout).split('\0') {
        if !key.is_empty() && !kept_git_setting(key) && !removed.iter().any(|r| r == key) {
            let _ = edit(&["--unset-all", key]);
            removed.push(key.to_owned());
        }
    }
    removed
}

/// A folder on the way to `rel` in a work folder that is a link, if one is: nothing is written,
/// made or deleted through it. The snapshot's own links are checked before (none has anything
/// beyond it); this is for what is on disk without the state knowing: a link of a sync that
/// failed halfway, or one a job's command left.
fn link_on_the_way(dir: &Path, rel: &str) -> Option<PathBuf> {
    let mut folders: Vec<&Path> = Path::new(rel).ancestors().skip(1).filter(|a| !a.as_os_str().is_empty()).collect();
    folders.reverse();
    folders
        .into_iter()
        .find(|a| dir.join(a).symlink_metadata().is_ok_and(|md| md.file_type().is_symlink()))
        .map(Path::to_owned)
}

/// What a file looked like right after a sync: as long as this is the same, nobody has written to
/// it. (On Unix the change time is in it too, which a program can't set back as it can the other.)
fn stamp(md: &std::fs::Metadata) -> String {
    #[cfg(unix)]
    let changed = {
        use std::os::unix::fs::MetadataExt;
        format!("{}.{:09}", md.ctime(), md.ctime_nsec())
    };
    #[cfg(not(unix))]
    let changed = "";
    format!("{} {} {} {changed}", md.len(), crate::sys::mtime_ns(md), crate::sys::file_id(md))
}

/// How many of the files a sync put back it names in the job's log.
const PUT_BACK_NAMED: usize = 5;

/// Brings a work folder to a snapshot: writes only files whose content isn't the snapshot's (also
/// when a job changed them there: Imaginarium, 2026-12-23), makes its links,
/// deletes files and links the snapshot no longer has (only those an earlier snapshot put there;
/// builds stay), and moves git's index to the commit, so `git describe` sees what the agent sees.
fn sync(
    me: &Builder,
    work: &str,
    manifest: &str,
    bundle: &str,
    shared: &str,
    seed: &str,
) -> anyhow::Result<serde_json::Value> {
    crate::blobs::check_sha(manifest)?;
    let mut received = fetch_blobs(me, &[manifest.to_owned()])?;
    let m: Manifest = serde_json::from_slice(&std::fs::read(me.cfg.store().path(manifest))?)?;
    for e in &m.files {
        crate::blobs::check_path(&e.path)?;
        crate::blobs::check_sha(&e.sha)?;
    }
    // A link leads somewhere inside the work folder, and nothing of the snapshot lies beyond one
    // (git tracks nothing inside a linked folder), so no file is written through a link.
    let linked: std::collections::HashSet<&Path> = m.links.iter().map(|l| Path::new(&l.path)).collect();
    for l in &m.links {
        crate::blobs::link_inside(&l.path, &l.target)?;
    }
    for p in m.files.iter().map(|e| &e.path).chain(m.links.iter().map(|l| &l.path)) {
        if let Some(a) = Path::new(p).ancestors().skip(1).find(|a| linked.contains(a)) {
            bail!("the snapshot has {p} inside the link {}", a.display());
        }
    }
    let mut wanted: Vec<String> = m.files.iter().map(|e| e.sha.clone()).collect();
    if !bundle.is_empty() {
        crate::blobs::check_sha(bundle)?;
        wanted.push(bundle.to_owned());
    }
    received += fetch_blobs(me, &wanted)?;
    let dir = under_home(me, work)?;
    std::fs::create_dir_all(&dir)?;
    let git = |args: &[&str]| git_at(&dir).args(args).output();
    let dot_git = dir.join(".git");
    // Git reads its settings from where `.git` leads: only from a folder of the builder's making.
    if dot_git.symlink_metadata().is_ok_and(|md| !md.is_dir()) {
        bail!("{work}/.git isn't a folder any more (a job replaced it); remove it on the builder");
    }
    if !dot_git.exists() {
        git(&["init", "-q"])?;
    }
    let mut cleaned = plain_git_config(&dot_git);
    let state_file = dir.join(".git").join("af-manifest.json");
    let before: HashMap<String, String> =
        std::fs::read(&state_file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    // In a file of its own, which a builder from before it leaves alone.
    let stamps_file = dir.join(".git").join("af-stamps.json");
    let stamps: HashMap<String, String> =
        std::fs::read(&stamps_file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let mut stamps_now = HashMap::new();
    let mut put_back: Vec<&str> = Vec::new();
    let st = me.cfg.store();
    let mut changed = 0;
    let mut now = HashMap::new();
    // Links are kept in the state as "-> target" (never a SHA-256). One an earlier snapshot made
    // that this one doesn't have goes first, so nothing below is written through it.
    let link_mark = |target: &str| format!("-> {target}");
    for l in &m.links {
        now.insert(l.path.clone(), link_mark(&l.target));
    }
    for (path, was) in &before {
        let p = dir.join(path);
        if was.starts_with("-> ")
            && now.get(path) != Some(was)
            && p.symlink_metadata().is_ok_and(|md| md.file_type().is_symlink())
        {
            let _ = crate::sys::remove_link(&p);
        }
    }
    for e in &m.files {
        let target = dir.join(&e.path);
        now.insert(e.path.clone(), e.sha.clone());
        let known = before.get(&e.path) == Some(&e.sha);
        let there = target.symlink_metadata().ok().filter(|md| md.is_file());
        let mode_ok = |md: &std::fs::Metadata| crate::sys::mode(md).is_none_or(|m| (m & 0o100 != 0) == e.exec);
        if let Some(md) = there.as_ref().filter(|md| known && mode_ok(md)) {
            let now = stamp(md);
            if stamps.get(&e.path) == Some(&now) {
                stamps_now.insert(e.path.clone(), now);
                continue;
            }
        }
        if let Some(link) = link_on_the_way(&dir, &e.path) {
            bail!(
                "{} is a link in the work folder, and a folder in the snapshot ({}); remove it there",
                link.display(),
                e.path
            );
        }
        // Written to since the last sync, or only touched: its content says. One with the right
        // content keeps its time, so a build doesn't start over for it.
        let right = there.as_ref().is_some_and(|md| md.len() == e.size)
            && std::fs::File::open(&target).and_then(crate::builds::sha256_of).is_ok_and(|(sha, _)| sha == e.sha);
        if right {
            if !there.as_ref().is_some_and(mode_ok) {
                crate::sys::set_mode(&target, if e.exec { 0o755 } else { 0o644 })?;
                changed += 1;
            }
            stamps_now.insert(e.path.clone(), stamp(&target.symlink_metadata()?));
            continue;
        }
        if known {
            put_back.push(&e.path);
        }
        if let Some(p) = target.parent() {
            std::fs::create_dir_all(p)?;
        }
        let tmp = target.with_file_name(format!(".af-{}", e.sha.get(..12).unwrap_or("x")));
        std::fs::copy(st.path(&e.sha), &tmp)?;
        crate::sys::set_mode(&tmp, if e.exec { 0o755 } else { 0o644 })?;
        std::fs::rename(&tmp, &target)?;
        stamps_now.insert(e.path.clone(), stamp(&target.symlink_metadata()?));
        changed += 1;
    }
    for path in before.keys() {
        // (Not through a link: what lies beyond one isn't the snapshot's to delete.)
        if !now.contains_key(path) && link_on_the_way(&dir, path).is_none() {
            let file = dir.join(path);
            let _ = std::fs::remove_file(&file);
            changed += 1;
            // Its folders too, once empty: a crate deleted in this snapshot must not stay behind as
            // an empty folder that `members = ["crates/*"]` picks up (Imaginarium, 2026-11-17).
            // A folder with anything else in it (a build's own files) stays.
            let mut up = file.parent();
            while let Some(d) = up {
                if d == dir || !d.starts_with(&dir) || std::fs::remove_dir(d).is_err() {
                    break;
                }
                up = d.parent();
            }
        }
    }
    // The state before the links: one of them can fail (a folder with a build's files in its
    // place), and the links made until then must be known to the next snapshot, which removes
    // them before it writes anything. A link listed here that wasn't made does no harm.
    std::fs::write(&state_file, serde_json::to_vec(&now)?)?;
    std::fs::write(&stamps_file, serde_json::to_vec(&stamps_now)?)?;
    for l in &m.links {
        let target = dir.join(&l.path);
        // (Windows writes it with backslashes; a path compares by its parts there.)
        if std::fs::read_link(&target).is_ok_and(|t| t == Path::new(&l.target)) {
            continue;
        }
        if let Some(link) = link_on_the_way(&dir, &l.path) {
            bail!(
                "{} is a link in the work folder, and a folder in the snapshot ({}); remove it there",
                link.display(),
                l.path
            );
        }
        if let Some(p) = target.parent() {
            std::fs::create_dir_all(p)?;
        }
        match target.symlink_metadata() {
            // A folder of the same name: only an empty one gives way (builds stay).
            Ok(md) if md.is_dir() => std::fs::remove_dir(&target)
                .with_context(|| format!("{} is a folder here, and a link in the snapshot", l.path))?,
            Ok(_) => crate::sys::remove_link(&target)?,
            Err(_) => {}
        }
        crate::sys::symlink(&l.target, &target).with_context(|| format!("making the link {}", l.path))?;
        changed += 1;
    }
    // Git: new commits and tags from the bundle, then the index to the commit (files stay).
    let mut git_ok = false;
    if !m.commit.is_empty() && !shared.is_empty() {
        // Several slots of a project (the owner, 2026-11-17): their history lives once, in a bare
        // repository they all borrow objects from; the bundle goes there, the slot takes refs.
        let sh = under_home(me, shared)?;
        let at =
            |repo: &Path, args: &[&str]| git_at(repo).args(args).output().map(|o| o.status.success()).unwrap_or(false);
        if !sh.join("HEAD").exists() {
            std::fs::create_dir_all(&sh)?;
            at(&sh, &["init", "-q", "--bare"]);
        }
        cleaned.extend(plain_git_config(&sh));
        let alternates = dir.join(".git/objects/info/alternates");
        let mut objects = sh.join("objects").display().to_string();
        if cfg!(windows) {
            objects = objects.replace('\\', "/");
        }
        if !std::fs::read_to_string(&alternates).unwrap_or_default().lines().any(|l| l == objects) {
            std::fs::create_dir_all(alternates.parent().context("objects/info")?)?;
            use std::io::Write;
            writeln!(std::fs::OpenOptions::new().create(true).append(true).open(&alternates)?, "{objects}")?;
        }
        let refs = ["+refs/heads/agentflow:refs/heads/agentflow", "+refs/tags/*:refs/tags/*"];
        let fetch_bundle = || {
            !bundle.is_empty() && {
                let b = st.path(bundle).display().to_string();
                at(&sh, &["fetch", "-q", "--force", &b, "+HEAD:refs/heads/agentflow", "+refs/tags/*:refs/tags/*"])
            }
        };
        let in_shared = || at(&sh, &["cat-file", "-e", &format!("{}^{{commit}}", m.commit)]);
        if !fetch_bundle() && !in_shared() && !seed.is_empty() {
            // The first time: the history the first slot already has, then the bundle again.
            let sd = under_home(me, seed)?;
            if sd.join(".git").symlink_metadata().is_ok_and(|md| md.is_dir()) && sd != dir {
                // Fetching from it runs git there, with its settings.
                cleaned.extend(plain_git_config(&sd.join(".git")));
                let sd = sd.display().to_string();
                let mut args = vec!["fetch", "-q", "--force", sd.as_str()];
                args.extend(refs);
                at(&sh, &args);
            } else if sd == dir {
                let d = dir.display().to_string();
                at(&sh, &["fetch", "-q", "--force", &d, "+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"]);
            }
            fetch_bundle();
        }
        let shp = sh.display().to_string();
        let mut args = vec!["fetch", "-q", "--force", shp.as_str()];
        args.extend(refs);
        let _ = git(&args);
    } else if !m.commit.is_empty() && !bundle.is_empty() {
        let b = st.path(bundle).display().to_string();
        let _ = git(&["fetch", "-q", "--force", &b, "+HEAD:refs/heads/agentflow", "+refs/tags/*:refs/tags/*"]);
    }
    if !m.commit.is_empty() {
        let have =
            git(&["cat-file", "-e", &format!("{}^{{commit}}", m.commit)]).map(|o| o.status.success()).unwrap_or(false);
        if have {
            git_ok = git(&["reset", "-q", "--mixed", &m.commit]).map(|o| o.status.success()).unwrap_or(false);
        }
    }
    let _ = std::fs::File::create(dir.parent().unwrap_or(&dir).join(".used"));
    cleaned.sort();
    cleaned.dedup();
    Ok(json!({
        "commit": m.commit, "changed": changed, "received": received, "git": git_ok, "cleaned": cleaned,
        "put_back": put_back.len(), "put_back_named": put_back.iter().take(PUT_BACK_NAMED).collect::<Vec<_>>(),
    }))
}

/// Packs a path of a finished job and sends it to the server.
fn upload(me: &Builder, job: i64, from: &str, name: &str) -> anyhow::Result<()> {
    let path = under_home(me, from)?;
    if !path.exists() {
        bail!("{from} isn't there");
    }
    let tmp = tempfile::NamedTempFile::new()?;
    {
        let enc = zstd::stream::write::Encoder::new(std::fs::File::create(tmp.path())?, 3)?.auto_finish();
        let mut tar = tar::Builder::new(enc);
        tar.follow_symlinks(false);
        let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("result");
        if path.is_dir() {
            tar.append_dir_all(base, &path)?;
        } else {
            tar.append_path_with_name(&path, base)?;
        }
        tar.finish()?;
    }
    let c = client(me);
    let file = std::fs::File::open(tmp.path())?;
    let len = file.metadata()?.len();
    let res = c
        .http
        .post(format!("{}/api/builders/results/{job}/{name}", c.base))
        .bearer_auth(&me.token)
        .body(reqwest::blocking::Body::sized(file, len))
        .send()?;
    if !res.status().is_success() {
        bail!("{}: the server didn't take it", res.status());
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// T-184: the work folder gets the snapshot's links, and loses them with the snapshot.
    #[test]
    fn a_snapshot_brings_its_links() {
        let home = tempfile::tempdir().unwrap();
        let me = Builder::new(
            Config {
                url: "http://127.0.0.1:9".into(),
                name: "test".into(),
                token_file: String::new(),
                home: Some(home.path().to_owned()),
            },
            String::new(),
        )
        .unwrap();
        // Everything is in the store already, so nothing is fetched.
        let st = me.cfg.store();
        let put = |data: &[u8]| {
            let sha = crate::blobs::sha_of(data);
            st.put(&sha, &mut &data[..]).unwrap();
            sha
        };
        let readme = put(b"hi");
        let entry =
            |path: &str, sha: &str| crate::blobs::Entry { path: path.into(), sha: sha.into(), exec: false, size: 2 };
        let link = |path: &str, target: &str| crate::blobs::Link { path: path.into(), target: target.into() };
        let snapshot = |files: Vec<crate::blobs::Entry>, links: Vec<crate::blobs::Link>| {
            put(&serde_json::to_vec(&Manifest { commit: String::new(), files, links }).unwrap())
        };
        let work = home.path().join("work");

        let m = snapshot(vec![entry("README.md", &readme)], vec![link("crates/x/README.md", "../../README.md")]);
        sync(&me, "work", &m, "", "", "").unwrap();
        assert_eq!(std::fs::read_to_string(work.join("crates/x/README.md")).unwrap(), "hi");
        assert!(work.join("crates/x/README.md").symlink_metadata().unwrap().file_type().is_symlink());

        // The link becomes a file, then goes.
        let m = snapshot(vec![entry("README.md", &readme), entry("crates/x/README.md", &readme)], vec![]);
        sync(&me, "work", &m, "", "", "").unwrap();
        assert!(work.join("crates/x/README.md").symlink_metadata().unwrap().file_type().is_file());
        let m = snapshot(vec![entry("README.md", &readme)], vec![link("assets", "crates")]);
        sync(&me, "work", &m, "", "", "").unwrap();
        assert!(!work.join("crates/x/README.md").exists());
        assert_eq!(std::fs::read_link(work.join("assets")).unwrap(), Path::new("crates"));

        // Nothing leads out of the work folder, or is written through a link.
        let m = snapshot(vec![], vec![link("out", "../../etc")]);
        assert!(sync(&me, "work", &m, "", "", "").is_err());
        let m = snapshot(vec![entry("assets/x", &readme)], vec![link("assets", "crates")]);
        assert!(sync(&me, "work", &m, "", "", "").is_err());
        assert!(!work.join("crates/x").exists());

        // Review of #194, item 1: nor out through another link.
        let m = snapshot(vec![], vec![link("a/b/up", "../.."), link("y", "a/b/up/../../secret")]);
        assert!(sync(&me, "work", &m, "", "", "").is_err());

        // Review of #194, item 2: a sync that fails at a link (a folder with files in its place)
        // still knows the links it made, so the next snapshot isn't written through them.
        let m = snapshot(vec![entry("README.md", &readme)], vec![]);
        sync(&me, "work", &m, "", "", "").unwrap();
        std::fs::create_dir_all(work.join("crates")).unwrap();
        std::fs::create_dir_all(work.join("out")).unwrap();
        std::fs::write(work.join("out/built"), "a build's").unwrap();
        let m = snapshot(vec![entry("README.md", &readme)], vec![link("made", "crates"), link("out", "crates")]);
        assert!(sync(&me, "work", &m, "", "", "").is_err());
        assert!(work.join("made").symlink_metadata().unwrap().file_type().is_symlink(), "the first link was made");
        let m = snapshot(vec![entry("README.md", &readme), entry("made/x", &readme)], vec![]);
        sync(&me, "work", &m, "", "", "").unwrap();
        assert!(work.join("made").symlink_metadata().unwrap().file_type().is_dir(), "the link gave way");
        assert!(!work.join("crates/x").exists(), "written through a link");

        // A link the state doesn't know (a job's command left it): nothing goes through it.
        let outside = home.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), "not the snapshot's").unwrap();
        std::os::unix::fs::symlink(&outside, work.join("left")).unwrap();
        let m = snapshot(vec![entry("README.md", &readme), entry("left/x", &readme)], vec![]);
        let e = sync(&me, "work", &m, "", "", "").unwrap_err().to_string();
        assert!(e.contains("left is a link in the work folder"), "{e}");
        assert!(!outside.join("x").exists(), "written outside the work folder");
        // Nor is anything deleted through one: a file of the last snapshot whose folder a job
        // replaced by a link.
        std::fs::remove_file(work.join("left")).unwrap();
        let m = snapshot(vec![entry("README.md", &readme), entry("left/keep", &readme)], vec![]);
        sync(&me, "work", &m, "", "", "").unwrap();
        std::fs::remove_dir_all(work.join("left")).unwrap();
        std::os::unix::fs::symlink(&outside, work.join("left")).unwrap();
        let m = snapshot(vec![entry("README.md", &readme)], vec![]);
        sync(&me, "work", &m, "", "", "").unwrap();
        assert_eq!(std::fs::read_to_string(outside.join("keep")).unwrap(), "not the snapshot's");
    }

    /// Imaginarium, 2026-12-23: a job that regenerated a golden file with the same length left it
    /// for the next job, whose test then failed on a value no branch had.
    #[test]
    fn a_file_a_job_changed_is_put_back() {
        let home = tempfile::tempdir().unwrap();
        let me = Builder::new(
            Config {
                url: "http://127.0.0.1:9".into(),
                name: "test".into(),
                token_file: String::new(),
                home: Some(home.path().to_owned()),
            },
            String::new(),
        )
        .unwrap();
        let st = me.cfg.store();
        let put = |data: &[u8]| {
            let sha = crate::blobs::sha_of(data);
            st.put(&sha, &mut &data[..]).unwrap();
            sha
        };
        let golden = put(b"190.00");
        let snapshot = |exec: bool| {
            let files = ["golden.txt", "same.txt", "gone.txt"]
                .map(|p| crate::blobs::Entry { path: p.into(), sha: golden.clone(), exec, size: 6 })
                .to_vec();
            put(&serde_json::to_vec(&Manifest { commit: String::new(), files, links: vec![] }).unwrap())
        };
        let m = snapshot(false);
        let work = home.path().join("work");
        let file = work.join("golden.txt");
        let r = sync(&me, "work", &m, "", "", "").unwrap();
        assert_eq!((r["changed"].as_u64(), r["put_back"].as_u64()), (Some(3), Some(0)), "{r}");
        let r = sync(&me, "work", &m, "", "", "").unwrap();
        assert_eq!((r["changed"].as_u64(), r["put_back"].as_u64()), (Some(0), Some(0)), "{r}");

        // The same length, and even the same modification time; another only touched; one deleted.
        let written = file.metadata().unwrap().modified().unwrap();
        std::fs::write(&file, "175.00").unwrap();
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(written).unwrap();
        let touched = written + std::time::Duration::from_secs(60);
        std::fs::File::options().write(true).open(work.join("same.txt")).unwrap().set_modified(touched).unwrap();
        std::fs::remove_file(work.join("gone.txt")).unwrap();
        let r = sync(&me, "work", &m, "", "", "").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "190.00");
        assert_eq!(std::fs::read_to_string(work.join("gone.txt")).unwrap(), "190.00");
        assert_eq!(r["put_back_named"], json!(["golden.txt", "gone.txt"]), "{r}");
        assert_eq!(work.join("same.txt").metadata().unwrap().modified().unwrap(), touched, "nothing to rebuild for it");

        // A link in a file's place, to a file of the same length: the file comes back, the link's
        // target stays.
        let other = home.path().join("other");
        std::fs::write(&other, "175.00").unwrap();
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&other, &file).unwrap();
        sync(&me, "work", &m, "", "", "").unwrap();
        assert!(file.symlink_metadata().unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "190.00");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "175.00");

        // The executable bit alone.
        for exec in [true, false] {
            sync(&me, "work", &snapshot(exec), "", "", "").unwrap();
            assert_eq!(crate::sys::mode(&file.metadata().unwrap()).unwrap() & 0o100 != 0, exec);
        }

        // A work folder from before the stamps, with a leftover in it.
        std::fs::remove_file(work.join(".git/af-stamps.json")).unwrap();
        std::fs::write(&file, "175.00").unwrap();
        sync(&me, "work", &m, "", "", "").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "190.00");
    }

    /// Review of #198, item 1b: what a job left in the work folder's git doesn't run when the
    /// builder's own git brings the next snapshot (it runs with the builder's token in reach).
    #[test]
    fn the_builders_git_runs_nothing_a_job_left() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let me = Builder::new(
            Config {
                url: "http://127.0.0.1:9".into(),
                name: "test".into(),
                token_file: String::new(),
                home: Some(home.path().to_owned()),
            },
            String::new(),
        )
        .unwrap();
        let st = me.cfg.store();
        let put = |data: &[u8]| {
            let sha = crate::blobs::sha_of(data);
            st.put(&sha, &mut &data[..]).unwrap();
            sha
        };
        // The agent's checkout: one commit, bundled as `flow remote` does.
        let src = home.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("README.md"), "hi").unwrap();
        let git = |args: &[&str]| {
            let o = git_at(&src)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["add", "README.md"]);
        git(&["commit", "-q", "-m", "one"]);
        let commit = git(&["rev-parse", "HEAD"]);
        git(&["bundle", "create", "-q", "one.bundle", "HEAD"]);
        let bundle = put(&std::fs::read(src.join("one.bundle")).unwrap());
        let readme = put(b"hi");
        let files = vec![crate::blobs::Entry { path: "README.md".into(), sha: readme, exec: false, size: 2 }];
        let m = put(&serde_json::to_vec(&Manifest { commit: commit.clone(), files, links: vec![] }).unwrap());
        let v = sync(&me, "p/work", &m, &bundle, "p/.git-p", "p/work").unwrap();
        assert_eq!((v["git"].as_bool(), v["cleaned"].as_array().map(Vec::len)), (Some(true), Some(0)), "{v}");

        // A job plants what git would run: a hook, and settings that name a program.
        let work = home.path().join("p/work");
        let ran = home.path().join("ran");
        let plant = home.path().join("plant.sh");
        std::fs::write(&plant, format!("#!/bin/sh\necho \"$0\" >> {}\n", ran.display())).unwrap();
        std::fs::set_permissions(&plant, std::fs::Permissions::from_mode(0o755)).unwrap();
        for hook in ["reference-transaction", "post-index-change"] {
            std::fs::create_dir_all(work.join(".git/hooks")).unwrap();
            std::fs::copy(&plant, work.join(".git/hooks").join(hook)).unwrap();
        }
        let plant = plant.display().to_string();
        for repo in [work.join(".git"), home.path().join("p/.git-p")] {
            for (key, value) in [
                ("core.fsmonitor", plant.as_str()),
                ("core.alternateRefsCommand", plant.as_str()),
                ("filter.x.clean", plant.as_str()),
                ("user.name", "a job"),
            ] {
                let o = std::process::Command::new("git")
                    .args(["config", "--file"])
                    .arg(repo.join("config"))
                    .args([key, value])
                    .output()
                    .unwrap();
                assert!(o.status.success());
            }
        }
        std::fs::write(work.join(".git/info/attributes"), "* filter=x\n").unwrap();
        // The file's time changes, so git reads it again when it moves the index.
        std::fs::write(work.join("README.md"), "ho").unwrap();
        let v = sync(&me, "p/work", &m, &bundle, "p/.git-p", "p/work").unwrap();
        assert!(!ran.exists(), "the builder's git ran {}", std::fs::read_to_string(&ran).unwrap_or_default());
        assert_eq!(v["git"], true, "{v}");
        let cleaned: Vec<&str> = v["cleaned"].as_array().unwrap().iter().filter_map(|k| k.as_str()).collect();
        assert_eq!(
            cleaned,
            ["core.alternaterefscommand", "core.fsmonitor", "filter.x.clean"],
            "what a job may keep stays"
        );

        // A `.git` that leads elsewhere is refused.
        std::fs::rename(work.join(".git"), work.join("real")).unwrap();
        std::fs::write(work.join(".git"), "gitdir: real\n").unwrap();
        assert!(sync(&me, "p/work", &m, &bundle, "p/.git-p", "p/work").is_err());
    }

    /// Review of #196, item 2: a token where a long line is cut into pieces goes whole into one
    /// piece, so the server's redaction, which sees each piece alone, takes it out.
    #[tokio::test]
    async fn a_piece_isnt_cut_inside_a_token() {
        // Wherever the cut would fall in it.
        for before in [20, 7, 43, 1] {
            let token = crate::util::new_secret("af_bld_");
            let mut data = vec![b' '; MAX_LINE - before];
            data.extend(token.as_bytes());
            data.extend(b" end\n");
            let (mut r, mut buf, mut got) = (tokio::io::BufReader::new(&data[..]), Vec::new(), Vec::new());
            while let Some(l) = next_line(&mut r, &mut buf).await.unwrap() {
                assert!(l.len() <= MAX_LINE);
                got.push(l);
            }
            assert_eq!(got.concat().len(), data.len() - 1, "nothing is lost");
            let kept: Vec<String> = got.iter().map(|l| crate::activity::redact(l)).collect();
            let tails: Vec<&str> = kept.iter().map(|g| &g[g.len().saturating_sub(40)..]).collect();
            assert!(!kept.concat().contains(&token[10..]), "{before}: a part of the token is kept: {tails:?}");
            assert!(kept[1].starts_with("[redacted] end"), "{tails:?}");
        }
    }

    /// 02-2: a job's lines come whole up to MAX_LINE, longer ones in pieces that don't split a
    /// character, and bytes that aren't UTF-8 don't end the output.
    #[tokio::test]
    async fn long_and_odd_lines_come_in_pieces() {
        let wide = format!("a{}", "é".repeat(MAX_LINE / 2));
        let mut data = b"short\r\n".to_vec();
        data.extend(vec![b'x'; MAX_LINE + 10]);
        data.push(b'\n');
        data.extend(wide.as_bytes());
        data.extend(b"\n\xff not utf-8\nno newline at the end");
        let (mut r, mut buf, mut got) = (tokio::io::BufReader::new(&data[..]), Vec::new(), Vec::new());
        while let Some(l) = next_line(&mut r, &mut buf).await.unwrap() {
            got.push(l);
        }
        assert_eq!(got.len(), 7, "{:?}", got.iter().map(String::len).collect::<Vec<_>>());
        assert_eq!(got[0], "short");
        assert_eq!((got[1].len(), got[2].as_str()), (MAX_LINE, "xxxxxxxxxx"));
        assert_eq!(format!("{}{}", got[3], got[4]), wide, "cut between characters");
        assert_eq!(got[5], "\u{fffd} not utf-8");
        assert_eq!(got[6], "no newline at the end");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    fn builder(home: &Path) -> Arc<Builder> {
        let cfg = Config {
            url: "http://127.0.0.1:9".into(),
            name: "test".into(),
            token_file: String::new(),
            home: Some(home.to_owned()),
        };
        Arc::new(Builder::new(cfg, String::new()).unwrap())
    }

    /// A snapshot's files arrive as they are (Git for Windows would change line ends), with its
    /// links, and leave with it.
    #[test]
    fn windows_a_snapshot_arrives_as_it_is() {
        let home = tempfile::tempdir().unwrap();
        let me = builder(home.path());
        let st = me.cfg.store();
        let put = |data: &[u8]| {
            let sha = crate::blobs::sha_of(data);
            st.put(&sha, &mut &data[..]).unwrap();
            sha
        };
        let text = put(b"one\ntwo\n");
        let file = |path: &str| crate::blobs::Entry { path: path.into(), sha: text.clone(), exec: false, size: 8 };
        let link = |path: &str, target: &str| crate::blobs::Link { path: path.into(), target: target.into() };
        let snapshot =
            |files, links| put(&serde_json::to_vec(&Manifest { commit: String::new(), files, links }).unwrap());
        let work = home.path().join("work");
        let m = snapshot(
            vec![file("README.md"), file("crates/x/a.rs")],
            vec![link("crates/x/README.md", "../../README.md"), link("all", "crates")],
        );
        for _ in 0..2 {
            sync(&me, "work", &m, "", "", "").unwrap();
            assert_eq!(std::fs::read(work.join("crates/x/README.md")).unwrap(), b"one\ntwo\n");
            assert_eq!(std::fs::read(work.join("all/x/a.rs")).unwrap(), b"one\ntwo\n");
        }
        let m = snapshot(vec![file("README.md")], vec![]);
        sync(&me, "work", &m, "", "", "").unwrap();
        assert!(!work.join("all").exists() && !work.join("crates").exists() && work.join("README.md").is_file());
        assert!(work.join(".git/HEAD").is_file(), "git runs");
    }

    /// One of the server's scripts, run as it will be: (exit code, stdout, stderr).
    async fn run(me: &Arc<Builder>, id: u64, script: &str, stream: bool) -> (i32, String, String) {
        match sh(me, id, script, stream, if stream { 0 } else { 60 }).await.unwrap() {
            Reply::Done { code, stdout, stderr, .. } => (code, stdout.trim().to_owned(), stderr),
            r => panic!("{r:?}"),
        }
    }

    fn lines(me: &Builder) -> Vec<String> {
        let q = me.out.queue.lock().unwrap();
        q.iter().filter_map(|r| if let Reply::Line { text, .. } = r { Some(text.clone()) } else { None }).collect()
    }

    async fn wait(until: impl Fn() -> bool) -> bool {
        for _ in 0..300 {
            if until() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    /// The server's scripts, run for real with Git's sh and the builder program (which must be
    /// built: `cargo build --bin agentflow-builder`).
    #[tokio::test(flavor = "multi_thread")]
    async fn windows_jobs_run_pause_and_stop() {
        let home = tempfile::tempdir().unwrap();
        let me = builder(home.path());
        std::fs::create_dir_all(home.path().join("agentflow/p/work")).unwrap();
        let s = crate::remote::windows_scripts;

        // The machine, twice: the second time its CPU use is known.
        let (_, text, err) = run(&me, 1, &s(0, "", "probe"), false).await;
        let (p, c) = crate::remote::parse_probe(&text, None, 1_000);
        assert!(p.os == "Windows" && p.threads >= 1.0 && p.mem_total_gb > 1.0, "{text}\n{err}");
        assert!(p.mem_free_gb > 0.0 && p.mem_builds_gb > 0.0 && p.disk_free_gb > 0.0, "{text}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (_, text, _) = run(&me, 1, &s(0, "", "probe"), false).await;
        let (p, _) = crate::remote::parse_probe(&text, Some(c), 2_000);
        assert!(p.busy > 0.0 && p.busy <= p.threads, "{text}");
        println!("{text}");

        // A command as it was written, in its folder, with its exit code; no token's place in sight.
        let odd =
            r#"echo "a  b;/c" 'd"e' "$CARGO_BUILD_JOBS" "[$AGENTFLOW_BUILDER_TOKEN_FILE]"; pwd; cmd //c "exit 3""#;
        let (code, _, err) = run(&me, 3, &s(3, odd, "run"), true).await;
        let said = lines(&me);
        assert_eq!((code, said[0].as_str()), (3, r#"a  b;/c d"e 2 []"#), "{said:?} {err}");
        assert!(said[1].ends_with("/agentflow/p/work"), "{said:?}");

        // One that works says 0, and what it left running doesn't keep the job open.
        let start = std::time::Instant::now();
        assert_eq!(run(&me, 5, &s(5, "ping -n 60 127.0.0.1 > /dev/null & exit 0", "run"), true).await.0, 0);
        assert!(start.elapsed() < Duration::from_secs(30), "{:?}", start.elapsed());
        assert_eq!(run(&me, 6, &s(6, "nothing-by-that-name", "run"), true).await.0, 127);

        // More memory than its limit (1 GB) isn't given.
        let big = "powershell -NoProfile -Command '$a = New-Object byte[] 1600000000; if ($a) { echo got-it }'";
        run(&me, 4, &s(4, big, "run"), true).await;
        assert!(!lines(&me).iter().any(|l| l == "got-it"), "{:?}", lines(&me));

        // A job with children counts; paused, it stands still; stopped, nothing of it is left.
        let file = home.path().join("agentflow/p/work/n");
        let count = "(while :; do echo x >> n; sleep 0.1; done) & ping -n 600 127.0.0.1 > /dev/null; wait";
        let (me2, script) = (me.clone(), s(7, count, "run"));
        let job = tokio::spawn(async move { run(&me2, 7, &script, true).await });
        let size = || file.metadata().map(|m| m.len()).unwrap_or(0);
        assert!(wait(|| size() > 6).await, "it counts: {:?}", lines(&me));
        assert_eq!(run(&me, 8, &s(7, "", "state"), false).await.1, "streaming");
        assert_eq!(run(&me, 8, &s(7, "", "pause"), false).await.0, 0);
        let paused = size();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(size(), paused, "paused");
        assert_eq!(run(&me, 8, &s(7, "", "resume"), false).await.0, 0);
        assert!(wait(|| size() > paused).await, "it goes on");
        let (code, _, err) = run(&me, 8, &s(7, "", "stop"), false).await;
        assert_eq!(code, 0, "{err}");
        assert_ne!(tokio::time::timeout(Duration::from_secs(20), job).await.unwrap().unwrap().0, 0);
        let stopped = size();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(size(), stopped, "nothing of it runs");
        assert_eq!(run(&me, 8, &s(7, "", "state"), false).await.1, "gone");
        assert_eq!(run(&me, 8, &s(7, "", "stop"), false).await.0, 0, "stopping an ended job succeeds");
        assert_ne!(run(&me, 8, &s(7, "", "pause"), false).await.0, 0);
        assert!(wait(|| me.builds.0.processes().unwrap().is_empty()).await, "{:?}", me.builds.0.processes());
    }
}
