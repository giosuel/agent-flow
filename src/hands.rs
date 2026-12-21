//! The agents' hands: everything AgentFlow does in the agents' world, as the agents' Unix user.
//!
//! That is: running the owner's buttons (git, gh, build commands in the checkouts), `gh` itself,
//! writing token files, setting up a
//! new project's folder, reading Claude Code's transcripts, and finding which folder an agent
//! process works in.
//!
//! On a single-user install (the server runs as the agents' user) a job simply runs in the
//! server. On a system install the server runs as its own user, which the agents can't read
//! (the owner, 2026-11-11, agreeing to "AgentFlow as its own Unix user"), and sends each job to
//! `agentflow hands`, a small process running as the agents' user, over a Unix socket that only
//! the server's user may use (checked with SO_PEERCRED, getpeereid on a Mac). The server then
//! needs no access to the agents' home folder at all, and no GitHub login of its own.
//!
//! A forged helper (an agent replacing the process) could see the jobs and fake their results;
//! it gains nothing it doesn't have already as that user, and the server's database, tokens and
//! sessions stay out of its reach. That is why no job carries the server's GitHub token: what
//! needs it (gh's reads, AgentFlow's own Merge and Push tag commands) runs in the server.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

/// One thing to do as the agents' user.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "job", rename_all = "snake_case")]
pub enum Job {
    /// A program with its arguments (no shell unless argv says `bash -c`).
    Exec {
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        timeout_s: u64,
    },
    WriteToken {
        path: PathBuf,
        secret: String,
    },
    TokenExists {
        path: PathBuf,
    },
    /// Whether a token file holds the token with this hash (see `tokens::rotates_here`).
    TokenHolds {
        path: PathBuf,
        hash: Vec<u8>,
    },
    /// A project's Claude Code setup in its folder: `.mcp.json` and `.claude/settings.local.json`.
    WriteSetup {
        folder: PathBuf,
        token_file: PathBuf,
        name: String,
        public_url: String,
    },
    SetupPresent {
        folder: PathBuf,
        token_file: PathBuf,
        name: String,
        public_url: String,
    },
    OnboardCheck {
        project: crate::onboard::NewProject,
        taken: crate::onboard::Taken,
    },
    OnboardFiles {
        project: crate::onboard::NewProject,
        folder: PathBuf,
        secret: String,
        token_dir: PathBuf,
        claude_projects: PathBuf,
        public_url: String,
    },
    Transcripts {
        root: PathBuf,
    },
    ReadTranscript {
        root: PathBuf,
        path: PathBuf,
        offset: u64,
        first_at: Option<i64>,
    },
    /// The working folders of these processes (those of the agents' user).
    Cwds {
        pids: Vec<i32>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecOut {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

impl ExecOut {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// A job's answer on the wire: its value, or the error's text (and a code a caller can match).
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply {
    Ok(serde_json::Value),
    Err { message: String, code: Option<String> },
}

/// An error that carries a code across the socket, e.g. "stale".
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct Coded {
    pub code: String,
    pub message: String,
}

static SOCKET: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Where the helper listens; None runs jobs in this process. Set once at start from the config.
pub fn init(socket: Option<PathBuf>) {
    let _ = SOCKET.set(socket);
}

fn socket() -> Option<&'static PathBuf> {
    SOCKET.get().and_then(|s| s.as_ref())
}

/// Runs a job: here, or through the helper. Blocking; see [`run_async`].
pub fn run<T: serde::de::DeserializeOwned>(job: Job) -> anyhow::Result<T> {
    let value = match socket() {
        None => job.execute()?,
        Some(path) => send(path, &job)?,
    };
    Ok(serde_json::from_value(value)?)
}

pub async fn run_async<T: serde::de::DeserializeOwned + Send + 'static>(job: Job) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(move || run(job)).await?
}

/// The helper's answer can be big (a round of transcript), but not unbounded.
const MAX_REPLY: u64 = 256 * 1024 * 1024;

fn send(path: &Path, job: &Job) -> anyhow::Result<serde_json::Value> {
    let mut stream = UnixStream::connect(path)
        .with_context(|| format!("the agents' helper isn't running ({}): start agentflow-hands", path.display()))?;
    let wait = match job {
        Job::Exec { timeout_s, .. } => Duration::from_secs(timeout_s + 30),
        _ => Duration::from_secs(300),
    };
    stream.set_read_timeout(Some(wait))?;
    serde_json::to_writer(&mut stream, job)?;
    stream.write_all(b"\n")?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut line = Vec::new();
    BufReader::new(std::io::Read::take(&stream, MAX_REPLY)).read_until(b'\n', &mut line)?;
    match serde_json::from_slice::<Reply>(&line).context("a broken answer from the agents' helper")? {
        Reply::Ok(v) => Ok(v),
        Reply::Err { message, code: Some(code) } => Err(Coded { code, message }.into()),
        Reply::Err { message, code: None } => bail!("{message}"),
    }
}

fn to_value<T: Serialize>(v: T) -> anyhow::Result<serde_json::Value> {
    Ok(serde_json::to_value(v)?)
}

impl Job {
    /// Does it, as whoever runs this process.
    pub fn execute(self) -> anyhow::Result<serde_json::Value> {
        match self {
            Job::Exec { argv, cwd, timeout_s } => to_value(exec(&argv, cwd.as_deref(), timeout_s)?),
            Job::WriteToken { path, secret } => to_value(crate::tokens::write_token_file_here(&path, &secret)?),
            Job::TokenExists { path } => to_value(path.exists()),
            Job::TokenHolds { path, hash } => to_value(crate::tokens::file_holds(&path, &hash)),
            Job::WriteSetup { folder, token_file, name, public_url } => {
                to_value(crate::onboard::write_setup(&folder, &token_file, &name, &public_url)?)
            }
            Job::SetupPresent { folder, token_file, name, public_url } => {
                to_value(crate::onboard::setup_present(&folder, &token_file, &name, &public_url))
            }
            Job::OnboardCheck { mut project, taken } => {
                let folder = crate::onboard::check(&mut project, &taken)?;
                to_value((project, folder))
            }
            Job::OnboardFiles { project, folder, secret, token_dir, claude_projects, public_url } => to_value(
                crate::onboard::create_files(&project, &folder, &secret, &token_dir, &claude_projects, &public_url)?,
            ),
            Job::Transcripts { root } => to_value(crate::usage::transcripts(&root)),
            Job::ReadTranscript { root, path, offset, first_at } => {
                match crate::usage::read_new(&root, &path, offset, first_at) {
                    Ok(read) => to_value(read),
                    Err(e)
                        if e.downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                    {
                        Err(Coded { code: "gone".into(), message: format!("{}: {e}", path.display()) }.into())
                    }
                    Err(e) => Err(e),
                }
            }
            Job::Cwds { pids } => {
                to_value(pids.into_iter().filter_map(|pid| Some((pid, cwd(pid)?))).collect::<Vec<_>>())
            }
        }
    }
}

/// The folder a process works in, if it's this user's.
#[cfg(not(target_os = "macos"))]
fn cwd(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(target_os = "macos")]
fn cwd(pid: i32) -> Option<PathBuf> {
    crate::macos::cwd(pid)
}

/// How long a command's output is still read once the command itself has ended: for what its
/// pipes still hold, not for a background process it left that keeps them open.
const OUTPUT_GRACE: Duration = Duration::from_secs(2);

/// Kills a command's whole process group: the command and everything it started.
pub fn kill_group(pid: u32) {
    if let Some(pid) = i32::try_from(pid).ok().and_then(rustix::process::Pid::from_raw) {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
}

/// What a command wrote so far.
type Captured = std::sync::Arc<std::sync::Mutex<Vec<u8>>>;

/// Reads up to 1 MB of a pipe into a buffer others can look at, and drops the rest. Says when the
/// pipe is closed: every process that held it is gone.
fn read_capped<R: std::io::Read + Send + 'static>(mut from: R) -> (Captured, std::sync::mpsc::Receiver<()>) {
    let buf = Captured::default();
    let (done, closed) = std::sync::mpsc::channel();
    let b = buf.clone();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match from.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let mut b = b.lock().unwrap_or_else(|e| e.into_inner());
                    let room = (1usize << 20).saturating_sub(b.len());
                    b.extend_from_slice(&chunk[..n.min(room)]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = done.send(());
    });
    (buf, closed)
}

/// A command with a time limit; its output is cut at 1 MB each. It gets no environment from the
/// server: what runs here is the agents' to watch, so the server's GitHub token never comes here.
///
/// It runs in a process group of its own, so the limit ends everything it started and not only
/// the shell. And it's over when the command is: a background process that still holds its output
/// (`server &`) is killed after a moment instead of being waited for (it kept a button "running"
/// until that process ended; one that doesn't hold the output lives on).
fn exec(argv: &[String], cwd: Option<&Path>, timeout_s: u64) -> anyhow::Result<ExecOut> {
    use std::os::unix::process::CommandExt;
    let (program, args) = argv.split_first().context("an empty command")?;
    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn().with_context(|| format!("couldn't start {program}"))?;
    let (out, out_closed) = read_capped(child.stdout.take().unwrap());
    let (err, err_closed) = read_capped(child.stderr.take().unwrap());
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout_s);
    let mut timed_out = false;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if std::time::Instant::now() >= deadline {
            kill_group(child.id());
            let _ = child.wait();
            timed_out = true;
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // The rest of its output. Whoever still holds a pipe after the grace is killed; one that left
    // the group can't be, and isn't waited for either.
    let until = std::time::Instant::now() + OUTPUT_GRACE;
    let closed = |rx: &std::sync::mpsc::Receiver<()>, until: std::time::Instant| {
        rx.recv_timeout(until.saturating_duration_since(std::time::Instant::now())).is_ok()
    };
    if !(closed(&out_closed, until) && closed(&err_closed, until)) {
        kill_group(child.id());
        let until = std::time::Instant::now() + OUTPUT_GRACE;
        let _ = closed(&out_closed, until) && closed(&err_closed, until);
    }
    let text = |b: &Captured| String::from_utf8_lossy(&b.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
    Ok(ExecOut { code: status.and_then(|s| s.code()), stdout: text(&out), stderr: text(&err), timed_out })
}

// ---------------------------------------------------------------------------------------------
// The helper process: `agentflow hands`

/// Serves jobs on `socket` to the user `allow_uid` only, until killed.
pub fn serve(socket: &Path, allow_uid: u32) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket).with_context(|| format!("listening on {}", socket.display()))?;
    // The folder (made by setup) lets only the server's group in; the socket itself is ours.
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o660))?;
    eprintln!("agentflow hands: serving jobs on {} for uid {allow_uid}", socket.display());
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        std::thread::spawn(move || {
            if let Err(e) = handle(stream, allow_uid) {
                eprintln!("agentflow hands: {e:#}");
            }
        });
    }
    Ok(())
}

