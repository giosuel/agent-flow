//! Builders: agents run builds and tests on a stronger machine with
//! `flow remote --name "<what it is>" -- <command>`.
//! A builder connects itself to the server (`agentflow-builder`, see `crate::builders`); SSH
//! builders are gone (the owner, 2026-11-17: "can we remove SSH builders overall? like even the
//! option to have one"). AgentFlow brings the project's work folder there to the agent's snapshot,
//! queues and starts the job when the machine has room, streams its output to the agent and the
//! job's page (the Log gets its start and its end), and sends results back.
//!
//! The owner, 2026-11-11: "lets make sure cache is used effectively and as little as possible is
//! rebuilt or moved over the network all the time" and "lets make it so the cap is dynamic, based
//! on whether other processes are using it right now or not. we can also build multiple things if
//! there is enough processing power".
//!
//! - **Little over the network:** each project has one work folder there; only files the builder
//!   doesn't have travel (by content), and only files that changed are rewritten, so cargo rebuilds
//!   exactly what changed. The target folder stays next to it between jobs.
//! - **Dynamic limits:** a job runs in a systemd unit of its own, at low CPU and IO weight and
//!   niceness, so it gets what the owner isn't using. Another job starts while enough threads and
//!   memory are free; when memory runs short, the newest job is frozen until there's room again.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::Serialize;
use tokio::io::AsyncWriteExt;

use crate::config::BuildServer;
use crate::q;
use crate::sql::{Conn, Row};
use crate::util::now_ms;

// ---------------------------------------------------------------------------------------------
// Scripts

/// Runs a shell script on a builder (with `sh`, in its home) and returns its output.
pub async fn run_script(
    _data_dir: &Path,
    server: &BuildServer,
    script: &str,
    timeout: Duration,
) -> anyhow::Result<String> {
    let script = script.to_owned();
    let (code, stdout, stderr) = crate::builders::hub()
        .ask(
            &server.name,
            |id| crate::builders::Request::Sh { id, script, stream: false, timeout_s: timeout.as_secs() },
            timeout + Duration::from_secs(5),
        )
        .await?;
    if code != 0 {
        bail!("{}", stderr.trim().lines().last().unwrap_or("failed"));
    }
    Ok(stdout)
}

/// Quotes a word for `sh`.
pub fn sh_quote(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_./=:,+@%".contains(&c)) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

// ---------------------------------------------------------------------------------------------
// What the server is doing: probes

/// The server as last seen.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Probe {
    /// When it was probed last, whether it answered or not.
    pub at: i64,
    /// When it last answered: an offline builder's "last seen" (0: not since AgentFlow started).
    pub seen: i64,
    pub online: bool,
    pub error: String,
    pub model: String,
    pub threads: f64,
    /// Threads busy: everything, and the builds' share (the build user's processes).
    pub busy: f64,
    pub builds: f64,
    pub mem_total_gb: f64,
    pub mem_free_gb: f64,
    pub mem_builds_gb: f64,
    pub gpu_name: String,
    pub gpu_util: f64,
    pub disk_free_gb: f64,
    pub disk_total_gb: f64,
    /// Its system, as `uname -s` says: "Linux" or "Darwin" (macOS), or "Windows"; empty before it
    /// answered.
    pub os: String,
}

/// A builder's system, which decides how its jobs run (and pause, and stop): each in a systemd
/// unit on Linux, a process group on a Mac, a job object on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Os {
    Linux,
    Mac,
    Windows,
}

impl Probe {
    fn system(&self) -> Os {
        match self.os.as_str() {
            "Darwin" => Os::Mac,
            "Windows" => Os::Windows,
            _ => Os::Linux,
        }
    }
    /// Threads the owner (everything that isn't a build) is using.
    pub fn yours(&self) -> f64 {
        (self.busy - self.builds).max(0.0)
    }
    pub fn free_threads(&self) -> f64 {
        (self.threads - self.busy).max(0.0)
    }
    pub fn mem_yours_gb(&self) -> f64 {
        (self.mem_total_gb - self.mem_free_gb - self.mem_builds_gb).max(0.0)
    }
}

/// What a builder runs to say what it has and what's in use. On Linux from /proc and its user's
/// cgroup; on a Mac (no /proc, no cgroups) CPU use comes straight from `ps` (`cpu <busy>
/// <builds>`, in threads), free memory from `vm_stat`, and the builds' memory is its user's
/// processes' resident memory. On Windows, where Git's sh runs this, the builder program itself
/// says all of it but the GPU.
const PROBE: &str = r#"if [ -n "${AGENTFLOW_BUILDER:-}" ]; then
"$AGENTFLOW_BUILDER" probe
echo "gpu $(nvidia-smi --query-gpu=name,utilization.gpu --format=csv,noheader,nounits 2>/dev/null | head -1)"
elif [ "$(uname -s)" = Darwin ]; then
u=$(id -un)
echo "os Darwin"
echo "cpu $(ps -A -o %cpu= | awk '{s += $1} END {printf "%.2f", s / 100}') $(ps -U "$u" -o %cpu= | awk '{s += $1} END {printf "%.2f", s / 100}')"
echo "nproc $(sysctl -n hw.logicalcpu)"
echo "mem MemTotal: $(($(sysctl -n hw.memsize) / 1024)) kB"
vm_stat | awk -v p="$(sysctl -n hw.pagesize)" '/^Pages (free|inactive|speculative):/ {gsub(/\./, "", $NF); s += $NF} END {printf "mem MemAvailable: %d kB\n", s * p / 1024}'
echo "slice 0 $(ps -U "$u" -o rss= | awk '{s += $1} END {printf "%d", s * 1024}')"
echo "model $(sysctl -n machdep.cpu.brand_string)"
echo "disk $(df -Pk "$HOME" | tail -1)"
else
echo "os Linux"
echo "stat $(head -1 /proc/stat)"
echo "nproc $(nproc)"
grep -E '^(MemTotal|MemAvailable):' /proc/meminfo | sed 's/^/mem /'
u=$(id -u)
echo "slice $(grep usage_usec /sys/fs/cgroup/user.slice/user-$u.slice/cpu.stat 2>/dev/null | cut -d' ' -f2) $(cat /sys/fs/cgroup/user.slice/user-$u.slice/memory.current 2>/dev/null)"
echo "model $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2)"
echo "gpu $(nvidia-smi --query-gpu=name,utilization.gpu --format=csv,noheader,nounits 2>/dev/null | head -1)"
echo "disk $(df -Pk "$HOME" | tail -1)"
fi
"#;

/// The counters a probe needs from the one before to work out CPU use.
#[derive(Debug, Clone, Copy, Default)]
pub struct Counters {
    at: i64,
    total: u64,
    idle: u64,
    slice_usec: u64,
}

/// Reads the probe script's output; CPU use is the difference to `prev`.
pub fn parse_probe(text: &str, prev: Option<Counters>, at: i64) -> (Probe, Counters) {
    let mut p = Probe { at, seen: at, online: true, ..Default::default() };
    let mut c = Counters { at, ..Default::default() };
    // A Mac says its CPU use outright (threads busy, and the builds' share).
    let mut cpu: Option<(f64, f64)> = None;
    for line in text.lines() {
        let (key, rest) = line.split_once(' ').unwrap_or((line, ""));
        let nums: Vec<u64> = rest.split_whitespace().filter_map(|w| w.parse().ok()).collect();
        match key {
            "stat" => {
                // cpu user nice system idle iowait irq softirq steal …
                c.total = nums.iter().take(8).sum();
                c.idle = nums.get(3).copied().unwrap_or(0) + nums.get(4).copied().unwrap_or(0);
            }
            "os" => p.os = rest.trim().to_owned(),
            "cpu" => {
                let n: Vec<f64> = rest.split_whitespace().filter_map(|w| w.parse().ok()).collect();
                cpu = Some((n.first().copied().unwrap_or(0.0), n.get(1).copied().unwrap_or(0.0)));
            }
            "nproc" => p.threads = nums.first().copied().unwrap_or(0) as f64,
            "mem" if rest.starts_with("MemTotal:") => {
                p.mem_total_gb = nums.first().copied().unwrap_or(0) as f64 / 1048576.0
            }
            "mem" if rest.starts_with("MemAvailable:") => {
                p.mem_free_gb = nums.first().copied().unwrap_or(0) as f64 / 1048576.0
            }
            "slice" => {
                c.slice_usec = nums.first().copied().unwrap_or(0);
                p.mem_builds_gb = nums.get(1).copied().unwrap_or(0) as f64 / 1073741824.0;
            }
            "model" => p.model = rest.trim().to_owned(),
            "gpu" => {
                if let Some((name, util)) = rest.rsplit_once(',') {
                    p.gpu_name = name.trim().to_owned();
                    p.gpu_util = util.trim().parse().unwrap_or(0.0);
                }
            }
            "disk" => {
                // filesystem 1K-blocks used available capacity mount
                let n: Vec<u64> = rest.split_whitespace().skip(1).filter_map(|w| w.parse().ok()).collect();
                p.disk_total_gb = n.first().copied().unwrap_or(0) as f64 / 1048576.0;
                p.disk_free_gb = n.get(2).copied().unwrap_or(0) as f64 / 1048576.0;
            }
            _ => {}
        }
    }
    if let Some(prev) = prev
        && c.total > prev.total
        && c.at > prev.at
    {
        let busy = 1.0 - (c.idle.saturating_sub(prev.idle)) as f64 / (c.total - prev.total) as f64;
        p.busy = (busy * p.threads).clamp(0.0, p.threads);
        let secs = (c.at - prev.at) as f64 / 1000.0;
        p.builds = ((c.slice_usec.saturating_sub(prev.slice_usec)) as f64 / 1e6 / secs).clamp(0.0, p.busy);
    }
    if let Some((busy, builds)) = cpu {
        p.busy = busy.clamp(0.0, p.threads);
        p.builds = builds.clamp(0.0, p.busy);
    }
    (p, c)
}

// ---------------------------------------------------------------------------------------------
// The live state, shared by the scheduler and the pages

#[derive(Default)]
pub struct ServerLive {
    pub probe: Probe,
    counters: Option<Counters>,
    /// The owner paused builds: nothing starts, running jobs are frozen.
    pub paused: bool,
    /// Why its jobs can read the builder's own token, as its last job's check found (T-168);
    /// None where it's hidden from them, or before a job ran.
    pub token_open: Option<String>,
    /// Each project's work folder there (and the shared cache), in GB, and when that was measured.
    pub sizes: Vec<(String, f64)>,
    sizes_at: i64,
}

#[derive(Default)]
pub struct Live {
    /// The build servers, from the database (the Settings page changes them).
    pub list: Vec<BuildServer>,
    pub servers: HashMap<String, ServerLive>,
    /// Jobs whose task is alive here (copying, running, winding up), and how to stop each; None
    /// once it was told. A cancelled job keeps its slot while it's in here.
    running: HashMap<i64, Option<tokio::sync::oneshot::Sender<()>>>,
    /// When a page last asked: probes run every few seconds while someone looks or jobs run.
    pub watched_at: i64,
    /// When each job's `flow remote` last asked for its output: a job nobody follows any more is
    /// cancelled (see ORPHANED_AFTER).
    pub followed: HashMap<i64, i64>,
}

/// A job whose `flow remote` hasn't asked for its output this long is cancelled: its client is
/// gone (killed, timed out) and nobody gets its result (the owner, 2026-11-17: "yes, jobs like
/// this should be cancelled", after a fuzz job ran on for 45 minutes with its client killed and
/// held the builder's memory). Longer than `flow remote` waits out an AgentFlow restart (2 min).
pub const ORPHANED_AFTER_MS: i64 = 10 * 60_000;

/// Clocks of jobs that ended are dropped after this long.
const FORGET_FOLLOWED_MS: i64 = 24 * 3600 * 1000;

/// Jobs among `active` (one server's) nobody has followed for ORPHANED_AFTER_MS. A job seen for
/// the first time (new, or after a restart) starts its clock now. `followed` holds every server's
/// jobs, so another server's clocks stay: only those untouched for a day go. (Dropping all that
/// weren't this server's reset the other servers' clocks every round: with two builders no job was
/// ever an orphan, and on 2026-11-26 a job lost in a builder restart held Imaginarium's slot.)
pub fn orphans(followed: &mut HashMap<i64, i64>, active: &[i64], now: i64) -> Vec<i64> {
    followed.retain(|id, at| active.contains(id) || now - *at < FORGET_FOLLOWED_MS);
    active.iter().filter(|id| now - *followed.entry(**id).or_insert(now) > ORPHANED_AFTER_MS).copied().collect()
}

pub type Shared = Arc<Mutex<Live>>;

// ---------------------------------------------------------------------------------------------
// Jobs

#[derive(Debug, Clone, Serialize)]
pub struct Job {
    pub id: i64,
    /// What it is, in a few words ("Tests for PR #170"); '' for jobs from before names (D-275).
    pub name: String,
    pub server: String,
    pub project_id: i64,
    pub project: String,
    pub actor: String,
    pub dir: String,
    pub subdir: String,
    pub command: Vec<String>,
    pub fetch: Vec<String>,
    pub gpu: bool,
    pub state: String,
    pub reason: String,
    pub exit_code: Option<i64>,
    pub commit_sha: String,
    pub dirty: i64,
    pub threads: Option<i64>,
    pub sent_bytes: Option<i64>,
    pub lines: i64,
    pub warnings: i64,
    pub errors: i64,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    /// A snapshot of the agent's working tree in the server's store (`flow remote`), for builders
    /// that connect themselves; empty: the server reads `dir` (the SSH path).
    pub manifest: String,
    pub bundle: String,
    /// Runs in the builder's home (`flow remote --setup`): installing tools, no working tree.
    pub setup: bool,
    /// What came back, kept on the server for `flow remote` to fetch.
    pub artifacts: Vec<String>,
    /// Its work folder and target on the builder: 0 is the project's first.
    pub slot: i64,
}

impl Job {
    pub fn command_line(&self) -> String {
        self.command.iter().map(|w| sh_quote(w)).collect::<Vec<_>>().join(" ")
    }
    pub fn is_finished(&self) -> bool {
        matches!(self.state.as_str(), "done" | "failed" | "cancelled")
    }
    /// Its title: its name, or its command for a job from before names.
    pub fn title(&self) -> String {
        if self.name.is_empty() { self.command_line() } else { self.name.clone() }
    }
    pub fn target(&self) -> String {
        format!("job-{}", self.id)
    }
}

const JOB_COLUMNS: &str =
    "j.id, j.server, j.project_id, p.slug, j.actor, j.dir, j.subdir, j.command, j.fetch_paths, j.gpu, j.state,
     j.reason, j.exit_code, j.commit_sha, j.dirty, j.threads, j.sent_bytes, j.output_lines, j.warnings, j.errors, j.created_at,
     j.started_at, j.finished_at, j.manifest, j.bundle, j.setup, j.artifacts, j.slot, j.name";

fn job_from_row(r: &Row) -> anyhow::Result<Job> {
    let list = |s: String| serde_json::from_str::<Vec<String>>(&s).unwrap_or_default();
    Ok(Job {
        id: r.get(0)?,
        name: r.get(28)?,
        server: r.get(1)?,
        project_id: r.get(2)?,
        project: r.get(3)?,
        actor: r.get(4)?,
        dir: r.get(5)?,
        subdir: r.get(6)?,
        command: list(r.get(7)?),
        fetch: list(r.get(8)?),
        gpu: r.get(9)?,
        state: r.get(10)?,
        reason: r.get(11)?,
        exit_code: r.get(12)?,
        commit_sha: r.get(13)?,
        dirty: r.get(14)?,
        threads: r.get(15)?,
        sent_bytes: r.get(16)?,
        lines: r.get(17)?,
        warnings: r.get(18)?,
        errors: r.get(19)?,
        created_at: r.get(20)?,
        started_at: r.get(21)?,
        finished_at: r.get(22)?,
        manifest: r.get(23)?,
        bundle: r.get(24)?,
        setup: r.get(25)?,
        artifacts: list(r.get(26)?),
        slot: r.get(27)?,
    })
}

pub async fn get(conn: &mut Conn, id: i64) -> anyhow::Result<Option<Job>> {
    q!(format!("SELECT {JOB_COLUMNS} FROM remote_jobs j JOIN projects p ON p.id = j.project_id WHERE j.id = ?1"), id)
        .opt(conn)
        .await
        .and_then(|o| o.map(|r| job_from_row(&r)).transpose())
}

/// The newest jobs, of one server or all.
pub async fn recent(conn: &mut Conn, server: Option<&str>, limit: i64) -> anyhow::Result<Vec<Job>> {
    let rows = q!(
        format!(
            "SELECT {JOB_COLUMNS} FROM remote_jobs j JOIN projects p ON p.id = j.project_id
         WHERE (?1 IS NULL OR j.server = ?1) ORDER BY j.id DESC LIMIT ?2"
        ),
        server,
        limit
    )
    .rows(conn)
    .await
    .map(|v| v.into_iter().map(|r| job_from_row(&r)))?;
    rows.collect::<Result<_, _>>()
}

pub async fn in_state(conn: &mut Conn, server: &str, states: &[&str]) -> anyhow::Result<Vec<Job>> {
    let rows = q!(
        format!(
            "SELECT {JOB_COLUMNS} FROM remote_jobs j JOIN projects p ON p.id = j.project_id
         WHERE j.server = ?1 AND j.state IN ({}) ORDER BY j.id",
            crate::sql::list(2, states.len())
        ),
        server
    )
    .bind_all(states.iter().copied())
    .rows(conn)
    .await
    .map(|v| v.into_iter().map(|r| job_from_row(&r)))?;
    rows.collect::<Result<_, _>>()
}

/// Which of a build server's jobs its page lists (D-277).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Show {
    All,
    Failed,
    /// Not over yet: running, paused or waiting.
    Running,
}

impl Show {
    pub fn parse(s: &str) -> Self {
        match s {
            "failed" => Show::Failed,
            "running" => Show::Running,
            _ => Show::All,
        }
    }

    /// Its value in the page's address (`?show=`), "" for all.
    pub fn key(self) -> &'static str {
        match self {
            Show::All => "",
            Show::Failed => "failed",
            Show::Running => "running",
        }
    }

    fn sql(self) -> &'static str {
        match self {
            Show::All => "1 = 1",
            Show::Failed => "j.state = 'failed'",
            Show::Running => "j.state IN ('running', 'paused', 'queued')",
        }
    }
}

/// A build server's jobs, counted: in all, failed and not over yet (the page's filters), the
/// first one's time, those since `today` and how many of them failed, and when the last finished.
#[derive(Debug, Clone, Default)]
pub struct Counts {
    pub all: i64,
    pub failed: i64,
    pub running: i64,
    pub first: Option<i64>,
    pub today: i64,
    pub today_failed: i64,
    pub last_finished: Option<i64>,
}

impl Counts {
    /// How many jobs `show` lists.
    pub fn of(&self, show: Show) -> i64 {
        match show {
            Show::All => self.all,
            Show::Failed => self.failed,
            Show::Running => self.running,
        }
    }
}

pub async fn counts(conn: &mut Conn, server: &str, today: i64) -> anyhow::Result<Counts> {
    q!("SELECT count(*), count(CASE WHEN state = 'failed' THEN 1 END), count(CASE WHEN state IN ('running', 'paused', 'queued') THEN 1 END),
                min(created_at), count(CASE WHEN created_at >= ?2 THEN 1 END), count(CASE WHEN created_at >= ?2 AND state = 'failed' THEN 1 END),
                max(finished_at)
         FROM remote_jobs WHERE server = ?1", server, today).row(conn).await.and_then(|r| -> anyhow::Result<_> { let r = &r; Ok(Counts {
                all: r.get(0)?,
                failed: r.get(1)?,
                running: r.get(2)?,
                first: r.get(3)?,
                today: r.get(4)?,
                today_failed: r.get(5)?,
                last_finished: r.get(6)?,
            }) })
}

/// One page of a build server's jobs, the newest first: `limit` of those `show` lists, from `offset`.
pub async fn history(conn: &mut Conn, server: &str, show: Show, limit: i64, offset: i64) -> anyhow::Result<Vec<Job>> {
    let rows = q!(
        format!(
            "SELECT {JOB_COLUMNS} FROM remote_jobs j JOIN projects p ON p.id = j.project_id
         WHERE j.server = ?1 AND {} ORDER BY j.id DESC LIMIT ?2 OFFSET ?3",
            show.sql()
        ),
        server,
        limit,
        offset
    )
    .rows(conn)
    .await
    .map(|v| v.into_iter().map(|r| job_from_row(&r)))?;
    rows.collect::<Result<_, _>>()
}

/// Moves a job from one state to another; false when it isn't in `from` any more (the scheduler
/// decides on what it read before it asked the builder: a cancel since then must stand).
async fn move_state(conn: &mut Conn, id: i64, from: &str, to: &str, reason: &str) -> anyhow::Result<bool> {
    let n = q!("UPDATE remote_jobs SET state = ?3, reason = ?4 WHERE id = ?1 AND state = ?2", id, from, to, reason)
        .exec(conn)
        .await?;
    Ok(n > 0)
}

/// Jobs that are over here but still hold their slot on a builder: their unit there has yet to be
/// stopped (`stop_pending`), or their task here (`alive`) is still at it, e.g. copying files.
async fn held(conn: &mut Conn, server: &str, alive: &[i64]) -> anyhow::Result<Vec<Job>> {
    let rows = q!(
        format!(
            "SELECT {JOB_COLUMNS} FROM remote_jobs j JOIN projects p ON p.id = j.project_id
         WHERE j.server = ?1 AND j.state IN ('done', 'failed', 'cancelled')
           AND (j.stop_pending = 1 OR j.id IN ({})) ORDER BY j.id",
            crate::sql::list(2, alive.len())
        ),
        server
    )
    .bind_all(alive.iter().copied())
    .rows(conn)
    .await
    .map(|v| v.into_iter().map(|r| job_from_row(&r)))?;
    rows.collect::<Result<_, _>>()
}

/// The jobs of a builder whose unit there has yet to be stopped.
async fn to_stop(conn: &mut Conn, server: &str) -> anyhow::Result<Vec<i64>> {
    let rows = q!("SELECT id FROM remote_jobs WHERE server = ?1 AND stop_pending = 1 ORDER BY id", server)
        .col(conn)
        .await
        .map(|v| v.into_iter().map(anyhow::Ok))?;
    rows.collect::<Result<_, _>>()
}

async fn set_stop_pending(conn: &mut Conn, id: i64, on: bool) -> anyhow::Result<()> {
    q!("UPDATE remote_jobs SET stop_pending = ?2 WHERE id = ?1", id, on).exec(conn).await?;
    Ok(())
}

/// A path to bring back: relative, inside the checkout (or its target folder), no `..`.
pub fn check_fetch(p: &str) -> anyhow::Result<()> {
    let ok = !p.is_empty()
        && !p.starts_with('/')
        && !p.starts_with('-')
        && p.split('/').all(|s| !s.is_empty() && s != "." && s != "..")
        && p.bytes().all(|c| c.is_ascii_graphic());
    if !ok {
        bail!("{p:?}: bring back a path inside the checkout, e.g. target/release/app");
    }
    Ok(())
}

#[derive(Default)]
pub struct NewJob {
    /// What it is, in a few words; required (D-275).
    pub name: String,
    pub server: String,
    pub project_id: i64,
    pub actor: String,
    pub dir: String,
    pub subdir: String,
    pub command: Vec<String>,
    pub fetch: Vec<String>,
    pub gpu: bool,
    pub manifest: String,
    pub bundle: String,
    pub setup: bool,
    /// What its row in Timings is on, when the agent said (flow remote --on).
    pub on_record: Option<i64>,
    pub on_milestone: Option<i64>,
}

/// The longest command a job takes, in bytes: it's kept with the job and shown on its page.
const COMMAND_MAX: usize = 8000;

/// Checked by `flow remote` before it uploads anything, and by the server again.
pub fn check_command(command: &[String]) -> anyhow::Result<()> {
    if command.is_empty() {
        bail!("give the command to run, e.g. -- cargo build --release");
    }
    let len = command.iter().map(String::len).sum::<usize>();
    if len > COMMAND_MAX {
        bail!(
            "the command is {len} bytes long, and a job takes {COMMAND_MAX} at most: \
             put it in a script in your checkout and run that, e.g. -- sh scripts/job.sh"
        );
    }
    Ok(())
}

pub async fn create(conn: &mut Conn, j: &NewJob) -> anyhow::Result<i64> {
    check_command(&j.command)?;
    let name = j.name.trim();
    if name.is_empty() || name.chars().count() > 120 || name.contains('\n') {
        bail!("give the job a name, a few words on one line: flow remote --name \"Tests for PR #170\" -- …");
    }
    for f in &j.fetch {
        check_fetch(f)?;
    }
    let new_id = q!("INSERT INTO remote_jobs (server, project_id, actor, dir, subdir, command, fetch_paths, gpu, state, reason, created_at,
                                  manifest, bundle, setup, name, on_record, on_milestone)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'queued', 'waiting for its turn', ?9, ?10, ?11, ?12, ?13, ?14, ?15)", j.server, j.project_id, j.actor, j.dir, j.subdir, serde_json::to_string(&j.command)?, serde_json::to_string(&j.fetch)?, j.gpu, now_ms(), j.manifest, j.bundle, j.setup, name, j.on_record, j.on_milestone).insert(conn).await?;
    Ok(new_id)
}

/// Jobs that were running when AgentFlow stopped: nobody waits for their output any more, so
/// they're over.
pub async fn fail_orphans(conn: &mut Conn) -> anyhow::Result<Vec<(Job, u64)>> {
    // Those whose request on the builder is known run on: the scheduler follows them again.
    let mut keep: Vec<(Job, u64)> = Vec::new();
    for j in in_states(conn, &["running", "paused"]).await? {
        let rid: Option<i64> = q!("SELECT req_id FROM remote_jobs WHERE id = ?1", j.id).one(conn).await.ok().flatten();
        if let Some(r) = rid {
            keep.push((j, r as u64));
        }
    }
    q!(
        "UPDATE remote_jobs SET state = 'failed', reason = 'AgentFlow restarted while it ran', finished_at = ?1
         WHERE state IN ('running', 'paused') AND req_id IS NULL",
        now_ms()
    )
    .exec(conn)
    .await?;
    Ok(keep)
}