/// The uid and pid of the process at the other end of the socket (SO_PEERCRED).
#[cfg(target_os = "linux")]
fn peer(stream: &UnixStream) -> anyhow::Result<(u32, i32)> {
    let peer = rustix::net::sockopt::socket_peercred(stream)?;
    Ok((peer.uid.as_raw(), peer.pid.as_raw_nonzero().get()))
}

/// The same on a Mac: getpeereid and LOCAL_PEERPID.
#[cfg(target_os = "macos")]
fn peer(stream: &UnixStream) -> anyhow::Result<(u32, i32)> {
    Ok(crate::macos::peer(std::os::fd::AsFd::as_fd(stream))?)
}

/// `agentflow setup` makes the helper on Linux and on a Mac; anywhere else it refuses every
/// connection, since it can't tell who connects.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peer(_: &UnixStream) -> anyhow::Result<(u32, i32)> {
    bail!("agentflow hands runs on Linux and macOS only")
}

/// Requests are small; a setup's text is the largest.
const MAX_REQUEST: u64 = 4 * 1024 * 1024;

fn handle(mut stream: UnixStream, allow_uid: u32) -> anyhow::Result<()> {
    let (uid, pid) = peer(&stream)?;
    if uid != allow_uid {
        bail!("refused a connection from uid {uid} (pid {pid})");
    }
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut line = Vec::new();
    BufReader::new(std::io::Read::take(&stream, MAX_REQUEST)).read_until(b'\n', &mut line)?;
    let reply = match serde_json::from_slice::<Job>(&line) {
        Err(e) => Reply::Err { message: format!("not a job: {e}"), code: None },
        Ok(job) => match job.execute() {
            Ok(v) => Reply::Ok(v),
            Err(e) => match e.downcast::<Coded>() {
                Ok(c) => Reply::Err { message: c.message, code: Some(c.code) },
                Err(e) => Reply::Err { message: format!("{e:#}"), code: None },
            },
        },
    };
    serde_json::to_writer(&mut stream, &reply)?;
    stream.write_all(b"\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Waits until the helper takes connections: its socket's file is there a moment before it
    /// listens, and a job sent then is refused (seen on a Mac).
    fn listening(sock: &Path) {
        while UnixStream::connect(sock).is_err() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn jobs_over_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("hands.sock");
        let me = rustix::process::getuid().as_raw();
        let s = sock.clone();
        std::thread::spawn(move || serve(&s, me));
        listening(&sock);
        let out: ExecOut = serde_json::from_value(
            send(
                &sock,
                &Job::Exec {
                    argv: vec!["sh".into(), "-c".into(), "echo hi; echo err >&2; exit 3".into()],
                    cwd: None,
                    timeout_s: 5,
                },
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!((out.code, out.stdout.as_str(), out.stderr.as_str()), (Some(3), "hi\n", "err\n"));
        let slow: ExecOut = serde_json::from_value(
            send(&sock, &Job::Exec { argv: vec!["sleep".into(), "5".into()], cwd: None, timeout_s: 1 }).unwrap(),
        )
        .unwrap();
        assert!(slow.timed_out && slow.code.is_none());
    }

    /// T-164: a command is over when it is, whatever it left in the background holding its output,
    /// and the time limit ends everything it started.
    #[test]
    fn exec_ends_with_its_command_and_its_limit_ends_the_whole_tree() {
        let sh = |script: &str| vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()];
        let dir = tempfile::tempdir().unwrap();
        let alive = |file: &str| {
            let pid = std::fs::read_to_string(dir.path().join(file)).unwrap();
            // Gone, or a zombie nobody reaped yet.
            std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
                .is_ok_and(|stat| !stat.rsplit(')').next().unwrap_or("").trim_start().starts_with('Z'))
        };
        // A killed process is gone a moment after its pipes close.
        let gone = |file: &str| {
            (0..100).any(|_| {
                !alive(file) || {
                    std::thread::sleep(Duration::from_millis(20));
                    false
                }
            })
        };
        let t = std::time::Instant::now();
        let out = exec(&sh("sleep 30 & echo $! > bg; echo started"), Some(dir.path()), 30).unwrap();
        assert_eq!((out.code, out.stdout.as_str(), out.timed_out), (Some(0), "started\n", false));
        assert!(t.elapsed() < Duration::from_secs(10), "waited {:?} for the background sleep", t.elapsed());
        assert!(gone("bg"), "what held its output is gone");
        // One that doesn't hold the output isn't waited for, and lives on.
        let out = exec(&sh("sleep 30 >/dev/null 2>&1 & echo $! > quiet; echo started"), Some(dir.path()), 30).unwrap();
        assert_eq!(out.stdout, "started\n");
        assert!(alive("quiet"), "a background process that let go of the output stays");
        let quiet: i32 = std::fs::read_to_string(dir.path().join("quiet")).unwrap().trim().parse().unwrap();
        let _ = rustix::process::kill_process(
            rustix::process::Pid::from_raw(quiet).unwrap(),
            rustix::process::Signal::KILL,
        );

        let t = std::time::Instant::now();
        let out = exec(&sh("sleep 30 & echo $! > child; echo before; wait"), Some(dir.path()), 1).unwrap();
        assert!(out.timed_out && out.code.is_none());
        assert_eq!(out.stdout, "before\n", "what it said before the limit");
        assert!(t.elapsed() < Duration::from_secs(10), "the limit killed sh only: waited {:?}", t.elapsed());
        assert!(gone("child"), "the limit ended what the command started");
    }

    #[test]
    fn other_users_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("hands.sock");
        let s = sock.clone();
        let someone_else = rustix::process::getuid().as_raw() + 1;
        std::thread::spawn(move || serve(&s, someone_else));
        listening(&sock);
        // The connection is dropped without an answer (reset, or an empty reply).
        assert!(send(&sock, &Job::TokenExists { path: dir.path().into() }).is_err());
    }
}