async fn in_states(conn: &mut Conn, states: &[&str]) -> anyhow::Result<Vec<Job>> {
    let mut out = Vec::new();
    for s in load_servers(conn).await? {
        out.extend(in_state(conn, &s.name, states).await?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// The scheduler

/// What decides whether a queued job may start now; None: it may.
pub fn wait_reason(server: &BuildServer, live: &ServerLive, job: &Job, running: &[Job]) -> Option<String> {
    let p = &live.probe;
    if !p.online {
        return Some(format!("{} is offline", server.name));
    }
    if live.paused {
        return Some("builds are paused".into());
    }
    let mine = running.iter().filter(|r| r.project_id == job.project_id).count() as i64;
    if mine >= server.slots.max(1) {
        return Some(if server.slots <= 1 {
            "another job of this project is running".into()
        } else {
            format!("{mine} jobs of this project are running (at most {} at once)", server.slots)
        });
    }
    if p.free_threads() < server.min_threads {
        return Some(format!("waiting for {} free threads", server.min_threads));
    }
    if p.mem_free_gb < server.min_memory_gb + server.reserve_memory_gb.min(4.0) {
        return Some(format!("waiting for {} GB of free memory", server.min_memory_gb));
    }
    if job.gpu && p.gpu_util > 30.0 {
        return Some("waiting for the GPU to be idle".into());
    }
    None
}

// ---------------------------------------------------------------------------------------------
// The registry

/// The build servers now.
pub fn servers(state: &crate::web::AppState) -> Vec<BuildServer> {
    state.remote.lock().unwrap_or_else(|e| e.into_inner()).list.clone()
}

/// Reads the list again after a change.
pub async fn reload(state: &crate::web::AppState) {
    match state.db.run(async |c| load_servers(c).await).await {
        Ok(list) => state.remote.lock().unwrap_or_else(|e| e.into_inner()).list = list,
        Err(e) => tracing::warn!("build servers: {e:#}"),
    }
}

/// Pauses or resumes builds on a builder. Kept in the database: a restart of AgentFlow (an
/// install) must not start builds on a machine the owner paused to use it themselves.
pub async fn set_paused(state: &crate::web::AppState, name: &str, paused: bool) -> anyhow::Result<()> {
    let n = name.to_owned();
    state
        .db
        .run(async move |c| {
            q!("UPDATE build_servers SET paused = ?2 WHERE name = ?1", n, paused).exec(c).await?;
            if !paused {
                // What's still frozen now waits for memory, not for the owner.
                q!(
                    "UPDATE remote_jobs SET reason = ?2 WHERE server = ?1 AND state = 'paused' AND reason = ?3",
                    n,
                    FROZEN_FOR_MEMORY,
                    FROZEN_BY_OWNER
                )
                .exec(c)
                .await?;
            }
            Ok(())
        })
        .await?;
    state.remote.lock().unwrap_or_else(|e| e.into_inner()).servers.entry(name.to_owned()).or_default().paused = paused;
    Ok(())
}

/// The builders the owner paused, into the live state (when AgentFlow starts).
pub async fn load_paused(state: &crate::web::AppState) {
    let names = state
        .db
        .run(async |c| {
            let rows = q!("SELECT name FROM build_servers WHERE paused = 1")
                .col::<String>(c)
                .await
                .map(|v| v.into_iter().map(anyhow::Ok))?;
            rows.collect::<Result<Vec<_>, _>>()
        })
        .await;
    match names {
        Ok(names) => {
            let mut live = state.remote.lock().unwrap_or_else(|e| e.into_inner());
            for n in names {
                live.servers.entry(n).or_default().paused = true;
            }
        }
        Err(e) => tracing::warn!("build servers: {e:#}"),
    }
}

/// Why a job is frozen.
const FROZEN_BY_OWNER: &str = "builds are paused";
const FROZEN_FOR_MEMORY: &str = "memory is short: you're using it";

pub async fn load_servers(conn: &mut Conn) -> anyhow::Result<Vec<BuildServer>> {
    let rows = q!("SELECT name, root, min_threads, min_memory_gb, reserve_memory_gb, keep_days, slots, description
         FROM build_servers ORDER BY created_at, name")
    .rows(conn)
    .await
    .map(|v| {
        v.into_iter().map(|r| -> anyhow::Result<_> {
            let r = &r;
            Ok(BuildServer {
                name: r.get(0)?,
                root: r.get(1)?,
                min_threads: r.get(2)?,
                min_memory_gb: r.get(3)?,
                reserve_memory_gb: r.get(4)?,
                keep_days: r.get(5)?,
                slots: r.get(6)?,
                description: r.get(7)?,
            })
        })
    })?;
    rows.collect::<Result<_, _>>()
}

/// A name, a work folder and limits AgentFlow accepts.
pub fn check_server(b: &BuildServer) -> anyhow::Result<()> {
    let simple =
        |s: &str| !s.is_empty() && s.len() <= 64 && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c));
    if !simple(&b.name) {
        bail!("the name is letters, digits, - _ . (e.g. headquarters)");
    }
    if !b.root.split('/').all(|p| simple(p) && p != "." && p != "..") {
        bail!("the work folder is a folder in its home, like agentflow");
    }
    if !(b.min_threads >= 0.0 && b.min_memory_gb >= 0.0 && b.reserve_memory_gb >= 0.0 && b.keep_days >= 1) {
        bail!("the limits can't be negative, and folders are kept at least a day");
    }
    if !(1..=8).contains(&b.slots) {
        bail!("jobs of one project at once: 1 to 8");
    }
    Ok(())
}

/// The builder whose name is this one in any case, as it's written.
pub async fn same_name(conn: &mut Conn, name: &str) -> anyhow::Result<Option<String>> {
    q!("SELECT name FROM build_servers WHERE lower(name) = lower(?1) LIMIT 1", name).opt_one(conn).await
}

/// Whether a builder has a token it can connect with.
pub async fn has_token(conn: &mut Conn, name: &str) -> anyhow::Result<bool> {
    q!("SELECT EXISTS (SELECT 1 FROM tokens WHERE kind = 'builder' AND name = ?1 AND revoked_at IS NULL)", name)
        .one(conn)
        .await
}

/// A builder that connects itself (`flow builder add`). One without a token yet (a former SSH
/// builder) is taken over: its projects and job history stay.
pub async fn add_daemon(conn: &mut Conn, b: &BuildServer) -> anyhow::Result<()> {
    check_server(b)?;
    let n = q!("INSERT INTO build_servers (name, ssh, key_file, root, min_threads, min_memory_gb, reserve_memory_gb, keep_days, created_at, kind)
         VALUES (?1, '', '', ?2, ?3, ?4, ?5, ?6, ?7, 'daemon') ON CONFLICT DO NOTHING", b.name, b.root, b.min_threads, b.min_memory_gb, b.reserve_memory_gb, b.keep_days, now_ms()).exec(conn).await?;
    if n == 0 && has_token(conn, &b.name).await? {
        bail!("a builder called {} exists already; flow builder edit or remove it", b.name);
    }
    Ok(())
}

pub async fn set_limits(conn: &mut Conn, name: &str, b: &BuildServer) -> anyhow::Result<()> {
    check_server(b)?;
    q!("UPDATE build_servers SET min_threads = ?2, min_memory_gb = ?3, reserve_memory_gb = ?4, keep_days = ?5, slots = ?6 WHERE name = ?1", name, b.min_threads, b.min_memory_gb, b.reserve_memory_gb, b.keep_days, b.slots).exec(conn).await?;
    Ok(())
}

/// What a builder is for, in the owner's words: its agents read it to choose (D-327).
pub async fn set_description(conn: &mut Conn, name: &str, description: &str) -> anyhow::Result<()> {
    let description = description.trim();
    if description.chars().count() > 300 {
        bail!("say what {name} is for in 300 characters at most");
    }
    if q!("UPDATE build_servers SET description = ?2 WHERE name = ?1", name, description).exec(conn).await? == 0 {
        bail!("no builder called {name}");
    }
    Ok(())
}

/// Keeps a builder's system as its probe last said, so agents see it before the next probe.
pub async fn remember_os(conn: &mut Conn, name: &str, os: &str) -> anyhow::Result<()> {
    q!("UPDATE build_servers SET os = ?2 WHERE name = ?1 AND os != ?2", name, os).exec(conn).await?;
    Ok(())
}

/// Removes a server; refused while jobs wait or run on it. Projects lose it from their builders.
pub async fn remove_server(conn: &mut Conn, name: &str) -> anyhow::Result<()> {
    let busy: i64 =
        q!("SELECT count(*) FROM remote_jobs WHERE server = ?1 AND state IN ('queued', 'running', 'paused')", name)
            .one(conn)
            .await?;
    if busy > 0 {
        bail!("{name} has jobs waiting or running; cancel them first");
    }
    q!("DELETE FROM project_builders WHERE server = ?1", name).exec(conn).await?;
    q!("DELETE FROM build_servers WHERE name = ?1", name).exec(conn).await?;
    // A builder that connected itself loses its token with it.
    q!("UPDATE tokens SET revoked_at = ?2 WHERE kind = 'builder' AND name = ?1 AND revoked_at IS NULL", name, now_ms())
        .exec(conn)
        .await?;
    Ok(())
}

/// Renames a builder: its projects, its job history and its token (a builder connects by name)
/// move with it.
pub async fn rename_server(conn: &mut Conn, old: &str, new: &str) -> anyhow::Result<()> {
    let probe = BuildServer { name: new.to_owned(), ..Default::default() };
    check_server(&probe)?;
    let mut tx = crate::sql::tx(conn).await?;
    // A job in flight is tied to the builder's name: rename once it's idle.
    let busy: i64 =
        q!("SELECT count(*) FROM remote_jobs WHERE server = ?1 AND state IN ('queued', 'running', 'paused')", old)
            .one(&mut tx)
            .await?;
    if busy > 0 {
        bail!("{old} has jobs waiting or running; rename it when they're done");
    }
    let taken: bool = q!("SELECT EXISTS (SELECT 1 FROM build_servers WHERE name = ?1)", new).one(&mut tx).await?;
    if taken {
        bail!("there's a builder called {new} already");
    }
    if q!("UPDATE build_servers SET name = ?2 WHERE name = ?1", old, new).exec(&mut tx).await? == 0 {
        bail!("no builder called {old}");
    }
    q!("UPDATE project_builders SET server = ?2 WHERE server = ?1", old, new).exec(&mut tx).await?;
    q!("UPDATE remote_jobs SET server = ?2 WHERE server = ?1", old, new).exec(&mut tx).await?;
    q!("UPDATE tokens SET name = ?2 WHERE kind = 'builder' AND name = ?1", old, new).exec(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

/// A builder a project's agent may use (D-327), as its Settings and its agent see it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectBuilder {
    pub name: String,
    /// Where a job without `--server` goes.
    pub default: bool,
    /// What it's for, in the owner's words ("" if not said).
    pub description: String,
    /// Its system as it last said: "Linux", "macOS", or "" before it ever answered.
    pub os: String,
}

/// A system as people call it, from `uname -s`.
pub fn os_label(uname: &str) -> String {
    match uname {
        "Darwin" => "macOS".into(),
        o => o.to_owned(),
    }
}

/// The builders a project's agent may use, its default first, then by name. A project whose
/// default was removed still has one: the first by name.
pub async fn project_builders(conn: &mut Conn, project_id: i64) -> anyhow::Result<Vec<ProjectBuilder>> {
    let rows = q!(
        "SELECT p.server, p.is_default, COALESCE(b.description, ''), COALESCE(b.os, '')
         FROM project_builders p LEFT JOIN build_servers b ON b.name = p.server
         WHERE p.project_id = ?1 ORDER BY p.is_default DESC, p.server",
        project_id
    )
    .rows(conn)
    .await?;
    let mut list = rows
        .iter()
        .map(|r| -> anyhow::Result<_> {
            Ok(ProjectBuilder {
                name: r.get(0)?,
                default: r.get::<i64>(1)? != 0,
                description: r.get(2)?,
                os: os_label(&r.get::<String>(3)?),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    if let Some(first) = list.first_mut() {
        first.default = true;
    }
    Ok(list)
}

/// Where a project's job without `--server` goes, if it has any builder.
pub async fn project_server(conn: &mut Conn, project_id: i64) -> anyhow::Result<Option<String>> {
    Ok(project_builders(conn, project_id).await?.into_iter().next().map(|b| b.name))
}

/// Where a project's agent builds, for `hello` (the owner, 2026-11-17: agents kept building
/// locally while a builder was online): the builders it may use, each with its system, whether
/// it's online and what it's for (D-327), and which one a job goes to by default.
pub async fn build_hint(conn: &mut Conn, project_id: i64) -> anyhow::Result<serde_json::Value> {
    let hub = crate::builders::hub();
    let list = project_builders(conn, project_id).await?;
    let Some(first) = list.first() else {
        return Ok(serde_json::json!({
            "server": null,
            "builders": [],
            "how": "No build server is assigned to this project (the owner checks them in its Settings): build here.",
        }));
    };
    let builders: Vec<serde_json::Value> = list
        .iter()
        .map(|b| {
            serde_json::json!({"name": b.name, "default": b.default, "online": hub.is_online(&b.name), "os": b.os, "for": b.description})
        })
        .collect();
    let line = |b: &ProjectBuilder| {
        let mut facts = Vec::new();
        if b.default {
            facts.push("default".to_owned());
        }
        if !b.os.is_empty() {
            facts.push(b.os.clone());
        }
        facts.push(if hub.is_online(&b.name) { "online" } else { "offline" }.to_owned());
        let what = if b.description.is_empty() { String::new() } else { format!(": {}", b.description) };
        format!("{} ({}){what}", b.name, facts.join(", "))
    };
    let mut how = format!(
        "Heavy builds and tests go to your build servers, the only ones you may use: {}. flow remote --name \"Release build\" [--fetch target/release/app] -- cargo build --release runs on {}",
        list.iter().map(line).collect::<Vec<_>>().join(" · "),
        first.name
    );
    if list.len() > 1 {
        how.push_str(&format!("; --server {} picks another", list[1].name));
    }
    how.push_str(". If it's offline, flow remote exits 75: build here. Programs that must run on this machine (a different glibc) are built here.");
    Ok(serde_json::json!({
        "server": first.name,
        "online": hub.is_online(&first.name),
        "builders": builders,
        "how": how,
    }))
}

/// Sets the builders a project's agent may use, and its default (the first if `default` isn't one
/// of them). An empty list: it builds where its agent is.
pub async fn set_project_builders(
    conn: &mut Conn,
    project_id: i64,
    servers: &[String],
    default: &str,
) -> anyhow::Result<()> {
    for s in servers {
        let known: bool = q!("SELECT EXISTS (SELECT 1 FROM build_servers WHERE name = ?1)", s).one(conn).await?;
        if !known {
            bail!("there's no build server called {s}");
        }
    }
    let default =
        if servers.iter().any(|s| s == default) { default } else { servers.first().map_or("", |s| s.as_str()) };
    q!("DELETE FROM project_builders WHERE project_id = ?1", project_id).exec(conn).await?;
    let mut seen = std::collections::HashSet::new();
    for s in servers.iter().filter(|s| seen.insert(s.as_str())) {
        q!(
            "INSERT INTO project_builders (project_id, server, is_default) VALUES (?1, ?2, ?3)",
            project_id,
            s,
            i64::from(s == default)
        )
        .exec(conn)
        .await?;
    }
    Ok(())
}

/// The work folder of a project there, relative to its home.
fn work_dir(server: &BuildServer, slug: &str, slot: i64) -> String {
    let root = server.root.trim_end_matches('/');
    // The first slot keeps the folder jobs always had.
    if slot <= 0 { format!("{root}/{slug}") } else { format!("{root}/{slug}.{slot}") }
}

/// A project's git objects on a builder, shared by its slots: a new slot needs no history of its
/// own, and a bundle's base is always there.
fn shared_git(server: &BuildServer, slug: &str) -> String {
    format!("{}/.git-{slug}", server.root.trim_end_matches('/'))
}

/// The first slot that no running job of the project holds.
fn free_slot(running: &[Job], job: &Job, slots: i64) -> i64 {
    (0..slots.max(1)).find(|s| !running.iter().any(|r| r.project_id == job.project_id && r.slot == *s)).unwrap_or(0)
}

/// Runs the scheduler: probes the servers, starts what fits, pauses and resumes for memory.
///
/// Its start-up runs under the supervisor too, so the loop is listed from the first moment and a
/// panic there shows and is started over, like one in a round. Before, it ran in a task of its
/// own ahead of the supervisor: a panic there ended it with no "build scheduler" in
/// `/api/status` at all.
pub fn spawn(state: crate::web::AppState) {
    let every = Duration::from_secs(3);
    // Jobs that ran on while AgentFlow restarted are followed again once, not after every panic:
    // a second follower would take the first one's lines.
    let adopted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    crate::background::supervise(state, "build scheduler", Some(every), move |state, beat| {
        let adopted = adopted.clone();
        async move {
            if !adopted.swap(true, std::sync::atomic::Ordering::SeqCst) {
                follow_kept_jobs(&state).await;
            }
            // Read from the database: fine to do again after a panic.
            reload(&state).await;
            load_paused(&state).await;
            let mut last_probe: HashMap<String, i64> = HashMap::new();
            let mut last_cleanup = 0;
            loop {
                tokio::time::sleep(every).await;
                for server in servers(&state) {
                    if let Err(e) = round(&state, &server, &mut last_probe).await {
                        tracing::warn!("build server {}: {e:#}", server.name);
                    }
                }
                if now_ms() - last_cleanup > 24 * 3600 * 1000 {
                    last_cleanup = now_ms();
                    for server in servers(&state).into_iter().filter(|s| crate::builders::hub().is_online(&s.name)) {
                        let st = state.clone();
                        tokio::spawn(async move {
                            if let Err(e) = cleanup(&st, &server).await {
                                tracing::warn!("build server {} cleanup: {e:#}", server.name);
                            }
                        });
                    }
                }
                beat.round();
            }
        }
    });
}

/// At the start: jobs nobody can follow any more fail, and those that ran on while AgentFlow
/// restarted are followed again.
async fn follow_kept_jobs(state: &crate::web::AppState) {
    match state.db.run(async |c| fail_orphans(c).await).await {
        Ok(keep) => {
            let servers = state.db.run(async |c| load_servers(c).await).await.unwrap_or_default();
            for (job, rid) in keep {
                if let Some(server) = servers.iter().find(|s| s.name == job.server).cloned() {
                    tracing::info!("following job #{} on {} again after the restart", job.id, server.name);
                    // Adopted before anything else waits: what the builder sends for a request
                    // nobody waits for is dropped, the job's end included.
                    let events = crate::builders::hub().adopt(&server.name, rid);
                    tokio::spawn(resume_job(state.clone(), server, job, rid, events));
                }
            }
        }
        Err(e) => tracing::warn!("build servers: {e:#}"),
    }
}

async fn round(
    state: &crate::web::AppState,
    server: &BuildServer,
    last_probe: &mut HashMap<String, i64>,
) -> anyhow::Result<()> {
    let name = server.name.clone();
    let mut active = state.db.run(async move |c| in_state(c, &name, &["queued", "running", "paused"]).await).await?;
    let now = now_ms();
    let gone = {
        let ids: Vec<i64> = active.iter().map(|j| j.id).collect();
        let mut live = state.remote.lock().unwrap_or_else(|e| e.into_inner());
        orphans(&mut live.followed, &ids, now)
    };
    for id in &gone {
        tracing::info!("job #{id}: nobody follows it any more, cancelling it");
        if let Err(e) = cancel(state, *id, "AgentFlow: its flow remote stopped following it 10 min ago").await {
            tracing::warn!("job #{id}: couldn't cancel it: {e:#}");
        }
    }
    active.retain(|j| !gone.contains(&j.id));
    let name = server.name.clone();
    let stopping = state.db.run(async move |c| to_stop(c, &name).await).await?;
    let watched = now - state.remote.lock().unwrap_or_else(|e| e.into_inner()).watched_at < 60_000;
    // Every 5 seconds while jobs wait or run, one is still to be stopped there or someone looks;
    // once a minute otherwise.
    let every = if !active.is_empty() || !stopping.is_empty() || watched { 5_000 } else { 60_000 };
    if now - last_probe.get(&server.name).copied().unwrap_or(0) < every {
        return Ok(());
    }
    last_probe.insert(server.name.clone(), now);
    let data_dir = state.config.data_dir();
    let probe = run_script(&data_dir, server, PROBE, Duration::from_secs(15)).await;
    let mut new_os = None;
    let had_prev = {
        let mut live = state.remote.lock().unwrap_or_else(|e| e.into_inner());
        let s = live.servers.entry(server.name.clone()).or_default();
        let had_prev = s.counters.is_some();
        match &probe {
            Ok(text) => {
                if !s.probe.online {
                    tracing::info!("build server {} is online", server.name);
                }
                let (p, c) = parse_probe(text, s.counters, now_ms());
                if !p.os.is_empty() && p.os != s.probe.os {
                    new_os = Some(p.os.clone());
                }
                s.probe = p;
                s.counters = Some(c);
            }
            Err(e) => {
                // Said once when it goes offline, not every minute while it stays off.
                if s.probe.online || s.probe.at == 0 {
                    tracing::info!("build server {} is offline: {e:#}", server.name);
                }
                s.probe = Probe { at: now_ms(), online: false, error: format!("{e:#}"), ..s.probe.clone() };
                s.counters = None;
            }
        }
        had_prev
    };
    if let Some(os) = new_os {
        let name = server.name.clone();
        if let Err(e) = state.db.run(async move |c| remember_os(c, &name, &os).await).await {
            tracing::warn!("build server {}: couldn't keep its system: {e:#}", server.name);
        }
    }
    // The folders' sizes, every 10 minutes while it's online.
    let measure = probe.is_ok() && {
        let mut live = state.remote.lock().unwrap_or_else(|e| e.into_inner());
        let s = live.servers.entry(server.name.clone()).or_default();
        let due = now - s.sizes_at > 600_000;
        if due {
            s.sizes_at = now;
        }
        due
    };
    if measure {
        let (st, srv) = (state.clone(), server.clone());
        tokio::spawn(async move {
            if let Ok(sizes) = sizes(&st.config.data_dir(), &srv).await {
                st.remote
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .servers
                    .entry(srv.name.clone())
                    .or_default()
                    .sizes = sizes;
            }
        });
    }
    // It answers: stop what was cancelled or given up on while it couldn't be reached.
    if probe.is_ok() {
        for id in stopping {
            if try_stop(state, server, id).await {
                tracing::info!("job #{id}: stopped on {} now that it's back", server.name);
            }
        }
    }
    // The first probe can't know CPU use yet; decide on the next one.
    if probe.is_err() || active.is_empty() || !had_prev {
        return Ok(());
    }
    let (live_probe, paused) = {
        let live = state.remote.lock().unwrap_or_else(|e| e.into_inner());
        let s = &live.servers[&server.name];
        (s.probe.clone(), s.paused)
    };
    let running: Vec<Job> = active.iter().filter(|j| j.state == "running").cloned().collect();
    let frozen: Vec<Job> = active.iter().filter(|j| j.state == "paused").cloned().collect();
    // Memory short: freeze the newest running job. Room again (and not paused): thaw the oldest.
    if !running.is_empty() && (paused || live_probe.mem_free_gb < server.reserve_memory_gb) {
        let victims: Vec<&Job> = if paused { running.iter().collect() } else { running.iter().rev().take(1).collect() };
        for j in victims {
            let why = if paused { FROZEN_BY_OWNER } else { FROZEN_FOR_MEMORY };
            if freeze(&data_dir, server, j.id, true, live_probe.system()).await.is_ok() {
                let id = j.id;
                state.db.run(async move |c| move_state(c, id, "running", "paused", why).await).await?;
            }
        }
        return Ok(());
    }
    if let Some(j) = frozen.first()
        && !paused
        && live_probe.mem_free_gb > server.reserve_memory_gb + server.min_memory_gb / 2.0
    {
        if freeze(&data_dir, server, j.id, false, live_probe.system()).await.is_ok() {
            let id = j.id;
            state.db.run(async move |c| move_state(c, id, "paused", "running", "").await).await?;
        }
        return Ok(());
    }
    // One start per round, so the next probe sees what it takes. Jobs that are over here but not
    // yet on the builder count too: their work folder is still in use there.
    let mut busy: Vec<Job> = active.iter().filter(|j| j.state != "queued").cloned().collect();
    let alive: Vec<i64> = state.remote.lock().unwrap_or_else(|e| e.into_inner()).running.keys().copied().collect();
    let name = server.name.clone();
    busy.extend(state.db.run(async move |c| held(c, &name, &alive).await).await?);
    let live_guard = ServerLive { probe: live_probe.clone(), paused, ..Default::default() };
    for job in active.iter().filter(|j| j.state == "queued") {
        match wait_reason(server, &live_guard, job, &busy) {
            Some(reason) => {
                if reason != job.reason {
                    let id = job.id;
                    state.db.run(async move |c| move_state(c, id, "queued", "queued", &reason).await).await?;
                }
            }
            None => {
                let threads = live_probe.free_threads().floor().max(2.0) as i64;
                let id = job.id;
                let slot = free_slot(&busy, job, server.slots);
                // Only a job that still waits: one cancelled while the builder was asked stays so.
                let started = state
                    .db
                    .run(async move |c| {
                        q!("UPDATE remote_jobs SET state = 'running', reason = 'copying the changes', started_at = ?2, threads = ?3, slot = ?4
                             WHERE id = ?1 AND state = 'queued'", id, now_ms(), threads, slot).exec(c).await
                    })
                    .await?;
                if started == 0 {
                    continue;
                }
                let mut job = job.clone();
                job.slot = slot;
                let (st, srv, probe) = (state.clone(), server.clone(), live_probe.clone());
                tokio::spawn(async move { run_job(st, srv, job, threads, probe).await });
                return Ok(());
            }
        }
    }
    Ok(())
}

async fn freeze(data_dir: &Path, server: &BuildServer, id: i64, on: bool, os: Os) -> anyhow::Result<()> {
    run_script(data_dir, server, &freeze_script(id, on, os), Duration::from_secs(20)).await?;
    Ok(())
}

/// What pauses (`on`) or resumes a job on its builder.
fn freeze_script(id: i64, on: bool, os: Os) -> String {
    match os {
        Os::Mac => {
            let sig = if on { "STOP" } else { "CONT" };
            format!("{MAC_JOBS}\ng=$(cat \"$P/af-job-{id}.pid\") && kill -s {sig} -- \"-$g\"\n")
        }
        Os::Windows => format!("\"$AGENTFLOW_BUILDER\" job {} {id}\n", if on { "pause" } else { "resume" }),
        Os::Linux => format!("systemctl --user {} af-job-{id}.service\n", if on { "freeze" } else { "thaw" }),
    }
}

/// A builder's system, as its last probe said (Linux until it has).
fn os_of(state: &crate::web::AppState, server: &BuildServer) -> Os {
    let live = state.remote.lock().unwrap_or_else(|e| e.into_inner());
    live.servers.get(&server.name).map_or(Os::Linux, |s| s.probe.system())
}

/// Stops a job's unit on its builder. True once it's known not to run there; until then the job
/// stays marked (`stop_pending`), keeps its slot, and the scheduler tries again when the builder
/// answers.
async fn try_stop(state: &crate::web::AppState, server: &BuildServer, id: i64) -> bool {
    let script = stop_script(id, os_of(state, server));
    if run_script(&state.config.data_dir(), server, &script, Duration::from_secs(30)).await.is_err() {
        return false;
    }
    let _ = state.db.run(async move |c| set_stop_pending(c, id, false).await).await;
    true
}

/// What stops a job on its builder, and succeeds once it doesn't run there. On a Mac: its process
/// group, gently first (TERM, then KILL after 10 seconds); no pid file means it has ended.
fn stop_script(id: i64, os: Os) -> String {
    if os == Os::Windows {
        format!("\"$AGENTFLOW_BUILDER\" job stop {id}\n")
    } else if os == Os::Mac {
        format!(
            r#"{MAC_JOBS}
f="$P/af-job-{id}.pid"
[ -f "$f" ] || exit 0
g=$(cat "$f")
case "$g" in ''|*[!0-9]*) exit 1 ;; esac
kill -s CONT -- "-$g" 2>/dev/null
kill -s TERM -- "-$g" 2>/dev/null
i=0
while kill -s 0 -- "-$g" 2>/dev/null && [ $i -lt 10 ]; do sleep 1; i=$((i + 1)); done
kill -s KILL -- "-$g" 2>/dev/null && sleep 1
! kill -s 0 -- "-$g" 2>/dev/null && rm -f "$f"
"#
        )
    } else {
        let unit = format!("af-job-{id}.service");
        format!(
            "systemctl --user thaw {unit} 2>/dev/null
systemctl --user stop {unit} 2>/dev/null
! systemctl --user is-active --quiet {unit}
"
        )
    }
}

/// Stops a job: the unit there, and the stream of its output.
pub async fn cancel(state: &crate::web::AppState, id: i64, by: &str) -> anyhow::Result<()> {
    let why = format!("cancelled by {by}");
    // What it was and that it's over, in one step: the scheduler may be starting it right now. A
    // job that had started may run on its builder until `try_stop` says otherwise.
    let was = state
        .db
        .run(async move |c| {
            let job = get(c, id).await?.context("no such job")?;
            if job.is_finished() {
                return Ok(None);
            }
            q!("UPDATE remote_jobs SET state = 'cancelled', reason = ?2, finished_at = ?3, stop_pending = ?4 WHERE id = ?1", id, why, now_ms(), job.state != "queued").exec(c).await?;
            Ok(Some(job))
        })
        .await?;
    let Some(job) = was else { return Ok(()) };
    if job.state != "queued" {
        let server = servers(state).into_iter().find(|s| s.name == job.server).context("unknown server")?;
        try_stop(state, &server, id).await;
        // Its task ends the stream (or, while it copies, never starts the command).
        let tx = state.remote.lock().unwrap_or_else(|e| e.into_inner()).running.get_mut(&id).and_then(Option::take);
        if let Some(tx) = tx {
            let _ = tx.send(());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Running one job

/// Where a job's output is kept.
pub fn log_path(data_dir: &Path, id: i64) -> PathBuf {
    data_dir.join("remote").join("jobs").join(format!("{id}.log"))
}

/// A line's severity in the Log: compiler errors and warnings stand out.
pub fn line_severity(line: &str) -> &'static str {
    let l = line.trim_start();
    if l.starts_with("error")
        || l.starts_with("FAILED")
        || l.contains("panicked at")
        || l.starts_with("test result: FAILED")
    {
        "error"
    } else if l.starts_with("warning") {
        "warn"
    } else {
        "info"
    }
}

/// The most of a job's output kept, in bytes: a job that prints without end (`yes`) mustn't fill
/// the disk production shares. Past it only errors and AgentFlow's own notes are kept, up to
/// OUTPUT_TAIL more, so the end still says how it went.
pub const MAX_OUTPUT: u64 = 32 << 20;
const OUTPUT_TAIL: u64 = 1 << 20;
/// The longest line kept whole (a failed `assert_eq!` on a large value prints one line of
/// hundreds of KB); longer ones are cut.
pub const MAX_LINE: usize = 64 * 1024;
/// A job's output is kept this long after it ended (the daily cleanup, `remove_old_output`).
pub const OUTPUT_KEPT_DAYS: i64 = 30;

/// A job's output: its file, the one copy (`flow remote` and the job's page read it), the counts
/// in its row, and the lines worth seeing in its Log entry. Before, each line was a Log entry of
/// its own too, kept for good (T-180).
struct Out {
    file: tokio::fs::File,
    /// Bytes in the file (MAX_OUTPUT).
    bytes: u64,
    /// The file has reached MAX_OUTPUT and said so.
    cut: bool,
    lines: i64,
    warnings: i64,
    errors: i64,
    /// `lines` when the row last had it.
    flushed: i64,
    /// The lines worth seeing in the Log's entry, numbered: the first few, warnings and errors, the
    /// last few.
    highlights: Vec<(i64, String)>,
    first: Vec<(i64, String)>,
    last: std::collections::VecDeque<(i64, String)>,
    /// Inside a private key a job is printing: how many more lines are dropped unless its END
    /// line comes first (0: not in one).
    key_lines: u32,
}

/// The most lines of a private key that are dropped after its BEGIN line when no END line comes
/// (an RSA key of 8192 bits has about 100).
const KEY_LINES: u32 = 200;

impl Out {
    /// Output going on into `file`, which holds `bytes` and `lines` already.
    fn new(file: tokio::fs::File, bytes: u64, lines: i64) -> Self {
        Out {
            file,
            bytes,
            cut: bytes >= MAX_OUTPUT,
            lines,
            warnings: 0,
            errors: 0,
            flushed: lines,
            highlights: Vec::new(),
            first: Vec::new(),
            last: Default::default(),
            key_lines: 0,
        }
    }

    async fn line(&mut self, text: &str) {
        // A private key comes line by line, and only its first line says what it is: the lines up
        // to its END go with it (the first one is kept as "[redacted private key]").
        if self.key_lines > 0 {
            let ends = text.find("-----END ").is_some_and(|i| text[i..].contains("KEY-----"));
            self.key_lines = if ends { 0 } else { self.key_lines - 1 };
            return;
        }
        if let Some(i) = text.find("-----BEGIN ")
            && text[i..].contains("PRIVATE KEY-----")
            && !text[i..].contains("-----END ")
        {
            self.key_lines = KEY_LINES;
        }
        // Secrets never reach the file, the agent's terminal, the job's page or the Log (05-9).
        let text = keepable(text);
        let text = text.as_str();
        let sev = line_severity(text);
        self.lines += 1;
        match sev {
            "error" => self.errors += 1,
            "warn" => self.warnings += 1,
            _ => {}
        }
        let size = text.len() as u64 + 1;
        // (Once it's cut, a short line that would still fit isn't kept below the note that says so.)
        let keep = if !self.cut && self.bytes + size <= MAX_OUTPUT {
            true
        } else {
            if !self.cut {
                self.cut = true;
                self.write(&note(&format!(
                    "the output passed {} MB: from here on only errors and AgentFlow's notes are kept",
                    MAX_OUTPUT >> 20
                )))
                .await;
            }
            (sev == "error" || text.starts_with("· ")) && self.bytes + size <= MAX_OUTPUT + OUTPUT_TAIL
        };
        if keep {
            self.write(text).await;
        }
        let n = self.lines;
        if sev != "info" && self.highlights.len() < 40 {
            self.highlights.push((n, text.to_owned()));
        }
        if self.first.len() < 3 {
            self.first.push((n, text.to_owned()));
        }
        self.last.push_back((n, text.to_owned()));
        if self.last.len() > 4 {
            self.last.pop_front();
        }
    }

    async fn write(&mut self, text: &str) {
        if self.file.write_all(format!("{text}\n").as_bytes()).await.is_ok() {
            self.bytes += text.len() as u64 + 1;
        }
    }
}

/// A line as it's kept: secrets redacted, and cut at MAX_LINE (on a character's edge), so no line
/// is longer than a read of the output (02-2). Redacted before the cut, so a token the cut would
/// split goes whole; the margin bounds the work on a line of megabytes.
fn keepable(text: &str) -> String {
    let edge = |s: &str, max: usize| (0..=max.min(s.len())).rev().find(|i| s.is_char_boundary(*i)).unwrap_or(0);
    let head = &text[..edge(text, MAX_LINE + 256)];
    let redacted = crate::activity::redact(head);
    if head.len() == text.len() && redacted.len() <= MAX_LINE {
        return redacted;
    }
    format!("{} … (line cut: {} KB)", &redacted[..edge(&redacted, MAX_LINE)], text.len() >> 10)
}

/// A note of AgentFlow's own in the job's output (dimmed on the page): "· synced …".
fn note(text: &str) -> String {
    format!("· {} {text}", crate::util::fmt_utc(now_ms()).get(11..19).unwrap_or(""))
}

/// The job's counts into its row, for its page and `flow remote` (each second while it runs).
async fn flush(state: &crate::web::AppState, job: &Job, out: &mut Out) {
    if out.lines == out.flushed {
        return;
    }
    out.flushed = out.lines;
    let counts = (out.lines, out.warnings, out.errors, job.id);
    let r = state
        .db
        .run(async move |c| {
            q!(
                "UPDATE remote_jobs SET output_lines = ?1, warnings = ?2, errors = ?3 WHERE id = ?4",
                counts.0,
                counts.1,
                counts.2,
                counts.3
            )
            .exec(c)
            .await?;
            Ok(())
        })
        .await;
    if let Err(e) = r {
        tracing::warn!("job {} output: {e:#}", job.id);
    }
}

/// What `sync` did.
#[derive(Default)]
struct Synced {
    sha: String,
    changed: usize,
    sent: i64,
    /// Git settings a job had left in the work folder, which the builder took out.
    cleaned: Vec<String>,
    /// How many source files an earlier job had changed or deleted there, which the builder put
    /// back, and the first few of them.
    put_back: usize,
    put_back_named: Vec<String>,
}

async fn run_job(state: crate::web::AppState, server: BuildServer, job: Job, threads: i64, probe: Probe) {
    // Known as alive, and stoppable, from here on: while its files are copied too.
    let (tx, stop) = tokio::sync::oneshot::channel();
    state.remote.lock().unwrap_or_else(|e| e.into_inner()).running.insert(job.id, Some(tx));
    let id = job.id;
    run_started(state.clone(), server, job, threads, probe, stop).await;
    state.remote.lock().unwrap_or_else(|e| e.into_inner()).running.remove(&id);
}

/// What a builder says before a job starts (`guard_script`): whether the job's unit can be kept
/// from the builder's token.
#[derive(Debug, PartialEq, Eq)]
enum Guard {
    /// A unit started the way the job's will be can't read it.
    Hidden,
    /// It can, and why: the job runs as before and says so.
    Open(String),
    /// A systemd drop-in (its path) applies to the job's unit or to the check's: it can take the
    /// hiding off again, so the job isn't started.
    DropIn(String),
}

impl Guard {
    fn from_answer(text: &str) -> Option<Self> {
        let line = text.trim();
        match line.split_once(' ') {
            Some(("dropin", path)) => Some(Guard::DropIn(path.to_owned())),
            Some(("open", why)) => Some(Guard::Open(why.to_owned())),
            None if line == "hidden" => Some(Guard::Hidden),
            _ => None,
        }
    }
}

/// What hides the builder's token from a unit: the token and its folder, the user's service
/// manager, which would start a unit that sees everything, and the folders its units' drop-ins are
/// read from, so a job can't leave one for the next (a job can still move `~/.config` itself
/// aside: `guard_script` looks before every job).
const HIDE: &str = r#"C="$HOME/.config/agentflow"
T=${AGENTFLOW_BUILDER_TOKEN_FILE:-$C/builder.token}
R=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
set -- -p InaccessiblePaths=-"$C" -p InaccessiblePaths=-"$T" -p InaccessiblePaths=-"$R/systemd" -p InaccessiblePaths=-"$R/bus" \
  -p InaccessiblePaths=-"$HOME/.config/systemd" -p InaccessiblePaths=-"$HOME/.local/share/systemd"
"#;

/// On a Mac, where a running job's process group is kept (`$P/af-job-<id>.pid`): the job's own
/// shell writes it (the builder starts every script as a group's leader) and removes it at the end.
/// The group is signalled as `kill -s SIG -- -PGID`, the one form both bash (a Mac's sh) and dash
/// read: dash takes `kill -0 -- -PGID` for a bad number.
const MAC_JOBS: &str = r#"P="$HOME/.local/state/agentflow-builder/jobs""#;

/// On a Mac, the sandbox profile (`S`, for `sandbox-exec`) that hides the builder's token from a
/// job, as `HIDE` does with a unit's namespace on Linux: the token and its folder can't be read or
/// written; the job pid files can't be written (a job could point its stop at something else);
/// nor can `~/Library/LaunchAgents`, where a job could leave an agent that runs outside the
/// sandbox at the next login, and `launchctl` doesn't start. What it doesn't fence: launchd itself
/// (a program of the job's own talking to it); the token is safer on Linux.
///
/// The sandbox matches real paths (a home under /var is under /private/var), so the profile's are
/// resolved first; a token whose folder can't be resolved is left as it is, and the check finds it
/// isn't hidden.
const HIDE_MAC: &str = r#"H=$(cd "$HOME" && pwd -P)
C="$H/.config/agentflow"
T=${AGENTFLOW_BUILDER_TOKEN_FILE:-$C/builder.token}
D=$(cd "$(dirname "$T")" 2>/dev/null && pwd -P) && T="$D/$(basename "$T")"
P="$H/.local/state/agentflow-builder/jobs"
S="(version 1)(allow default)(deny file-read* file-write* (subpath \"$C\") (literal \"$T\"))(deny file-write* (subpath \"$P\") (subpath \"$H/Library/LaunchAgents\"))(deny process-exec (literal \"/bin/launchctl\"))"
"#;

/// The check before a job (T-168): one line, for `Guard::from_answer`.
/// - Jobs run as the builder's own user and write to its home, so an earlier job can have left a
///   drop-in that changes the next job's unit (an empty `InaccessiblePaths=` shows it the token
///   again). One that applies to the job's unit or the check's (`af-job-<id>-check`: the same
///   prefixes) refuses the job.
/// - An older builder program doesn't say where its token is: when it isn't in the usual place,
///   nothing would be hidden and the check would pass all the same.
/// - Hiding takes a mount namespace, which a user's units get only where unprivileged user
///   namespaces are allowed: a first unit finds out, by trying to read the token.
/// - On Windows nothing hides it yet: the job runs as the builder's account, which can read it.
fn guard_script(id: i64, os: Os) -> String {
    if os == Os::Windows {
        return "echo \"open a job runs as the builder's own account on Windows\"\n".into();
    }
    if os == Os::Mac {
        // No drop-ins on a Mac; a path the profile can't quote leaves the token open.
        return format!(
            r#"{HIDE_MAC}case "$C$T" in *'"'*|*\\*) echo "open its token's path has a quote or a backslash, which the sandbox profile can't take"; exit 0 ;; esac
if [ ! -f "$T" ]; then
  echo "open this builder doesn't say where its token is; update agentflow-builder there"
elif /usr/bin/sandbox-exec -p "$S" /bin/sh -c '! cat "$1" 2>/dev/null | grep -q .' sh "$T" 2>/dev/null; then
  echo hidden
else
  echo "open sandbox-exec can't hide it on this Mac"
fi
"#
        );
    }
    format!(
        r#"{HIDE}for d in "$HOME/.config/systemd" "$HOME/.local/share/systemd" "$R/systemd"; do
  for f in "$d"/user*/service.d/*.conf "$d"/user*/af-.service.d/*.conf "$d"/user*/af-job-*.service.d/*.conf; do
    if [ -e "$f" ] || [ -L "$f" ]; then echo "dropin $f"; exit 0; fi
  done
done
if [ ! -f "$T" ]; then
  echo "open this builder doesn't say where its token is; update agentflow-builder there"
elif systemd-run --user --quiet --wait --collect --unit=af-job-{id}-check "$@" -- sh -c '! cat "$1" 2>/dev/null | grep -q .' sh "$T" 2>/dev/null; then
  echo hidden
else
  echo "open hiding it needs unprivileged user namespaces"
fi
"#
    )
}

/// Where a job's own sccache server listens on a Mac and on Windows (Linux has a socket, see
/// `job_script`): below the ports systems hand out by themselves.
fn sccache_port(id: i64) -> i64 {
    20_000 + id.rem_euclid(10_000)
}

/// The script a builder runs for a job: the command in a unit of its own, at low priority, with a
/// memory limit that leaves the owner room.
///
/// The unit doesn't see the builder's token (T-168): jobs run as the builder's own user, and with
/// the token any of them could act as the builder towards AgentFlow, from anywhere, for good. So
/// it is hidden from the unit (`HIDE`), where `guard_script` found that this works (`hide`);
/// systemd then gives the unit a user namespace too, which also keeps it out of the builder's
/// memory. Where it can't be done the job runs as before, and the job and the owner are told.
///
/// sccache's server does the compiling, and the first compile starts it, inside its job's unit. So
/// each job has a server of its own: one that jobs share ends with the job that started it, in the
/// middle of the others' compiles, and its memory limit and pauses are that job's (Imaginarium,
/// 2026-12-28). It listens on a socket in a folder that systemd removes with the unit; the cache
/// is shared. It has no idle timeout: sccache's counts from the last request, so a server quits
/// in the middle of a compile of more than ten minutes, or of a job that was paused.
///
/// The script itself runs outside that unit, so it takes none of its programs from the folders
/// in the home that jobs write to: those are on the job's PATH only.
fn job_script(server: &BuildServer, job: &Job, threads: i64, mem_high: f64, mem_max: f64, hide: bool) -> String {
    let (workdir, base) = job_dirs(server, job);
    format!(
        r#"J="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
cd "$HOME"/{workdir} || exit 97
W=$(PATH="$J" command -v sccache 2>/dev/null || true)
{hide}exec systemd-run --user --quiet --wait --pipe --collect --unit=af-job-{id} --working-directory="$PWD" \
  -p CPUWeight=10 -p IOWeight=10 -p Nice=10 -p MemoryHigh={mem_high}G -p MemoryMax={mem_max}G "$@" \
  -E PATH="$J" -E CARGO_TARGET_DIR="$HOME"/{base}/target -E CARGO_BUILD_JOBS={threads} -E CARGO_TERM_COLOR=never -E NO_COLOR=1 \
  ${{W:+-E RUSTC_WRAPPER="$W" -E SCCACHE_DIR="$HOME"/{root}/.sccache -E SCCACHE_CACHE_SIZE=60G \
    -E SCCACHE_IDLE_TIMEOUT=0 -p RuntimeDirectory=af-job-{id} -p RuntimeDirectoryMode=0700 \
    -E SCCACHE_SERVER_UDS="${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}/af-job-{id}/sccache.sock"}} \
  -- sh -c {cmd}
"#,
        workdir = sh_quote(&workdir),
        hide = if hide { HIDE } else { "set --\n" },
        id = job.id,
        base = sh_quote(&base),
        root = sh_quote(&server.root),
        cmd = sh_quote(&format!("exec 2>&1; {}", job.command_line())),
    )
}

/// The script a Mac runs for a job. No systemd there: the job's shell leads a process group of
/// its own (the builder starts every script so) and writes it down, so the scheduler can pause
/// (STOP, CONT) and stop the whole group; the command runs at niceness 10, in the sandbox that
/// hides the builder's token where `guard_script` found that works. macOS has no memory limit for
/// a group of processes: the scheduler's pause when memory runs short is all there is.
///
/// Its programs come by full path, never from the folders jobs write to (`J`, the job's PATH).
/// The job's sccache server leaves the process group, so it's stopped at the end, in the sandbox
/// like the job; a cancelled job's ends by itself after two hours without a request (longer than
/// any one compile, see `job_script`).
fn job_script_mac(server: &BuildServer, job: &Job, threads: i64, hide: bool) -> String {
    let (workdir, base) = job_dirs(server, job);
    // The builder's own PATH has the system's programs first; a job's has Homebrew's before them.
    format!(
        r#"J="$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
cd "$HOME"/{workdir} || exit 97
W=$(PATH="$J" command -v sccache 2>/dev/null || true)
{hide}/bin/mkdir -p "$P" && echo $$ > "$P/af-job-{id}.pid" || exit 97
set -- /usr/bin/env PATH="$J" CARGO_TARGET_DIR="$HOME"/{base}/target CARGO_BUILD_JOBS={threads} CARGO_TERM_COLOR=never NO_COLOR=1 \
  ${{W:+RUSTC_WRAPPER="$W" SCCACHE_DIR="$HOME"/{root}/.sccache SCCACHE_CACHE_SIZE=60G SCCACHE_SERVER_PORT={port} SCCACHE_IDLE_TIMEOUT=7200}}
[ -n "$S" ] && set -- /usr/bin/sandbox-exec -p "$S" "$@"
/usr/bin/nice -n 10 "$@" /bin/sh -c {cmd}
c=$?
[ -z "$W" ] || "$@" "$W" --stop-server >/dev/null 2>&1
/bin/rm -f "$P/af-job-{id}.pid"
exit $c
"#,
        workdir = sh_quote(&workdir),
        hide = if hide { HIDE_MAC.to_owned() } else { format!("{MAC_JOBS}\nS=\n") },
        id = job.id,
        port = sccache_port(job.id),
        base = sh_quote(&base),
        root = sh_quote(&server.root),
        cmd = sh_quote(&format!("exec 2>&1; {}", job.command_line())),
    )
}

/// The script Windows runs for a job, in Git's sh: the builder program runs the command in a job
/// object of its own (`windows_builder`), with a memory limit and at a lower priority. The command
/// goes to it in Base64: sh rewrites what looks like a path when it starts a Windows program.
fn job_script_windows(server: &BuildServer, job: &Job, threads: i64, mem_max: f64) -> String {
    use base64::Engine;
    let (workdir, base) = job_dirs(server, job);
    format!(
        r#"J="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
cd "$HOME"/{workdir} || exit 97
W=$(PATH="$J" command -v sccache 2>/dev/null || true)
if [ -n "$W" ]; then export RUSTC_WRAPPER="$W" SCCACHE_DIR="$HOME"/{root}/.sccache SCCACHE_CACHE_SIZE=60G SCCACHE_SERVER_PORT={port} SCCACHE_IDLE_TIMEOUT=0; fi
export CARGO_TARGET_DIR="$HOME"/{base}/target CARGO_BUILD_JOBS={threads} CARGO_TERM_COLOR=never NO_COLOR=1 PATH="$J"
exec "$AGENTFLOW_BUILDER" job run {id} --memory {mem_max} {cmd}
"#,
        workdir = sh_quote(&workdir),
        id = job.id,
        port = sccache_port(job.id),
        base = sh_quote(&base),
        root = sh_quote(&server.root),
        cmd = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("exec 2>&1; {}", job.command_line())),
    )
}

/// A job's folder to run in, and its project's work folder (both under the builder's home).
fn job_dirs(server: &BuildServer, job: &Job) -> (String, String) {
    let base = work_dir(server, &job.project, job.slot);
    let workdir = if job.setup {
        // `flow remote --setup`: tools go into the builder's home (the owner, 2026-11-13).
        ".".to_owned()
    } else if job.subdir.is_empty() {
        format!("{base}/work")
    } else {
        format!("{base}/work/{}", job.subdir)
    };
    (workdir, base)
}

/// Keeps what a job's check found for its builder's page, and tells the owner in the Log when a
/// builder's jobs can read its token from now on (once, not with every job).
async fn note_guard(state: &crate::web::AppState, server: &BuildServer, job: &Job, open: Option<&str>) {
    let open = open.map(str::to_owned);
    let changed = {
        let mut live = state.remote.lock().unwrap_or_else(|e| e.into_inner());
        let s = live.servers.entry(server.name.clone()).or_default();
        let changed = s.token_open != open;
        s.token_open = open.clone();
        changed
    };
    if let (true, Some(why)) = (changed, open) {
        let entry = crate::activity::Entry {
            actor_kind: "project".into(),
            actor: job.project.clone(),
            project: Some(job.project.clone()),
            via: crate::activity::Via::Build,
            action: crate::activity::Action::Run,
            summary: format!("jobs on {} can read its AgentFlow token: {why}", server.name),
            target: Some(job.target()),
            status: None,
            duration_ms: None,
            ip: None,
            detail: None,
            severity: "warn",
        };
        crate::activity::write(&state.db, entry).await;
    }
}

async fn run_started(
    state: crate::web::AppState,
    server: BuildServer,
    job: Job,
    threads: i64,
    probe: Probe,
    stop: tokio::sync::oneshot::Receiver<()>,
) {
    let data_dir = state.config.data_dir();
    let path = log_path(&data_dir, job.id);
    if let Some(p) = path.parent() {
        let _ = tokio::fs::create_dir_all(p).await;
    }
    let file = match tokio::fs::File::create(&path).await {
        Ok(f) => f,
        Err(e) => {
            finish(&state, &job, "failed", &format!("can't write the output: {e}"), None, None).await;
            return;
        }
    };
    let mut out = Out::new(file, 0, 0);
    let started = crate::activity::Entry {
        actor_kind: "project".into(),
        actor: job.project.clone(),
        project: Some(job.project.clone()),
        via: crate::activity::Via::Build,
        action: crate::activity::Action::Run,
        summary: format!("job #{} on {} started: {}", job.id, server.name, job.command_line()),
        target: Some(job.target()),
        status: None,
        duration_ms: None,
        ip: None,
        detail: None,
        severity: "info",
    };
    crate::activity::write(&state.db, started).await;

    if !job.setup {
        out.line(&note(&format!(
            "copying {} to {}",
            if job.dir.is_empty() { "the snapshot" } else { &job.dir },
            server.name
        )))
        .await;
    }
    let synced = if job.setup { Ok(Synced::default()) } else { daemon_sync(&server, &job).await };
    let synced = match synced {
        Ok(s) => s,
        Err(e) => {
            out.line(&note(&format!("couldn't copy the changes: {e:#}"))).await;
            flush(&state, &job, &mut out).await;
            finish(&state, &job, "failed", &format!("{e:#}"), None, Some(&out)).await;
            return;
        }
    };
    if !job.setup {
        out.line(&note(&format!(
            "at commit {} plus {} changed file{} ({} bytes sent)",
            synced.sha.get(..8).unwrap_or(""),
            synced.changed,
            if synced.changed == 1 { "" } else { "s" },
            synced.sent
        )))
        .await;
    }
    if !synced.cleaned.is_empty() {
        out.line(&note(&format!(
            "took git settings a job had left out of the work folder's config (the builder's own git doesn't run with them): {}",
            synced.cleaned.join(", ")
        )))
        .await;
    }
    if synced.put_back > 0 {
        let more = synced.put_back.saturating_sub(synced.put_back_named.len());
        out.line(&note(&format!(
            "put back {} source file{} an earlier job had changed or deleted here: {}{}",
            synced.put_back,
            if synced.put_back == 1 { "" } else { "s" },
            synced.put_back_named.join(", "),
            if more > 0 { format!(" and {more} more") } else { String::new() }
        )))
        .await;
    }
    let (id, sha, changed, sent) = (job.id, synced.sha.clone(), synced.changed as i64, synced.sent);
    let _ = state
        .db
        .run(async move |c| {
            q!(
                // (A job cancelled meanwhile keeps its reason.)
                "UPDATE remote_jobs SET commit_sha = ?2, dirty = ?3, sent_bytes = ?4,
                        reason = CASE WHEN state = 'running' THEN '' ELSE reason END WHERE id = ?1",
                id,
                sha,
                changed,
                sent
            )
            .exec(c)
            .await?;
            Ok(())
        })
        .await;

    // Cancelled while its files were copied (T-165): its command never starts. The copy itself
    // was left to end, so the work folder is whole for the project's next job.
    if state.db.run(async move |c| get(c, id).await).await.ok().flatten().is_some_and(|j| j.state == "cancelled") {
        finish_run(state, server, job, None, out).await;
        return;
    }

    let mem_high = (probe.mem_free_gb - server.reserve_memory_gb).max(8.0).floor();
    let mem_max = (probe.mem_total_gb - server.reserve_memory_gb).max(mem_high + 2.0).floor();
    let command = job.command_line();
    // Can the job's unit be kept from the builder's token? (T-168)
    let os = probe.system();
    let guard = run_script(&data_dir, &server, &guard_script(job.id, os), Duration::from_secs(60)).await;
    let hide = match guard.as_ref().ok().and_then(|answer| Guard::from_answer(answer)) {
        Some(Guard::Hidden) => {
            note_guard(&state, &server, &job, None).await;
            true
        }
        Some(Guard::Open(why)) => {
            out.line(&format!("warning: jobs on this builder can read its AgentFlow token: {why}")).await;
            note_guard(&state, &server, &job, Some(&why)).await;
            false
        }
        Some(Guard::DropIn(path)) => {
            let reason = format!("a systemd drop-in on {} applies to job units: {path}", server.name);
            out.line(&note(&format!(
                "not started: {reason}. It can show a job the builder's AgentFlow token; remove it there"
            )))
            .await;
            flush(&state, &job, &mut out).await;
            finish(&state, &job, "failed", &reason, None, Some(&out)).await;
            return;
        }
        None => {
            let reason = match guard {
                Err(e) => format!("couldn't check {} before the job: {e:#}", server.name),
                Ok(odd) => format!("couldn't check {} before the job: it said {:?}", server.name, odd.trim()),
            };
            out.line(&note(&reason)).await;
            flush(&state, &job, &mut out).await;
            finish(&state, &job, "failed", &reason, None, Some(&out)).await;
            return;
        }
    };
    let (script, memory) = match os {
        Os::Mac => (
            job_script_mac(&server, &job, threads, hide),
            format!("no memory limit on macOS: paused below {} GB free", server.reserve_memory_gb),
        ),
        Os::Windows => (job_script_windows(&server, &job, threads, mem_max), format!("memory up to {mem_max} GB")),
        Os::Linux => {
            (job_script(&server, &job, threads, mem_high, mem_max, hide), format!("memory up to {mem_high} GB"))
        }
    };
    out.line(&note(&format!("{command}   ({threads} threads to start with; low priority; {memory})"))).await;
    flush(&state, &job, &mut out).await;

    let code = stream_daemon(&state, &server, &job, script, stop, &mut out).await;
    finish_run(state, server, job, code, out).await;
}

async fn finish_run(state: crate::web::AppState, server: BuildServer, job: Job, code: Option<i64>, mut out: Out) {
    state.remote.lock().unwrap_or_else(|e| e.into_inner()).running.remove(&job.id);
    let id = job.id;
    let _ = state
        .db
        .run(async move |c| {
            q!("UPDATE remote_jobs SET req_id = NULL WHERE id = ?1", id).exec(c).await?;
            Ok(())
        })
        .await;
    if state.db.run(async move |c| get(c, id).await).await.ok().flatten().is_some_and(|j| j.state == "cancelled") {
        out.line(&note("cancelled")).await;
        flush(&state, &job, &mut out).await;
        log_finish(&state, &job, "cancelled", None, &out).await;
        return;
    }
    after_run(&state, &server, &job, code, &mut out).await;
}

/// Runs the job's script on a builder that connected itself. A dropped connection doesn't end
/// it: the builder sends the rest when it's back.
async fn stream_daemon(
    state: &crate::web::AppState,
    server: &BuildServer,
    job: &Job,
    script: String,
    stop: tokio::sync::oneshot::Receiver<()>,
    out: &mut Out,
) -> Option<i64> {
    let (rid, events) = match crate::builders::hub().stream(&server.name, script) {
        Ok(x) => x,
        Err(e) => {
            out.line(&note(&format!("{e:#}"))).await;
            return None;
        }
    };
    // Kept, so a restarted AgentFlow follows the job again instead of failing it.
    let id = job.id;
    let _ = state
        .db
        .run(async move |c| {
            q!("UPDATE remote_jobs SET req_id = ?2 WHERE id = ?1", id, rid as i64).exec(c).await?;
            Ok(())
        })
        .await;
    // The connection it starts on: a later one is asked whether it still has the job.
    let conn = crate::builders::hub().since(&server.name);
    follow(state, server, job, Stream { rid, events, conn, stop }, out).await
}

/// A job that ran on while AgentFlow restarted: its output goes on into the same file, and it
/// finishes as any other (the builder kept what it said meanwhile and sends it now).
async fn resume_job(
    state: crate::web::AppState,
    server: BuildServer,
    job: Job,
    rid: u64,
    events: tokio::sync::mpsc::UnboundedReceiver<crate::builders::Event>,
) {
    let (tx, stop) = tokio::sync::oneshot::channel();
    state.remote.lock().unwrap_or_else(|e| e.into_inner()).running.insert(job.id, Some(tx));
    let path = log_path(&state.config.data_dir(), job.id);
    // Where it was: the file's bytes (MAX_OUTPUT keeps it small) and lines, or the row's count when
    // the file was cut.
    let (bytes, newlines) = tokio::fs::read(&path)
        .await
        .map(|b| (b.len() as u64, b.iter().filter(|c| **c == b'\n').count() as i64))
        .unwrap_or_default();
    let file = match tokio::fs::OpenOptions::new().append(true).create(true).open(&path).await {
        Ok(f) => f,
        Err(e) => {
            state.remote.lock().unwrap_or_else(|e| e.into_inner()).running.remove(&job.id);
            crate::builders::hub().forget(rid);
            finish(&state, &job, "failed", &format!("can't write the output: {e}"), None, None).await;
            return;
        }
    };
    let mut out = Out::new(file, bytes, newlines.max(job.lines));
    // Its counts go on from the row's, not from 0.
    (out.warnings, out.errors) = (job.warnings, job.errors);
    out.line(&note("AgentFlow restarted; following the job again")).await;
    // No connection is known to be the job's (02-8): a builder that was back before the job was
    // adopted may have sent its end to nobody, so whichever connection is there gets asked once.
    let code = follow(&state, &server, &job, Stream { rid, events, conn: None, stop }, &mut out).await;
    finish_run(state, server, job, code, out).await;
}

/// How long a builder that connected anew gets to send what it kept (the same process does: the
/// job's lines, its end) before it's asked whether it still has the job.
const RECONNECT_GRACE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });

/// A job's unit on a builder that connected anew.
#[derive(Debug, PartialEq, Eq)]
enum Reconnected {
    /// Its unit runs and the builder still streams it: the same builder process, back.
    Streaming,
    /// Its unit runs, but nothing streams it: the builder restarted and lost the job's output.
    Orphaned,
    /// Its unit is gone: it ended while the builder was away, and its end was lost with it.
    Gone,
}

impl Reconnected {
    /// What the builder runs to tell: the unit's state, and whether this builder process still
    /// has the `systemd-run` that streams it (`job_script` ends in it, so it's the builder's own
    /// child, as this script's shell is: `$PPID`). One left behind by a builder process that's gone
    /// streams to nobody, and its job's end would never come.
    ///
    /// On a Mac the job's shell is that child itself, and the leader of the job's process group.
    /// On Windows a job never outlives its builder, so one that's there is streamed.
    fn script(id: i64, os: Os) -> String {
        if os == Os::Windows {
            return format!("\"$AGENTFLOW_BUILDER\" job state {id}\n");
        }
        if os == Os::Mac {
            return format!(
                r#"{MAC_JOBS}
f="$P/af-job-{id}.pid"
if [ -f "$f" ] && g=$(cat "$f") && kill -s 0 -- "-$g" 2>/dev/null; then
  if [ "$(ps -o ppid= -p "$g" | tr -d ' ')" = "$PPID" ]; then echo streaming; else echo orphaned; fi
else echo gone; fi
"#
            );
        }
        format!(
            "if systemctl --user is-active --quiet af-job-{id}.service; then\n\
             \x20 if pgrep -P \"$PPID\" -f -- '--unit=af-job-{id} ' >/dev/null; then echo streaming; else echo orphaned; fi\n\
             else echo gone; fi\n"
        )
    }

    /// None: an answer it doesn't know, so ask again (a wrong give-up loses a running job, and
    /// taking it for "streaming" would leave a lost one running for good).
    fn from_answer(text: &str) -> Option<Self> {
        match text.trim() {
            "streaming" => Some(Reconnected::Streaming),
            "orphaned" => Some(Reconnected::Orphaned),
            "gone" => Some(Reconnected::Gone),
            _ => None,
        }
    }
}

/// A job's script on its builder, as `follow` needs it.
struct Stream {
    /// The request it runs as there.
    rid: u64,
    /// Its lines and its end.
    events: tokio::sync::mpsc::UnboundedReceiver<crate::builders::Event>,
    /// The builder's connection it runs on, when that's known: another one is asked whether it
    /// still has the job (see RECONNECT_GRACE).
    conn: Option<i64>,
    /// Fires when the job is cancelled.
    stop: tokio::sync::oneshot::Receiver<()>,
}

/// The job's lines into its output until it ends.
async fn follow(
    state: &crate::web::AppState,
    server: &BuildServer,
    job: &Job,
    stream: Stream,
    out: &mut Out,
) -> Option<i64> {
    let Stream { rid, mut events, mut conn, mut stop } = stream;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    // A builder gone for good (restarted, removed) never reports: give up after 10 minutes offline.
    let mut offline_since: Option<std::time::Instant> = None;
    // A builder back after a restart never reports either: when a connection other than the
    // job's was first seen.
    let mut back_at: Option<std::time::Instant> = None;
    let code = loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Some(crate::builders::Event::Line(l)) => out.line(&l).await,
                Some(crate::builders::Event::Exit(c)) => break Some(i64::from(c)),
                Some(crate::builders::Event::Error(e)) => {
                    out.line(&note(&e)).await;
                    break None;
                }
                None => break None,
            },
            _ = tick.tick() => {
                flush(state, job, out).await;
                let hub = crate::builders::hub();
                if hub.is_online(&server.name) {
                    offline_since = None;
                    let now_conn = hub.since(&server.name);
                    if now_conn.is_some() && now_conn != conn
                        && back_at.get_or_insert_with(std::time::Instant::now).elapsed() > RECONNECT_GRACE
                    {
                        back_at = None;
                        let check = run_script(&state.config.data_dir(), server, &Reconnected::script(job.id, os_of(state, server)), Duration::from_secs(15)).await;
                        // Not answered, or not with an answer it knows: ask again after another grace.
                        if let Some(answer) = check.ok().and_then(|text| Reconnected::from_answer(&text)) {
                            conn = now_conn;
                            let lost = match answer {
                                Reconnected::Streaming => None,
                                Reconnected::Orphaned => {
                                    let id = job.id;
                                    let _ = state.db.run(async move |c| set_stop_pending(c, id, true).await).await;
                                    try_stop(state, server, id).await;
                                    Some("its builder restarted and lost the job's output; stopped it there")
                                }
                                Reconnected::Gone => {
                                    // The same builder process, back: the job's end isn't lost, it's
                                    // on its way here or here already (02-1). Take it.
                                    let mut end = None;
                                    while let Ok(ev) = events.try_recv() {
                                        match ev {
                                            crate::builders::Event::Line(l) => out.line(&l).await,
                                            crate::builders::Event::Exit(c) => end = Some(Some(i64::from(c))),
                                            crate::builders::Event::Error(e) => {
                                                out.line(&note(&e)).await;
                                                end = Some(None);
                                            }
                                        }
                                    }
                                    if let Some(code) = end {
                                        break code;
                                    }
                                    Some("its builder restarted, and the job ended while it was away")
                                }
                            };
                            if let Some(why) = lost {
                                tracing::info!("job #{}: {} came back without it: {why}", job.id, server.name);
                                out.line(&note(&format!("{} came back without this job: {why}; giving up", server.name))).await;
                                break None;
                            }
                        }
                    }
                } else {
                    // The grace is the new connection's: one that dropped again gave none.
                    back_at = None;
                    if offline_since.get_or_insert_with(std::time::Instant::now).elapsed() > Duration::from_secs(600) {
                        out.line(&note(&format!("{} has been offline for 10 minutes; giving up on this job", server.name))).await;
                        // It may still run there: stopped when the builder is back, and its slot is
                        // kept until then (T-166).
                        let id = job.id;
                        let _ = state.db.run(async move |c| set_stop_pending(c, id, true).await).await;
                        break None;
                    }
                }
            }
            _ = &mut stop => {
                // Cancelled. The builder ends the stream; the unit itself is `cancel`'s to stop, and
                // once more from here, for one that started after `cancel` looked.
                crate::builders::hub().kill(&server.name, rid);
                let id = job.id;
                let _ = state.db.run(async move |c| set_stop_pending(c, id, true).await).await;
                try_stop(state, server, id).await;
                break None;
            }
        }
    };
    crate::builders::hub().forget(rid);
    code
}

/// What follows a run: bring back what was asked for, and finish.
async fn after_run(state: &crate::web::AppState, server: &BuildServer, job: &Job, code: Option<i64>, out: &mut Out) {
    let (state, server, job) = (state.clone(), server.clone(), job.clone());
    match code {
        Some(0) => {
            // Bring back what was asked for.
            let mut fetched = Vec::new();
            for f in &job.fetch {
                match daemon_fetch(&state, &server, &job, f).await {
                    Ok(()) => fetched.push(f.clone()),
                    Err(e) => out.line(&note(&format!("couldn't bring back {f}: {e:#}"))).await,
                }
            }
            if !fetched.is_empty() {
                out.line(&note(&format!("brought back {}", fetched.join(", ")))).await;
            }
            flush(&state, &job, out).await;
            let missing = fetched.len() < job.fetch.len();
            finish(
                &state,
                &job,
                if missing { "failed" } else { "done" },
                if missing { "not everything came back" } else { "" },
                code,
                Some(&*out),
            )
            .await;
        }
        Some(255) | None => {
            out.line(&note(&format!("lost the connection to {}", server.name))).await;
            flush(&state, &job, out).await;
            finish(&state, &job, "failed", &format!("lost the connection to {}", server.name), code, Some(&*out)).await;
        }
        Some(c) => {
            out.line(&note(&format!("exit code {c}"))).await;
            flush(&state, &job, out).await;
            finish(&state, &job, "failed", &format!("exit code {c}"), code, Some(&*out)).await;
        }
    }
}

/// Brings a builder's work folder to the job's snapshot (see `crate::builders`).
async fn daemon_sync(server: &BuildServer, job: &Job) -> anyhow::Result<Synced> {
    let work = format!("{}/work", work_dir(server, &job.project, job.slot));
    let shared = shared_git(server, &job.project);
    let seed = format!("{}/work", work_dir(server, &job.project, 0));
    let (manifest, bundle) = (job.manifest.clone(), job.bundle.clone());
    let (code, stdout, stderr) = crate::builders::hub()
        .ask(
            &server.name,
            |id| crate::builders::Request::Sync { id, work, manifest, bundle, commit: String::new(), shared, seed },
            Duration::from_secs(1800),
        )
        .await?;
    if code != 0 {
        bail!("{}", stderr.trim().lines().last().unwrap_or("the sync failed"));
    }
    let v: serde_json::Value = serde_json::from_str(&stdout).context("the builder's sync report")?;
    let texts = |key: &str| -> Vec<String> {
        v[key].as_array().map(|a| a.iter().filter_map(|k| k.as_str().map(str::to_owned)).collect()).unwrap_or_default()
    };
    Ok(Synced {
        // Only a commit git there really has: the next bundle starts from it.
        sha: if v["git"].as_bool().unwrap_or(false) {
            v["commit"].as_str().unwrap_or("").to_owned()
        } else {
            String::new()
        },
        changed: v["changed"].as_u64().unwrap_or(0) as usize,
        sent: v["received"].as_i64().unwrap_or(0),
        cleaned: texts("cleaned"),
        // (Nothing from a builder from before it.)
        put_back: v["put_back"].as_u64().unwrap_or(0) as usize,
        put_back_named: texts("put_back_named"),
    })
}

/// A builder sends a path of the job back to the server, where `flow remote` fetches it.
async fn daemon_fetch(state: &crate::web::AppState, server: &BuildServer, job: &Job, path: &str) -> anyhow::Result<()> {
    check_fetch(path)?;
    let base = work_dir(server, &job.project, job.slot);
    let from = match path.strip_prefix("target/") {
        Some(rest) => format!("{base}/target/{rest}"),
        None => format!("{base}/work/{path}"),
    };
    let name = crate::web::builders::result_name(path);
    let (jid, n2) = (job.id, name.clone());
    let (code, _, stderr) = crate::builders::hub()
        .ask(
            &server.name,
            |id| crate::builders::Request::Upload { id, job: jid, from, name: n2 },
            Duration::from_secs(1800),
        )
        .await?;
    if code != 0 {
        bail!("{}", stderr.trim().lines().last().unwrap_or("the upload failed"));
    }
    state
        .db
        .run(async move |c| {
            let list: String = q!("SELECT artifacts FROM remote_jobs WHERE id = ?1", jid).one(c).await?;
            let mut v: Vec<String> = serde_json::from_str(&list).unwrap_or_default();
            if !v.contains(&name) {
                v.push(name);
            }
            q!("UPDATE remote_jobs SET artifacts = ?2 WHERE id = ?1", jid, serde_json::to_string(&v)?).exec(c).await?;
            Ok(())
        })
        .await?;
    Ok(())
}

async fn finish(state: &crate::web::AppState, job: &Job, st: &str, reason: &str, code: Option<i64>, out: Option<&Out>) {
    let (id, s, r) = (job.id, st.to_owned(), reason.to_owned());
    let (project_id, server) = (job.project_id, job.server.clone());
    // Its row in Timings is the job, by its name (D-275), linked to its page.
    let what = if job.name.trim().is_empty() { job.command.join(" ") } else { job.name.clone() };
    let _ = state
        .db
        .run(async move |c| {
            let now = now_ms();
            q!("UPDATE remote_jobs SET state = ?2, reason = ?3, exit_code = ?4, finished_at = ?5 WHERE id = ?1 AND state != 'cancelled'", id, s, r, code, now).exec(c).await?;
            // Its timing: on what the agent said it's on, else the one task in doing (or the one
            // step under way), when that's clear.
            let (started, on_record, on_milestone): (Option<i64>, Option<i64>, Option<i64>) = q!("SELECT started_at, on_record, on_milestone FROM remote_jobs WHERE id = ?1", id).row(c).await.and_then(|r| -> anyhow::Result<_> { let r = &r; Ok((r.get(0)?, r.get(1)?, r.get(2)?)) })?;
            if let (Some(started), "done" | "failed") = (started, s.as_str()) {
                let p = crate::projects::get_by_id(c, project_id).await?;
                let on = match (on_record, on_milestone) {
                    (Some(r), _) => crate::records::get(c, r).await.map(crate::times::On::Record),
                    (None, Some(m)) => crate::projects::get_milestone(c, m).await.map(crate::times::On::Step),
                    (None, None) => crate::times::resolve_on(c, project_id, &p.slug, None).await,
                };
                if let Ok(on) = on {
                    let what: String = what.chars().take(200).collect();
                    crate::times::add(
                        c,
                        project_id,
                        &on,
                        &crate::times::NewTiming {
                            what: &what,
                            place: &server,
                            wall_ms: now - started,
                            cpu_ms: None,
                            peak_mb: None,
                            exit_code: code,
                            note: "",
                            job_id: Some(id),
                        },
                        "agentflow",
                    ).await?;
                }
            }
            Ok(())
        })
        .await;
    if let Some(out) = out {
        log_finish(state, job, st, code, out).await;
    }
}

/// The job's entry in the Log: its result, and the lines worth seeing (the start, warnings and
/// errors, the end), each cut as the Log cuts a summary; the whole output is the job's file.
async fn log_finish(state: &crate::web::AppState, job: &Job, st: &str, code: Option<i64>, out: &Out) {
    let started = job.started_at.unwrap_or(job.created_at);
    let took = {
        let s = (now_ms() - started) / 1000;
        if s >= 3600 {
            format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
        } else {
            format!("{}:{:02}", s / 60, s % 60)
        }
    };
    let result = match (st, code) {
        ("done", _) => "ok".to_owned(),
        ("cancelled", _) => "cancelled".to_owned(),
        (_, Some(c)) if c != 255 => format!("failed (exit {c})"),
        _ => "failed".to_owned(),
    };
    let mut numbered: Vec<(i64, String)> = out.first.clone();
    numbered.extend(out.highlights.iter().cloned());
    numbered.extend(out.last.iter().cloned());
    numbered.sort_by_key(|(n, _)| *n);
    numbered.dedup_by_key(|(n, _)| *n);
    let lines: Vec<String> = numbered.into_iter().map(|(_, l)| l).collect();
    let e = crate::activity::Entry {
        actor_kind: "project".into(),
        actor: job.project.clone(),
        project: Some(job.project.clone()),
        via: crate::activity::Via::Build,
        action: crate::activity::Action::Run,
        summary: format!(
            "job #{} on {}: {} · {result} · {took} · {} lines, {} warnings, {} errors",
            job.id,
            job.server,
            job.command_line(),
            out.lines,
            out.warnings,
            out.errors
        ),
        target: Some(job.target()),
        status: None,
        duration_ms: Some(now_ms() - started),
        ip: None,
        detail: Some(
            serde_json::json!({"job": job.id, "lines": lines.iter().map(|l| crate::activity::clip(l, 300)).collect::<Vec<_>>()}),
        ),
        severity: if st == "done" || st == "cancelled" {
            if out.warnings > 0 { "warn" } else { "info" }
        } else {
            "error"
        },
    };
    crate::activity::write(&state.db, e).await;
}

/// What a builder runs to delete work folders unused for `keep_days` (it prints each), and with a
/// project's last one the git objects its folders shared (`shared_git`): a hidden folder with the
/// project's whole history, which `*/` doesn't list.
fn cleanup_script(server: &BuildServer) -> String {
    format!(
        "cd \"$HOME\"/{root} 2>/dev/null || exit 0\n\
         for d in */; do d=${{d%/}}; [ -f \"$d/.used\" ] || continue; if [ -n \"$(find \"$d/.used\" -mtime +{days})\" ]; then rm -rf -- \"$d\"; echo \"$d\"; fi; done\n\
         for g in .git-*/; do g=${{g%/}}; p=${{g#.git-}}; [ -d \"$g\" ] || continue; [ -e \"$p\" ] && continue; \
         ls -d -- \"$p\".[0-9]* >/dev/null 2>&1 && continue; rm -rf -- \"$g\"; done\n",
        root = sh_quote(&server.root),
        days = server.keep_days
    )
}

/// Deletes work folders unused for `keep_days`.
async fn cleanup(state: &crate::web::AppState, server: &BuildServer) -> anyhow::Result<()> {
    let script = cleanup_script(server);
    let removed = run_script(&state.config.data_dir(), server, &script, Duration::from_secs(600)).await?;
    for d in removed.lines().filter(|l| !l.is_empty()) {
        let e = crate::activity::Entry::new(
            &crate::auth::Actor::System("build servers"),
            crate::activity::Via::Build,
            crate::activity::Action::System,
            format!("deleted {d}'s work folder on {} (unused for {} days)", server.name, server.keep_days),
        );
        crate::activity::write(&state.db, e).await;
    }
    Ok(())
}

/// The size of each project's work folder there, in GB (for the Machine page).
pub async fn sizes(data_dir: &Path, server: &BuildServer) -> anyhow::Result<Vec<(String, f64)>> {
    let script = format!("cd \"$HOME\"/{} 2>/dev/null && du -sk -- */ .sccache 2>/dev/null\n", sh_quote(&server.root));
    let text = run_script(data_dir, server, &script, Duration::from_secs(60)).await?;
    Ok(text
        .lines()
        .filter_map(|l| {
            let (kb, name) = l.split_once('\t')?;
            Some((name.trim_end_matches('/').to_owned(), kb.trim().parse::<f64>().ok()? / 1048576.0))
        })
        .collect())
}

/// Reads a job's output from `after` (bytes): the text, and where to go on from.
pub fn read_output(data_dir: &Path, id: i64, after: u64, max: u64) -> (String, u64) {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(log_path(data_dir, id)) else { return (String::new(), after) };
    if f.seek(SeekFrom::Start(after)).is_err() {
        return (String::new(), after);
    }
    let mut buf = Vec::new();
    let _ = f.take(max).read_to_end(&mut buf);
    // Only whole lines. A line that fills the whole read is cut there (on a character's edge), or
    // nothing after it would ever be read (02-2); `keepable` keeps new lines shorter than a read.
    let end = match buf.iter().rposition(|b| *b == b'\n') {
        Some(i) => i + 1,
        None if buf.len() as u64 == max => match std::str::from_utf8(&buf) {
            Err(e) if e.error_len().is_none() && e.valid_up_to() > 0 => e.valid_up_to(),
            _ => buf.len(),
        },
        None => 0,
    };
    buf.truncate(end);
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    (text, after + end as u64)
}

/// How many lines a job's output has before byte `at` (its page numbers a tail as in the whole).
pub fn lines_before(data_dir: &Path, id: i64, at: u64) -> usize {
    use std::io::Read;
    let Ok(f) = std::fs::File::open(log_path(data_dir, id)) else { return 0 };
    let (mut r, mut buf, mut n) = (f.take(at), vec![0u8; 256 * 1024], 0);
    while let Ok(k) = r.read(&mut buf) {
        if k == 0 {
            break;
        }
        n += buf[..k].iter().filter(|b| **b == b'\n').count();
    }
    n
}

/// Removes the output of jobs that ended more than OUTPUT_KEPT_DAYS ago (T-180). A job that hasn't
/// ended keeps its file whatever its age: `flow remote` and a restarted AgentFlow read on from it.
/// Also the Log's entries of single lines, from before the file was the one copy, as old. Returns
/// how many files went.
pub async fn remove_old_output(conn: &mut Conn, data_dir: &Path, now: i64) -> anyhow::Result<usize> {
    let cutoff = now - OUTPUT_KEPT_DAYS * 86_400_000;
    let mut removed = 0;
    if let Ok(dir) = std::fs::read_dir(data_dir.join("remote").join("jobs")) {
        for e in dir.flatten() {
            let name = e.file_name();
            let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".log")).and_then(|n| n.parse::<i64>().ok())
            else {
                continue;
            };
            let ended: Option<i64> = q!(
                "SELECT COALESCE(finished_at, created_at) FROM remote_jobs
                     WHERE id = ?1 AND state IN ('done', 'failed', 'cancelled')",
                id
            )
            .opt_one(conn)
            .await?;
            if ended.is_some_and(|t| t < cutoff) && std::fs::remove_file(e.path()).is_ok() {
                removed += 1;
            }
        }
    }
    // A batch at a time, so the database isn't held long; what's left goes next time.
    // MySQL takes neither a LIMIT nor the table itself in the subquery, and has DELETE … LIMIT.
    let batch = match crate::sql::Dialect::of(conn) {
        crate::sql::Dialect::Mysql => "DELETE FROM log WHERE action = 'output' AND at < ?1 ORDER BY seq LIMIT 50000",
        _ => "DELETE FROM log WHERE seq IN (SELECT seq FROM log WHERE action = 'output' AND at < ?1 LIMIT 50000)",
    };
    for _ in 0..20 {
        let n = q!(batch, cutoff).exec(conn).await?;
        if n < 50000 {
            break;
        }
    }
    Ok(removed)
}

/// The scripts a Windows builder gets, for its own test (`builder::windows_tests`).
#[cfg(all(test, windows))]
pub fn windows_scripts(id: i64, command: &str, what: &str) -> String {
    let server = BuildServer { name: "win".into(), root: "agentflow".into(), ..Default::default() };
    let mut job = test_job(id, 1);
    job.command = vec!["sh".into(), "-c".into(), command.into()];
    match what {
        "probe" => PROBE.into(),
        "run" => job_script_windows(&server, &job, 2, 1.0),
        "pause" | "resume" => freeze_script(id, what == "pause", Os::Windows),
        "stop" => stop_script(id, Os::Windows),
        _ => Reconnected::script(id, Os::Windows),
    }
}

#[cfg(test)]
fn test_job(id: i64, project_id: i64) -> Job {
    Job {
        name: String::new(),
        id,
        server: "hq".into(),
        project_id,
        project: "p".into(),
        actor: "p".into(),
        dir: "/x".into(),
        subdir: String::new(),
        command: vec!["cargo".into()],
        fetch: vec![],
        gpu: false,
        state: "queued".into(),
        reason: String::new(),
        exit_code: None,
        commit_sha: String::new(),
        dirty: 0,
        threads: None,
        sent_bytes: None,
        lines: 0,
        warnings: 0,
        errors: 0,
        created_at: 0,
        started_at: None,
        finished_at: None,
        manifest: String::new(),
        bundle: String::new(),
        setup: false,
        artifacts: Vec::new(),
        slot: 0,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn jobs_nobody_follows_are_orphans() {
        let mut f = HashMap::new();
        // First seen: the clock starts; followed recently: kept.
        assert!(orphans(&mut f, &[1, 2], 0).is_empty());
        f.insert(2, 9 * 60_000);
        assert_eq!(orphans(&mut f, &[1, 2], ORPHANED_AFTER_MS + 1), [1]);
        // Finished jobs are forgotten, after a day.
        orphans(&mut f, &[2], ORPHANED_AFTER_MS + 2);
        assert!(f.contains_key(&1));
        orphans(&mut f, &[2], FORGET_FOLLOWED_MS + 1);
        assert!(!f.contains_key(&1));
    }

    /// 02-2: a line longer than one read doesn't stop the output: it comes cut, on a character's
    /// edge, and what follows it comes too.
    #[test]
    fn a_line_longer_than_a_read_doesnt_stop_the_output() {
        let dir = tempfile::tempdir().unwrap();
        let p = log_path(dir.path(), 1);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let long = format!("a{}", "é".repeat(150 * 1024));
        std::fs::write(&p, format!("{long}\nerror: the end\n")).unwrap();
        let (mut after, mut seen) = (0, String::new());
        for _ in 0..4 {
            let (text, next) = read_output(dir.path(), 1, after, 256 * 1024);
            seen.push_str(&text);
            after = next;
        }
        assert!(seen.ends_with("\nerror: the end\n"), "stuck at byte {after}, {} bytes shown", seen.len());
        assert!(!seen.contains('\u{fffd}'), "cut inside a character");
        assert_eq!(seen.replace('\n', ""), format!("{long}error: the end"));
        // A line still being written isn't shown half.
        std::fs::write(&p, "done\nhalf").unwrap();
        assert_eq!(read_output(dir.path(), 1, 0, 256 * 1024), ("done\n".to_owned(), 5));
    }

    /// Review of #196: a private key a job prints goes whole, line by line (item 1); names that
    /// look like tokens stay (item 3); nothing plain is kept below the cap's note (note 4).
    #[tokio::test]
    async fn a_printed_private_key_goes_whole_and_names_stay() {
        let dir = tempfile::tempdir().unwrap();
        let p = log_path(dir.path(), 1);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut out = Out::new(tokio::fs::File::create(&p).await.unwrap(), 0, 0);
        let body = "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW";
        for l in [
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            body,
            body,
            "-----END OPENSSH PRIVATE KEY-----",
            "test lockfile::parses_npm_lockfile_with_git_deps ... FAILED",
            "npm_config_user_agent=npm/10.2.4 node/v20.11.0",
            "test units::weighs_more_than_the_limit_allows ... ok",
            // A key whose END never comes: what follows is dropped only so far.
            "-----BEGIN RSA PRIVATE KEY-----",
        ] {
            out.line(l).await;
        }
        for _ in 0..KEY_LINES {
            out.line(body).await;
        }
        out.line("after a key without its end").await;
        out.bytes = MAX_OUTPUT - 1000;
        out.line(&"p".repeat(5000)).await;
        out.line("plain after the note").await;
        out.file.flush().await.unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains(body) && !text.contains("-----END"), "the key's body is kept:\n{text}");
        assert_eq!(text.matches("[redacted private key]").count(), 2, "{text}");
        for name in ["parses_npm_lockfile_with_git_deps", "npm_config_user_agent", "weighs_more_than_the_limit_allows"]
        {
            assert!(text.contains(name), "{name} is redacted:\n{text}");
        }
        assert!(text.contains("after a key without its end"), "{text}");
        assert!(text.contains("only errors and AgentFlow's notes are kept"), "{text}");
        assert!(!text.contains("plain after the note"), "{text}");
    }

    /// T-180, 05-9, 02-2: what a job prints is kept once, in its file: secrets redacted, a line cut
    /// at MAX_LINE, the file at MAX_OUTPUT, past which only errors and AgentFlow's notes go on.
    /// Every line is counted.
    #[tokio::test]
    async fn output_is_kept_redacted_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let p = log_path(dir.path(), 1);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut out = Out::new(tokio::fs::File::create(&p).await.unwrap(), 0, 0);
        let token = crate::util::new_secret("af_prj_");
        out.line(&format!("TOKEN={token}")).await;
        out.line(&format!("{} {token} {}", "x".repeat(MAX_LINE - 20), "z".repeat(100))).await;
        // Most of the way to the cap at once, as a resumed job's file.
        out.bytes = MAX_OUTPUT - 100;
        out.line(&"y".repeat(50)).await;
        out.line(&"y".repeat(50)).await;
        out.line("plain, past the cap").await;
        out.line("error: kept past the cap").await;
        out.line(&note("exit code 101")).await;
        out.file.flush().await.unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "TOKEN=[redacted]");
        assert!(!text.contains(&token));
        let cut = lines[1];
        assert!(cut.len() <= MAX_LINE + 40, "{}", cut.len());
        assert!(cut.ends_with("x [redacted] zzzzzzzz … (line cut: 64 KB)"), "{}", &cut[cut.len() - 60..]);
        assert_eq!(lines[2], "y".repeat(50));
        assert!(lines[3].ends_with("the output passed 32 MB: from here on only errors and AgentFlow's notes are kept"));
        assert_eq!(lines[4], "error: kept past the cap");
        assert!(lines[5].ends_with("exit code 101") && lines.len() == 6, "{:?}", &lines[2..]);
        assert_eq!((out.lines, out.errors), (7, 1), "what isn't kept is counted");
        // A job printing errors without end stops growing the file too.
        for _ in 0..2000 {
            out.line(&format!("error: {}", "e".repeat(1000))).await;
        }
        assert!(out.bytes <= MAX_OUTPUT + OUTPUT_TAIL && out.bytes > MAX_OUTPUT + OUTPUT_TAIL - 1100, "{}", out.bytes);
    }

    #[test]
    fn another_servers_round_keeps_a_jobs_clock() {
        // Two builders, rounds in turn: job 7 runs on the first, the second has none. Nobody
        // follows job 7, so it's an orphan 10 minutes on, whatever the second's rounds did.
        let mut f = HashMap::new();
        let mut now = 0;
        let mut found = Vec::new();
        while now <= ORPHANED_AFTER_MS + 3_000 {
            found = orphans(&mut f, &[7], now);
            if !found.is_empty() {
                break;
            }
            assert!(orphans(&mut f, &[], now + 1_500).is_empty());
            now += 3_000;
        }
        assert_eq!(found, [7], "job 7 never became an orphan");
    }

    #[test]
    fn a_builder_back_without_the_job_gives_up() {
        assert_eq!(Reconnected::from_answer("streaming\n"), Some(Reconnected::Streaming));
        assert_eq!(Reconnected::from_answer("orphaned\n"), Some(Reconnected::Orphaned));
        assert_eq!(Reconnected::from_answer("gone\n"), Some(Reconnected::Gone));
        // An answer it doesn't know (none at all, too): neither given up on nor taken for
        // streaming, which would be the last time it's asked. It's asked again.
        assert_eq!(Reconnected::from_answer("odd"), None);
        assert_eq!(Reconnected::from_answer(""), None);
        let script = Reconnected::script(42, Os::Linux);
        assert!(script.contains("af-job-42.service") && script.contains("'--unit=af-job-42 '"), "{script}");
        // Only a systemd-run this builder process started streams to it.
        assert!(script.contains("pgrep -P \"$PPID\" -f"), "{script}");
    }

    /// T-168: a job's unit is started without a view of the builder's token and of the service
    /// manager that would start it a unit with one; and what runs outside the unit takes no
    /// program from the folders jobs write to.
    #[test]
    fn a_jobs_unit_doesnt_see_the_builders_token() {
        let server = BuildServer { name: "hq".into(), root: "agentflow".into(), ..Default::default() };
        let mut job = test_job(7, 1);
        job.command = vec!["cargo".into(), "test".into()];
        let script = job_script(&server, &job, 8, 30.0, 60.0, true);
        let hidden = [
            r#"-p InaccessiblePaths=-"$C""#,
            r#"-p InaccessiblePaths=-"$T""#,
            r#"-p InaccessiblePaths=-"$R/systemd""#,
            r#"-p InaccessiblePaths=-"$R/bus""#,
            // Review of #198, item 1a: where a job would leave a drop-in for the next job's unit.
            r#"-p InaccessiblePaths=-"$HOME/.config/systemd""#,
            r#"-p InaccessiblePaths=-"$HOME/.local/share/systemd""#,
        ];
        for hidden in hidden {
            assert!(script.contains(hidden), "{hidden} is missing:\n{script}");
        }
        assert!(script.contains(r#"C="$HOME/.config/agentflow""#), "{script}");
        assert!(script.contains("T=${AGENTFLOW_BUILDER_TOKEN_FILE:-$C/builder.token}"), "{script}");
        let unit = script.split("exec systemd-run").nth(1).expect("the job's unit");
        assert!(unit.contains("--unit=af-job-7 ") && unit.contains(r#"-p MemoryMax=60G "$@""#), "{unit}");
        assert!(unit.trim_end().ends_with("-- sh -c 'exec 2>&1; cargo test'"), "{unit}");
        assert!(unit.contains(r#"-E PATH="$J""#), "{unit}");
        assert!(script.starts_with(r#"J="$HOME/.local/bin:$HOME/.cargo/bin:$PATH""#), "{script}");
        assert!(!script.contains("export PATH"), "the home's folders are on the job's PATH only:\n{script}");
        // Where the check found it can't be hidden, the unit is started without.
        let open = job_script(&server, &job, 8, 30.0, 60.0, false);
        assert!(open.contains("\nset --\nexec systemd-run") && !open.contains("InaccessiblePaths"), "{open}");
    }

    /// Imaginarium, 2026-12-28: a job's sccache server ended with it and took the compiles of the
    /// jobs next to it along. Each has its own now, with the cache shared.
    #[test]
    fn each_job_has_an_sccache_server_of_its_own() {
        let server = BuildServer { name: "hq".into(), root: "agentflow".into(), ..Default::default() };
        let (mut a, mut b) = (test_job(9748, 1), test_job(9749, 1));
        a.command = vec!["true".into()];
        b.command = a.command.clone();
        let linux = |j: &Job| job_script(&server, j, 8, 30.0, 60.0, true);
        let script = linux(&a);
        assert!(script.contains("-p RuntimeDirectory=af-job-9748 -p RuntimeDirectoryMode=0700"), "{script}");
        assert!(script.contains("/af-job-9748/sccache.sock\"}"), "{script}");
        assert!(linux(&b).contains("/af-job-9749/sccache.sock\"}"));
        for j in [&a, &b] {
            let port = format!("SCCACHE_SERVER_PORT={}", 20_000 + j.id);
            assert!(job_script_mac(&server, j, 8, true).contains(&port));
            assert!(job_script_windows(&server, j, 8, 60.0).contains(&port));
            assert!(linux(j).contains("-E SCCACHE_IDLE_TIMEOUT=0 "), "a long compile keeps its server");
            assert!(linux(j).contains(r#"SCCACHE_DIR="$HOME"/agentflow/.sccache"#), "one cache for all");
        }
        assert!((20_000..30_000).contains(&sccache_port(1_234_567)), "below the ports systems hand out");
    }

    #[test]
    fn a_command_thats_too_long_says_so() {
        assert!(check_command(&["x".repeat(COMMAND_MAX)]).is_ok());
        let e = check_command(&["sh".into(), "-c".into(), "x".repeat(COMMAND_MAX)]).unwrap_err().to_string();
        assert!(e.contains("8004 bytes long") && e.contains("script in your checkout"), "{e}");
        assert!(check_command(&[]).unwrap_err().to_string().contains("give the command"));
    }

    /// A Mac's probe: CPU use as it says it (threads), memory from vm_stat, the builds' memory.
    #[test]
    fn a_macs_probe_is_read() {
        let text = "os Darwin\ncpu 3.25 1.5\nnproc 12\nmem MemTotal: 33554432 kB\nmem MemAvailable: 16777216 kB\nslice 0 2147483648\nmodel Apple M2 Pro\ndisk /dev/disk3s5 971350180 500000000 471350180 52% /System/Volumes/Data\n";
        let (p, _) = parse_probe(text, None, 1);
        assert!(p.system() == Os::Mac && p.model == "Apple M2 Pro", "{p:?}");
        assert_eq!((p.threads, p.busy, p.builds), (12.0, 3.25, 1.5), "no earlier probe needed");
        assert_eq!((p.mem_total_gb, p.mem_free_gb, p.mem_builds_gb), (32.0, 16.0, 2.0));
        assert!((p.disk_free_gb - 449.5).abs() < 0.1, "{}", p.disk_free_gb);
        let (linux, _) = parse_probe("os Linux\nnproc 8\n", None, 1);
        assert!(linux.system() == Os::Linux && linux.threads == 8.0);
    }

    /// A Mac's job (D-326): its shell leads a process group of its own and writes it down; the
    /// scheduler pauses, resumes and stops the whole group by it, and asks whether the builder
    /// still streams it. Everything but the sandbox runs on Linux too, so it's run for real here;
    /// the CI job on macOS runs it there, with the sandbox (`macos_*` tests).
    #[test]
    fn a_macs_job_runs_in_a_process_group_that_pauses_and_stops() {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let server = BuildServer { name: "mac".into(), root: "agentflow".into(), ..Default::default() };
        std::fs::create_dir_all(h.join("agentflow/p/work")).unwrap();
        let start = |id: i64, command: &str| {
            let mut job = test_job(id, 1);
            job.command = vec!["sh".into(), "-c".into(), command.into()];
            let mut c = std::process::Command::new("sh");
            // As the builder starts every script on a Mac: a process group of its own.
            c.arg("-c").arg(job_script_mac(&server, &job, 2, false)).env("HOME", h).process_group(0);
            c.stdout(std::process::Stdio::piped()).spawn().unwrap()
        };
        let run = |script: String| {
            let o = std::process::Command::new("sh").arg("-c").arg(script).env("HOME", h).output().unwrap();
            (o.status.success(), String::from_utf8_lossy(&o.stdout).trim().to_owned())
        };
        let state = |pid: u32| run(format!("ps -o stat= -p {pid}")).1;
        let pids = h.join(".local/state/agentflow-builder/jobs");

        // The command's exit code is the job's; its pid file goes with it.
        let mut quick = start(3, "echo \"$CARGO_BUILD_JOBS $CARGO_TARGET_DIR\"; exit 3");
        let out = std::io::read_to_string(quick.stdout.take().unwrap()).unwrap();
        assert_eq!(quick.wait().unwrap().code(), Some(3));
        assert_eq!(out.trim(), format!("2 {}/agentflow/p/target", h.display()));
        assert!(!pids.join("af-job-3.pid").exists());

        let mut job = start(7, "echo started; sleep 60 & wait");
        let mut lines = std::io::BufReader::new(job.stdout.take().unwrap()).lines();
        assert_eq!(lines.next().unwrap().unwrap(), "started");
        let pid = job.id();
        // The builder waits for its scripts, so a stopped job's shell is reaped at once.
        let reaper = std::thread::spawn(move || job.wait());
        let written = std::fs::read_to_string(pids.join("af-job-7.pid")).unwrap();
        assert_eq!(written.trim(), pid.to_string(), "the job's shell leads its group");
        assert_eq!(run(Reconnected::script(7, Os::Mac)).1, "streaming", "its builder (this test) still has it");

        let pause = |on: bool| run(freeze_script(7, on, Os::Mac));
        assert!(pause(true).0);
        assert!(state(pid).starts_with('T'), "paused: {}", state(pid));
        assert!(pause(false).0);
        assert!(!state(pid).starts_with('T'), "running again: {}", state(pid));

        let (stopped, _) = run(stop_script(7, Os::Mac));
        assert!(stopped, "stop says it's over");
        assert!(reaper.join().unwrap().is_ok());
        assert!(!pids.join("af-job-7.pid").exists(), "its pid file is gone");
        assert_eq!(run(Reconnected::script(7, Os::Mac)).1, "gone");
        assert!(run(stop_script(7, Os::Mac)).0, "stopping an ended job succeeds");
    }

    /// On a Mac (the CI job on macOS): the probe reads this machine.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_probe_reads_this_mac() {
        let run = || {
            String::from_utf8_lossy(&std::process::Command::new("sh").arg("-c").arg(PROBE).output().unwrap().stdout)
                .into_owned()
        };
        let text = run();
        let (p, c) = parse_probe(&text, None, 1_000);
        assert!(p.system() == Os::Mac && p.threads >= 1.0 && !p.model.is_empty(), "{text}");
        assert!(p.mem_total_gb > 1.0 && p.mem_free_gb > 0.0 && p.mem_free_gb < p.mem_total_gb, "{text}");
        assert!(p.mem_builds_gb > 0.0 && p.disk_total_gb > 1.0 && p.disk_free_gb > 0.0, "{text}");
        assert!(p.busy >= 0.0 && p.busy <= p.threads && p.builds <= p.busy, "{text}");
        let (again, _) = parse_probe(&run(), Some(c), 6_000);
        assert!(again.system() == Os::Mac && again.busy <= again.threads);
    }

    /// On a Mac (the CI job on macOS): the check finds the sandbox hides the builder's token, and
    /// a job in it can't read the token or write the pid files, but works in its folder.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_a_job_cant_read_the_builders_token() {
        use std::os::unix::process::CommandExt;
        let home = tempfile::tempdir().unwrap();
        // Under /var, which is /private/var: the profile must resolve it.
        let h = home.path();
        std::fs::create_dir_all(h.join(".config/agentflow")).unwrap();
        std::fs::create_dir_all(h.join("agentflow/p/work")).unwrap();
        let token = h.join(".config/agentflow/builder.token");
        std::fs::write(&token, "af_bld_secret\n").unwrap();
        let guard = std::process::Command::new("sh")
            .arg("-c")
            .arg(guard_script(7, Os::Mac))
            .env("HOME", h)
            .env("AGENTFLOW_BUILDER_TOKEN_FILE", &token)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&guard.stdout);
        assert_eq!(Guard::from_answer(&said), Some(Guard::Hidden), "{said}");

        let server = BuildServer { name: "mac".into(), root: "agentflow".into(), ..Default::default() };
        let mut job = test_job(7, 1);
        let try_all = r#"cat "$HOME/.config/agentflow/builder.token" || echo no-token
echo x > "$HOME/.local/state/agentflow-builder/jobs/af-job-7.pid" || echo no-pid-write
launchctl list >/dev/null 2>&1 || echo no-launchctl
/usr/bin/sandbox-exec -p "(version 1)(allow default)" /usr/bin/true 2>/dev/null && echo nested-sandbox-ok || echo nested-sandbox-fails
echo built > out.txt && cat out.txt"#;
        job.command = vec!["sh".into(), "-c".into(), try_all.into()];
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(job_script_mac(&server, &job, 2, true))
            .env("HOME", h)
            .env("AGENTFLOW_BUILDER_TOKEN_FILE", &token)
            .process_group(0)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        // What the docs say of a job's own sandbox (Swift packages, Bazel), in the CI's log.
        println!("{text}");
        assert!(out.status.success(), "{text}");
        assert!(!text.contains("af_bld_secret") && text.contains("no-token"), "{text}");
        assert!(text.contains("no-pid-write") && text.contains("no-launchctl") && text.contains("built"), "{text}");
    }

    /// A Mac's job script: programs by full path, the job's PATH only for the job, the sandbox
    /// where the check found it works, and no systemd.
    #[test]
    fn a_macs_job_script_hides_the_token_in_a_sandbox() {
        let server = BuildServer { name: "mac".into(), root: "agentflow".into(), ..Default::default() };
        let mut job = test_job(7, 1);
        job.command = vec!["cargo".into(), "test".into()];
        let script = job_script_mac(&server, &job, 8, true);
        assert!(!script.contains("systemd"), "{script}");
        for want in [
            r#"(deny file-read* file-write* (subpath \"$C\") (literal \"$T\"))"#,
            r#"(subpath \"$H/Library/LaunchAgents\")"#,
            r#"[ -n "$S" ] && set -- /usr/bin/sandbox-exec -p "$S" "$@""#,
            r#"/usr/bin/nice -n 10 "$@" /bin/sh -c 'exec 2>&1; cargo test'"#,
            r#"set -- /usr/bin/env PATH="$J" "#,
        ] {
            assert!(script.contains(want), "{want} is missing:\n{script}");
        }
        assert!(!script.contains("export PATH"), "{script}");
        let open = job_script_mac(&server, &job, 8, false);
        assert!(open.contains("\nS=\n") && !open.contains("(version 1)"), "{open}");
    }

    /// A Windows builder's scripts: what the job runs goes to the builder program in Base64, which
    /// Git's sh leaves alone, and nothing asks for systemd.
    #[test]
    fn a_windows_jobs_script() {
        use base64::Engine;
        let server = BuildServer { name: "win".into(), root: "agentflow".into(), ..Default::default() };
        let mut job = test_job(7, 1);
        job.command = vec!["cmd".into(), "/c".into(), "echo a;b".into()];
        let script = job_script_windows(&server, &job, 4, 10.0);
        let last = script.trim_end().lines().last().unwrap();
        let sent = last.strip_prefix(r#"exec "$AGENTFLOW_BUILDER" job run 7 --memory 10 "#).expect(last);
        let sent = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(sent).unwrap();
        assert_eq!(String::from_utf8(sent).unwrap(), "exec 2>&1; cmd /c 'echo a;b'");
        let all = [
            script,
            freeze_script(7, true, Os::Windows),
            stop_script(7, Os::Windows),
            guard_script(7, Os::Windows),
            Reconnected::script(7, Os::Windows),
        ];
        assert!(!all.concat().contains("systemctl"), "{all:?}");
        let (p, _) = parse_probe("os Windows\nnproc 4\n", None, 1);
        assert_eq!(p.system(), Os::Windows);
    }

    /// Review of #198, items 1a and 4: the check before a job, run as the builder runs it, with a
    /// stand-in for `systemd-run`.
    #[test]
    fn the_check_before_a_job_sees_drop_ins_and_a_token_it_cant_find() {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(Guard::from_answer("hidden\n"), Some(Guard::Hidden));
        assert_eq!(Guard::from_answer("open no user namespaces\n"), Some(Guard::Open("no user namespaces".into())));
        assert_eq!(Guard::from_answer("dropin /h/x y.conf"), Some(Guard::DropIn("/h/x y.conf".into())));
        assert_eq!(Guard::from_answer(""), None);
        assert_eq!(Guard::from_answer("hidden away"), None);

        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let bin = h.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // A unit that can't read anything: it says so with the check's name.
        let run = bin.join("systemd-run");
        std::fs::write(&run, "#!/bin/sh\necho \"$*\" >> \"$HOME/units\"\nexit 0\n").unwrap();
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let ask = |token_file: Option<&std::path::Path>| {
            let mut c = std::process::Command::new("sh");
            c.arg("-c")
                .arg(guard_script(7, Os::Linux))
                .env("HOME", h)
                .env("PATH", &path)
                .env("XDG_RUNTIME_DIR", h.join("run"));
            match token_file {
                Some(t) => c.env("AGENTFLOW_BUILDER_TOKEN_FILE", t),
                None => c.env_remove("AGENTFLOW_BUILDER_TOKEN_FILE"),
            };
            Guard::from_answer(&String::from_utf8_lossy(&c.output().unwrap().stdout))
        };
        // An older builder with its token somewhere it doesn't name: not taken for hidden.
        assert!(matches!(ask(None), Some(Guard::Open(why)) if why.contains("update agentflow-builder")));
        let token = h.join("elsewhere.token");
        std::fs::write(&token, "secret").unwrap();
        assert_eq!(ask(Some(&token)), Some(Guard::Hidden));
        let units = std::fs::read_to_string(h.join("units")).unwrap();
        assert!(units.contains("--unit=af-job-7-check ") && units.contains("InaccessiblePaths=-"), "{units}");
        // A drop-in for job units, for one job's, for the check's, or for every service.
        for dir in [
            ".config/systemd/user/af-job-.service.d",
            ".config/systemd/user/af-job-7.service.d",
            ".config/systemd/user/af-job-7-check.service.d",
            ".config/systemd/user/af-.service.d",
            ".config/systemd/user/service.d",
            ".config/systemd/user.control/af-job-.service.d",
            ".local/share/systemd/user/af-job-.service.d",
            "run/systemd/user/af-job-.service.d",
        ] {
            let d = h.join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("x.conf"), "[Service]\nInaccessiblePaths=\n").unwrap();
            let conf = d.join("x.conf").display().to_string();
            assert_eq!(ask(Some(&token)), Some(Guard::DropIn(conf)), "{dir}");
            std::fs::remove_dir_all(&d).unwrap();
        }
        // Another unit's drop-in is nobody's business.
        let other = h.join(".config/systemd/user/agentflow-builder.service.d");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("x.conf"), "[Service]\nNice=5\n").unwrap();
        assert_eq!(ask(Some(&token)), Some(Guard::Hidden));
    }

    /// 02-4: what the scheduler decided before it asked the builder doesn't undo a cancel since.
    /// T-166: a job that's over here but not yet stopped on its builder keeps its slot.
    #[tokio::test]
    async fn a_cancel_stands_and_a_job_to_stop_keeps_its_slot() {
        let db = crate::db::Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "p", "P", "t").await?;
            let server = BuildServer {
                name: "hq".into(),
                root: "agentflow".into(),
                keep_days: 14,
                slots: 1,
                ..Default::default()
            };
            add_daemon(c, &server).await?;
            let new = || NewJob {
                name: "Tests".into(),
                server: "hq".into(),
                project_id: p.id,
                actor: "p".into(),
                command: vec!["true".into()],
                setup: true,
                ..Default::default()
            };
            let first = create(c, &new()).await?;
            // Cancelled while the scheduler asked the builder: neither its new wait reason nor
            // "frozen" or "thawed" brings it back.
            q!("UPDATE remote_jobs SET state = 'cancelled', reason = 'cancelled by p' WHERE id = ?1", first)
                .exec(c)
                .await?;
            assert!(!move_state(c, first, "queued", "queued", "waiting for 4 free threads").await?);
            assert!(!move_state(c, first, "running", "paused", FROZEN_FOR_MEMORY).await?);
            assert!(!move_state(c, first, "paused", "running", "").await?);
            let j = get(c, first).await?.unwrap();
            assert_eq!((j.state.as_str(), j.reason.as_str()), ("cancelled", "cancelled by p"));
            let second = create(c, &new()).await?;
            assert!(move_state(c, second, "queued", "queued", "waiting for 4 free threads").await?);

            // Its unit couldn't be stopped: it holds the slot, so the project's next job waits.
            assert!(held(c, "hq", &[]).await?.is_empty());
            set_stop_pending(c, first, true).await?;
            assert_eq!(to_stop(c, "hq").await?, [first]);
            let busy = held(c, "hq", &[]).await?;
            assert_eq!(busy.iter().map(|j| j.id).collect::<Vec<_>>(), [first]);
            let live = ServerLive {
                probe: Probe {
                    online: true,
                    threads: 32.0,
                    mem_total_gb: 94.0,
                    mem_free_gb: 50.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let next = get(c, second).await?.unwrap();
            assert!(wait_reason(&server, &live, &next, &busy).unwrap().contains("this project"));
            // Stopped there: the slot is free.
            set_stop_pending(c, first, false).await?;
            assert_eq!(wait_reason(&server, &live, &next, &held(c, "hq", &[]).await?), None);
            // So does one whose task here is still at it (copying its files).
            assert_eq!(held(c, "hq", &[first]).await?.len(), 1);
            Ok(())
        })
        .await
        .unwrap();
    }

    /// 05-10: with a project's last work folder go the git objects its folders shared.
    #[test]
    fn cleanup_takes_a_projects_shared_git_folder_with_its_last_work_folder() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("agentflow");
        let used = |dir: &str, days_ago: u64| {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            let f = std::fs::File::create(root.join(dir).join(".used")).unwrap();
            f.set_modified(std::time::SystemTime::now() - Duration::from_secs(days_ago * 86400)).unwrap();
        };
        // "old" wasn't used for a month; "busy" was today; "wide" has only its second slot left;
        // "left" lost its folders in an earlier cleanup.
        used("old", 30);
        used("busy", 0);
        used("wide.1", 0);
        for g in [".git-old", ".git-busy", ".git-wide", ".git-left"] {
            std::fs::create_dir_all(root.join(g).join("objects")).unwrap();
        }
        let server = BuildServer { name: "hq".into(), root: "agentflow".into(), keep_days: 14, ..Default::default() };
        let out = std::process::Command::new("sh")
            .args(["-c", &cleanup_script(&server)])
            .env("HOME", home.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "old\n", "what it reports as deleted");
        let left = |d: &str| root.join(d).exists();
        assert!(!left("old") && !left(".git-old"), "the unused project's folders are gone");
        assert!(!left(".git-left"), "one left behind earlier goes too");
        assert!(left("busy") && left(".git-busy") && left("wide.1") && left(".git-wide"), "the others stay");
    }

    #[test]
    fn probes_split_cpu_and_memory_between_the_owner_and_builds() {
        let text = |stat: &str, slice: &str| {
            format!(
                "stat cpu {stat}\nnproc 32\nmem MemTotal:       96418660 kB\nmem MemAvailable:   49692564 kB\nslice {slice} 22548578304\nmodel  AMD Ryzen 9 9950X3D 16-Core Processor\ngpu NVIDIA GeForce RTX 5090, 4\ndisk /dev/mapper/x 3900000000 3270000000 630000000 84% /home\n"
            )
        };
        let (first, c) = parse_probe(&text("1000 0 1000 8000 0 0 0 0", "0"), None, 0);
        assert_eq!(first.busy, 0.0, "the first probe can't know yet");
        assert_eq!(first.model, "AMD Ryzen 9 9950X3D 16-Core Processor");
        // 10 s later: 50 % busy over all 32 threads, of which the builds took 100 s of CPU (10 threads).
        let (p, _) = parse_probe(&text("6000 0 1000 13000 0 0 0 0", "100000000"), Some(c), 10_000);
        assert!((p.busy - 16.0).abs() < 0.01, "{}", p.busy);
        assert!((p.builds - 10.0).abs() < 0.01, "{}", p.builds);
        assert!((p.yours() - 6.0).abs() < 0.01);
        assert!((p.free_threads() - 16.0).abs() < 0.01);
        assert!((p.mem_total_gb - 91.95).abs() < 0.1 && (p.mem_builds_gb - 21.0).abs() < 0.01);
        assert_eq!((p.gpu_name.as_str(), p.gpu_util), ("NVIDIA GeForce RTX 5090", 4.0));
        assert!(p.disk_free_gb > 600.0);
    }

    #[test]
    fn quoting_and_paths() {
        assert_eq!(sh_quote("cargo"), "cargo");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("$(rm -rf ~)"), "'$(rm -rf ~)'");
        assert!(check_fetch("target/release/app").is_ok());
        for bad in ["", "/etc/passwd", "../x", "a/../../b", "-rf", "a//b", "a b"] {
            assert!(check_fetch(bad).is_err(), "{bad:?}");
        }
        assert_eq!(line_severity("error[E0425]: cannot find value"), "error");
        assert_eq!(line_severity("warning: unused variable"), "warn");
        assert_eq!(line_severity("   Compiling foo v0.1.0"), "info");
    }

    #[test]
    fn a_job_waits_for_room_and_its_project() {
        let server = BuildServer { name: "hq".into(), ..Default::default() };
        let job = test_job;
        let mut live = ServerLive::default();
        assert!(wait_reason(&server, &live, &job(1, 1), &[]).unwrap().contains("offline"));
        live.probe = Probe {
            online: true,
            threads: 32.0,
            busy: 6.0,
            mem_total_gb: 94.0,
            mem_free_gb: 50.0,
            ..Default::default()
        };
        assert_eq!(wait_reason(&server, &live, &job(1, 1), &[]), None);
        assert!(wait_reason(&server, &live, &job(2, 1), &[job(1, 1)]).unwrap().contains("this project"));
        assert_eq!(wait_reason(&server, &live, &job(2, 2), &[job(1, 1)]), None, "another project fits too");
        live.probe.busy = 28.0;
        assert!(wait_reason(&server, &live, &job(2, 2), &[]).unwrap().contains("free threads"));
        live.probe.busy = 6.0;
        live.probe.mem_free_gb = 12.0;
        assert!(wait_reason(&server, &live, &job(2, 2), &[]).unwrap().contains("memory"));
        live.probe.mem_free_gb = 50.0;
        // With slots, several of one project run at once, each in a slot of its own.
        let wide = BuildServer { slots: 3, ..server.clone() };
        let mut first = job(1, 1);
        first.slot = 0;
        let mut second = job(2, 1);
        second.slot = 2;
        assert_eq!(wait_reason(&wide, &live, &job(3, 1), &[first.clone(), second.clone()]), None);
        assert_eq!(free_slot(&[first.clone(), second.clone()], &job(3, 1), 3), 1);
        let mut third = job(3, 1);
        third.slot = 1;
        assert!(wait_reason(&wide, &live, &job(4, 1), &[first, second, third]).unwrap().contains("at most 3"));
        assert_eq!(work_dir(&wide, "p", 0), "agentflow/p");
        assert_eq!(work_dir(&wide, "p", 2), "agentflow/p.2");
        live.paused = true;
        assert!(wait_reason(&server, &live, &job(2, 2), &[]).unwrap().contains("paused"));
    }
}
