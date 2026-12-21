//! `agentflow setup`: makes AgentFlow a system service running as its own user, so the agents
//! (another user) can't read its database, tokens or sessions. The owner, 2026-11-11, agreeing to:
//! the package decides the user, and one setup command configures the rest.
//!
//! Run once with sudo after installing (the deb and AUR packages bring the user, the units and
//! the binary; from a plain binary it writes those too). Again later to see what's set; it never
//! overwrites a config. `--dry-run` prints every step without doing it.
//!
//! On a Mac (D-328) the same command makes the same install with the Mac's own tools: the user
//! and its group with dscl, the server as a LaunchDaemon run as that user from boot, the helper as
//! a LaunchAgent of the agents' user, and its folders under /Library/AgentFlow (see `plan_mac`).
//! `agentflow launch-agent` is a Mac's single-user install: the server as a LaunchAgent of this
//! user's, as packaging/agentflow.service is on Linux.

use crate::q;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

const DATA: &str = "/var/lib/agentflow";
const SOCKET_DIR: &str = "/run/agentflow-hands";

/// A Mac's system install: AgentFlow's folder, with its data (the server user's home), the
/// helper's socket and the admin socket each in a folder of its own, since each has another
/// owner. A Mac has no /run that lasts (it empties /var/run at boot) and no tmpfiles.d.
const MAC_ROOT: &str = "/Library/AgentFlow";
const MAC_DATA: &str = "/Library/AgentFlow/data";
const MAC_HANDS: &str = "/Library/AgentFlow/hands";
const MAC_LOGS: &str = "/Library/Logs/AgentFlow";
/// The server's launchd job, a LaunchDaemon of the system install or a LaunchAgent of a user's.
pub const LABEL: &str = "ch.giosuel.agentflow";
/// The helper's, a LaunchAgent of the agents' user.
pub const HANDS_LABEL: &str = "ch.giosuel.agentflow-hands";
/// The PATH the server and the helper run with on a Mac: Homebrew's programs (git, gh, tmux)
/// and the system's; a user's own ~/.local/bin (flow, claude) goes first.
const MAC_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

const MAC_HANDS_SOCKET: &str = "/Library/AgentFlow/hands/hands.sock";
use crate::config::MAC_SYSTEM_ADMIN_SOCKET;

/// Where `agentflow hands` listens unless told otherwise.
pub const HANDS_SOCKET: &str =
    if cfg!(target_os = "macos") { MAC_HANDS_SOCKET } else { "/run/agentflow-hands/hands.sock" };
const UNIT: &str = include_str!("../packaging/system/agentflow.service");
const HANDS_UNIT: &str = include_str!("../packaging/system/agentflow-hands.service");
const SYSUSERS: &str = include_str!("../packaging/system/agentflow.sysusers");

#[derive(clap::Args, Debug)]
pub struct SetupArgs {
    /// The address people and agents use, e.g. https://flow.giosuel.io (behind your reverse proxy).
    #[arg(long)]
    pub public_url: String,
    /// Where the server listens; your reverse proxy forwards to it.
    #[arg(long, default_value = "127.0.0.1:8790")]
    pub listen: String,
    /// The Unix user the Claude agents run as (default: whoever ran sudo).
    #[arg(long)]
    pub agents_user: Option<String>,
    /// A single-user install's data folder to bring along (database, push keys, builds), e.g.
    /// /home/viber/.local/state/agentflow. Stop that instance first.
    #[arg(long)]
    pub import: Option<PathBuf>,
    /// Print the steps instead of doing them.
    #[arg(long)]
    pub dry_run: bool,
    /// Write the files below this folder and run nothing (tests).
    #[arg(long, hide = true)]
    pub root: Option<PathBuf>,
}

#[derive(Debug, PartialEq)]
enum Step {
    Write {
        path: PathBuf,
        text: String,
        mode: u32,
        why: String,
    },
    Run {
        argv: Vec<String>,
        why: String,
    },
    /// Loads a launchd job in place of one loaded before (`crate::launchd::load`).
    Launch {
        domain: String,
        label: String,
        plist: PathBuf,
        why: String,
    },
    Import {
        from: PathBuf,
    },
}

/// A user from /etc/passwd: (uid, home).
fn user(name: &str, passwd: &str) -> anyhow::Result<(u32, PathBuf)> {
    for line in passwd.lines() {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() >= 7 && f[0] == name {
            return Ok((f[2].parse()?, f[5].into()));
        }
    }
    bail!("no user {name:?} on this machine")
}

fn run(argv: &[&str], why: &str) -> Step {
    Step::Run { argv: argv.iter().map(|s| s.to_string()).collect(), why: why.into() }
}

/// The address to listen on, never a wildcard one, and a public URL that is one.
fn check_args(a: &SetupArgs) -> anyhow::Result<std::net::SocketAddr> {
    let listen: std::net::SocketAddr = a.listen.parse().context("--listen must be an address like 127.0.0.1:8790")?;
    if listen.ip().is_unspecified() {
        bail!("--listen {listen} would be reachable from everywhere; use 127.0.0.1 behind your reverse proxy");
    }
    if !(a.public_url.starts_with("https://") || a.public_url.starts_with("http://")) {
        bail!("--public-url must start with https:// (or http:// on a private network)");
    }
    Ok(listen)
}

fn plan(
    a: &SetupArgs,
    agents: &str,
    agents_home: &Path,
    bin: &Path,
    exists: &dyn Fn(&str) -> bool,
) -> anyhow::Result<Vec<Step>> {
    let listen = check_args(a)?;
    let mut steps = Vec::new();
    if !exists("/usr/lib/sysusers.d/agentflow.conf") {
        steps.push(Step::Write {
            path: "/etc/sysusers.d/agentflow.conf".into(),
            text: SYSUSERS.into(),
            mode: 0o644,
            why: "AgentFlow's own user".into(),
        });
    }
    steps.push(run(&["systemd-sysusers"], "create the user agentflow"));
    if exists("/etc/agentflow/config.toml") {
        eprintln!("/etc/agentflow/config.toml exists: kept as it is.");
    } else {
        steps.push(Step::Write {
            path: "/etc/agentflow/config.toml".into(),
            text: format!(
                "# Written by `agentflow setup`. AgentFlow runs as the user agentflow, the agents as {agents};\n\
                 # `~/` in paths is the agents' home. Readable by all: it holds no secrets.\n\
                 listen = \"{listen}\"\npublic_url = \"{url}\"\ndata_dir = \"{DATA}\"\n\
                 agents_home = \"{home}\"\nhands_socket = \"{SOCKET_DIR}/hands.sock\"\n",
                url = a.public_url.trim_end_matches('/'),
                home = agents_home.display(),
            ),
            mode: 0o644,
            why: "the server's settings".into(),
        });
    }
    // The helper (the agents' user) makes its socket here; the setgid bit gives the socket the
    // group agentflow, so the server can connect and no one else can.
    steps.push(Step::Write {
        path: "/etc/tmpfiles.d/agentflow-hands.conf".into(),
        text: format!("d {SOCKET_DIR} 2750 {agents} agentflow -\n"),
        mode: 0o644,
        why: "the helper's socket folder, at every boot".into(),
    });
    steps.push(run(&["systemd-tmpfiles", "--create", "/etc/tmpfiles.d/agentflow-hands.conf"], "make it now"));
    let bin = bin.display().to_string();
    if !exists("/usr/lib/systemd/system/agentflow.service") {
        steps.push(Step::Write {
            path: "/etc/systemd/system/agentflow.service".into(),
            text: UNIT.replace("@BIN@", &bin),
            mode: 0o644,
            why: "the server's service".into(),
        });
    }
    if !exists("/usr/lib/systemd/user/agentflow-hands.service") {
        steps.push(Step::Write {
            path: "/etc/systemd/user/agentflow-hands.service".into(),
            text: HANDS_UNIT.replace("@BIN@", &bin),
            mode: 0o644,
            why: "the helper's service, for the agents' user".into(),
        });
    }
    if let Some(from) = &a.import {
        if exists(&format!("{DATA}/flow.db")) {
            bail!("{DATA}/flow.db exists already; not importing over it");
        }
        steps.push(run(&["install", "-d", "-m", "700", "-o", "agentflow", "-g", "agentflow", DATA], "its data folder"));
        steps.push(Step::Import { from: from.clone() });
        steps.push(run(&["chown", "-R", "agentflow:agentflow", DATA], "the imported data is AgentFlow's"));
    }
    steps.push(run(&["systemctl", "daemon-reload"], "load the units"));
    steps.push(run(&["loginctl", "enable-linger", agents], "the helper runs without a login session"));
    steps.push(run(&["systemctl", "enable", "--now", "agentflow"], "start the server"));
    Ok(steps)
}

/// What a Mac knows of AgentFlow's user and group: whether they exist, and the ids they have or
/// get (free ones from 401 to 499, hidden from the login window, as the builder's user).
#[derive(Debug, Clone, Copy, PartialEq)]
struct MacIds {
    user: Option<u32>,
    group: Option<u32>,
    free_uid: u32,
    free_gid: u32,
}

impl MacIds {
    /// From `dscl . -list /Users UniqueID` and `dscl . -list /Groups PrimaryGroupID`.
    fn from_listings(users: &str, groups: &str) -> anyhow::Result<Self> {
        let find = |listing: &str| {
            listing.lines().find_map(|l| {
                let mut f = l.split_whitespace();
                (f.next() == Some("agentflow")).then(|| f.last()?.parse().ok()).flatten()
            })
        };
        let free = |listing: &str| crate::builder_cmd::free_mac_uid(listing).context("no free id from 401 to 499");
        Ok(MacIds { user: find(users), group: find(groups), free_uid: free(users)?, free_gid: free(groups)? })
    }

    /// This Mac's, from dscl.
    fn here() -> anyhow::Result<Self> {
        let list = |what: &str, key: &str| -> anyhow::Result<String> {
            let out = std::process::Command::new("dscl").args([".", "-list", what, key]).output()?;
            if !out.status.success() {
                bail!("dscl . -list {what} {key} failed");
            }
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        };
        Self::from_listings(&list("/Users", "UniqueID")?, &list("/Groups", "PrimaryGroupID")?)
    }
}

/// A Mac's system install, the same as `plan`'s with launchd and dscl: the user `agentflow` and
/// its group (hidden, no password; a shell for the consultant's tmux session), its config,
/// AgentFlow's folders, the server as a LaunchDaemon run as that user from boot, and the helper
/// as a LaunchAgent of the agents' user, which runs while they're logged in: a LaunchDaemon
/// couldn't reach their login keychain, where gh keeps its login.
fn plan_mac(
    a: &SetupArgs,
    agents: &str,
    agents_home: &Path,
    bin: &Path,
    exists: &dyn Fn(&str) -> bool,
    ids: MacIds,
) -> anyhow::Result<Vec<Step>> {
    let listen = check_args(a)?;
    let mut steps = Vec::new();
    let dscl = |path: &str, key: &str, value: &str, why: &str| run(&["dscl", ".", "-create", path, key, value], why);
    let gid = match ids.group {
        Some(gid) => gid,
        None => {
            steps.push(run(&["dscl", ".", "-create", "/Groups/agentflow"], "AgentFlow's own group"));
            steps.push(dscl("/Groups/agentflow", "PrimaryGroupID", &ids.free_gid.to_string(), "its id"));
            steps.push(dscl("/Groups/agentflow", "RealName", "AgentFlow server", "its name"));
            steps.push(dscl("/Groups/agentflow", "Password", "*", "no password"));
            ids.free_gid
        }
    };
    if ids.user.is_none() {
        let uid = ids.free_uid.to_string();
        let gid = gid.to_string();
        steps.push(run(&["dscl", ".", "-create", "/Users/agentflow"], "AgentFlow's own user"));
        for (key, value, why) in [
            ("UniqueID", uid.as_str(), "its id"),
            ("PrimaryGroupID", gid.as_str(), "in its group"),
            ("UserShell", "/bin/bash", "a shell for the consultant's tmux session"),
            ("RealName", "AgentFlow server", "its name"),
            ("NFSHomeDirectory", MAC_DATA, "its home: AgentFlow's data"),
            ("Password", "*", "no password: nobody logs in as it"),
            ("IsHidden", "1", "not at the login window"),
        ] {
            steps.push(dscl("/Users/agentflow", key, value, why));
        }
    }
    if exists("/etc/agentflow/config.toml") {
        eprintln!("/etc/agentflow/config.toml exists: kept as it is.");
    } else {
        steps.push(Step::Write {
            path: "/etc/agentflow/config.toml".into(),
            text: format!(
                "# Written by `agentflow setup`. AgentFlow runs as the user agentflow, the agents as {agents};\n\
                 # `~/` in paths is the agents' home. Readable by all: it holds no secrets.\n\
                 listen = \"{listen}\"\npublic_url = \"{url}\"\ndata_dir = \"{MAC_DATA}\"\n\
                 agents_home = \"{home}\"\nhands_socket = \"{MAC_HANDS_SOCKET}\"\nadmin_socket = \"{MAC_SYSTEM_ADMIN_SOCKET}\"\n",
                url = a.public_url.trim_end_matches('/'),
                home = agents_home.display(),
            ),
            mode: 0o644,
            why: "the server's settings".into(),
        });
    }
    let admin_dir = Path::new(MAC_SYSTEM_ADMIN_SOCKET).parent().unwrap_or(Path::new(MAC_ROOT));
    let admin_dir = admin_dir.to_string_lossy();
    steps.push(run(&["install", "-d", "-o", "root", "-g", "wheel", "-m", "755", MAC_ROOT], "AgentFlow's folder"));
    steps.push(run(
        &["install", "-d", "-o", "agentflow", "-g", "agentflow", "-m", "700", MAC_DATA, &admin_dir, MAC_LOGS],
        "its data, its admin socket and its log, AgentFlow's alone",
    ));
    // A Mac gives a new file its folder's group: the helper's socket is the group agentflow's,
    // so the server can connect and no one else can (Linux's setgid folder).
    steps.push(run(
        &["install", "-d", "-o", agents, "-g", "agentflow", "-m", "750", MAC_HANDS],
        "the helper's socket folder",
    ));
    if let Some(from) = &a.import {
        if exists(&format!("{MAC_DATA}/flow.db")) {
            bail!("{MAC_DATA}/flow.db exists already; not importing over it");
        }
        steps.push(Step::Import { from: from.clone() });
        steps.push(run(&["chown", "-R", "agentflow:agentflow", MAC_DATA], "the imported data is AgentFlow's"));
    }
    let bin = bin.display().to_string();
    let daemon = format!("/Library/LaunchDaemons/{LABEL}.plist");
    steps.push(Step::Write {
        path: daemon.clone().into(),
        text: server_daemon(&bin),
        mode: 0o644,
        why: "the server's service".into(),
    });
    let agents_dir = agents_home.join("Library/LaunchAgents");
    let agent = agents_dir.join(format!("{HANDS_LABEL}.plist"));
    // Their own folders, made theirs when they're missing (and left as they are otherwise).
    for dir in [agents_home.join("Library/Logs"), agents_dir.clone()] {
        let dir = dir.to_string_lossy();
        if !exists(&dir) {
            steps.push(run(&["install", "-d", "-o", agents, "-g", "staff", "-m", "755", &dir], "a folder of theirs"));
        }
    }
    steps.push(Step::Write {
        path: agent.clone(),
        text: hands_agent(&bin, agents_home),
        mode: 0o644,
        why: "the helper's service, for the agents' user".into(),
    });
    steps.push(run(&["chown", agents, &agent.to_string_lossy()], "theirs"));
    steps.push(Step::Launch {
        domain: "system".into(),
        label: LABEL.into(),
        plist: daemon.into(),
        why: "start the server, in place of one running".into(),
    });
    Ok(steps)
}

/// The system install's server on a Mac: run as agentflow from boot, its log readable by it
/// (and root) only, since its first start prints a setup link there.
fn server_daemon(bin: &str) -> String {
    crate::launchd::Job {
        label: LABEL,
        about: "AgentFlow's server (written by agentflow setup)",
        args: vec![bin.into(), "--config".into(), "/etc/agentflow/config.toml".into(), "serve".into()],
        user: Some(("agentflow", "agentflow")),
        home: Path::new(MAC_DATA),
        env: vec![("PATH", MAC_PATH.into()), ("RUST_LOG", "agentflow=info,warn".into())],
        log: Path::new(MAC_LOGS).join("agentflow.log"),
        umask: Some(0o077),
    }
    .plist()
}

/// The helper on a Mac: a LaunchAgent of the agents' user.
fn hands_agent(bin: &str, home: &Path) -> String {
    crate::launchd::Job {
        label: HANDS_LABEL,
        about: "AgentFlow's hands: jobs run as you for the AgentFlow server (written by agentflow setup)",
        args: vec![bin.into(), "hands".into(), "--socket".into(), MAC_HANDS_SOCKET.into()],
        user: None,
        home,
        env: vec![("PATH", format!("{}/.local/bin:{MAC_PATH}", home.display()))],
        log: home.join("Library/Logs/agentflow-hands.log"),
        umask: None,
    }
    .plist()
}

/// A Mac's single-user server: a LaunchAgent of this user's running this program, its data where
/// the config says (by default ~/.local/state/agentflow), its log in ~/Library/Logs.
fn user_agent(bin: &str, home: &Path) -> String {
    crate::launchd::Job {
        label: LABEL,
        about: "AgentFlow's server for this user (written by agentflow launch-agent)",
        args: vec![bin.into(), "serve".into()],
        user: None,
        home,
        env: vec![
            ("PATH", format!("{}/.local/bin:{MAC_PATH}", home.display())),
            ("RUST_LOG", "agentflow=info,warn".into()),
        ],
        log: home.join("Library/Logs/agentflow.log"),
        umask: Some(0o077),
    }
    .plist()
}

#[derive(clap::Args, Debug)]
pub struct LaunchAgentArgs {
    /// Stop it and remove its file instead.
    #[arg(long)]
    pub remove: bool,
}

/// `agentflow launch-agent`: on a Mac, runs this program as the server of this user, as a
/// LaunchAgent that starts at their login and comes back when it ends (scripts/install.sh runs it
/// after installing). Again, it takes the program anew; `--remove` stops it.
pub fn launch_agent(a: LaunchAgentArgs) -> anyhow::Result<()> {
    if !cfg!(target_os = "macos") {
        bail!(
            "launch-agent is for a Mac; on Linux, scripts/install.sh installs the systemd user service (packaging/agentflow.service)"
        );
    }
    let home = PathBuf::from(std::env::var_os("HOME").context("no HOME")?);
    let plist = home.join("Library/LaunchAgents").join(format!("{LABEL}.plist"));
    let domains = crate::launchd::user_domains(rustix::process::getuid().as_raw());
    if a.remove {
        let was = crate::launchd::unload(&domains, LABEL);
        let _ = std::fs::remove_file(&plist);
        println!(
            "{}",
            if was { "AgentFlow's server is stopped and removed." } else { "It wasn't running; its file is removed." }
        );
        return Ok(());
    }
    let bin = std::env::current_exe()?;
    std::fs::create_dir_all(home.join("Library/Logs"))?;
    std::fs::create_dir_all(plist.parent().context("no folder")?)?;
    std::fs::write(&plist, user_agent(&bin.display().to_string(), &home))?;
    let domain = crate::launchd::load(&domains, LABEL, &plist)?;
    println!(
        "AgentFlow's server runs as {domain}/{LABEL}: {}\nIts log: ~/Library/Logs/agentflow.log. Stop it with agentflow launch-agent --remove.",
        bin.display()
    );
    Ok(())
}

/// The agents' home on a Mac, from its directory service.
#[cfg(target_os = "macos")]
fn agents_home_mac(agents: &str) -> anyhow::Result<PathBuf> {
    crate::macos::user(agents).map(|u| u.1).with_context(|| format!("no user {agents:?} on this machine"))
}

#[cfg(not(target_os = "macos"))]
fn agents_home_mac(_: &str) -> anyhow::Result<PathBuf> {
    bail!("not a Mac")
}

/// The service runs this binary as agentflow: anyone who can replace it becomes AgentFlow. So it
/// (and its folder) must belong to root and be writable by no one else, e.g. /usr/local/bin.
fn check_binary(bin: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    for p in [bin, bin.parent().unwrap_or(Path::new("/"))] {
        let m = std::fs::metadata(p)?;
        if m.uid() != 0 || m.mode() & 0o022 != 0 {
            bail!(
                "{} can be changed by someone other than root, and the service would run it. Install it first:\n  sudo install -m 755 {} /usr/local/bin/agentflow\nthen run /usr/local/bin/agentflow setup …",
                p.display(),
                bin.display()
            );
        }
    }
    Ok(())
}

/// Copies a single-user data folder: the database as a consistent copy, everything else as is.
/// A file with several names (each backup's `files-<date>/` is hard links to the notes and
/// screenshots) is copied once and linked again, as `rsync -aH` does: 50 backups would otherwise
/// become 50 full copies on the disk.
fn import(from: &Path, to: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let db = from.join("flow.db");
    if !db.exists() {
        bail!("{} has no flow.db", from.display());
    }
    std::fs::create_dir_all(to)?;
    let into = to.join("flow.db").to_string_lossy().into_owned();
    crate::db::blocking(async move {
        let mut src = crate::db::connect(&db.as_path().into(), false).await?;
        q!("VACUUM INTO ?1", into).exec(&mut src).await?;
        anyhow::Ok(())
    })?;
    /// (device, inode) of a file with several names → its first copy.
    type Linked = std::collections::HashMap<(u64, u64), PathBuf>;
    fn copy(from: &Path, to: &Path, linked: &mut Linked) -> anyhow::Result<()> {
        for e in std::fs::read_dir(from)? {
            let e = e?;
            let name = e.file_name();
            if name.to_string_lossy().starts_with("flow.db") {
                continue;
            }
            let t = e.file_type()?;
            let dst = to.join(&name);
            if t.is_dir() {
                std::fs::create_dir_all(&dst)?;
                copy(&e.path(), &dst, linked)?;
            } else if t.is_file() {
                let m = e.metadata()?;
                let key = (m.dev(), m.ino());
                if m.nlink() > 1 {
                    if let Some(first) = linked.get(&key)
                        && std::fs::hard_link(first, &dst).is_ok()
                    {
                        continue;
                    }
                    linked.insert(key, dst.clone());
                }
                std::fs::copy(e.path(), &dst)?;
            }
        }
        Ok(())
    }
    copy(from, to, &mut Linked::new())
}

pub fn setup(a: SetupArgs) -> anyhow::Result<()> {
    let root = a.root.clone();
    let under = |p: &str| match &root {
        Some(r) => r.join(p.trim_start_matches('/')),
        None => PathBuf::from(p),
    };
    if root.is_none() && !a.dry_run && !rustix::process::geteuid().is_root() {
        bail!("setup changes the system; run it with sudo (or add --dry-run to see the steps)");
    }
    let agents = match a.agents_user.clone().or_else(|| std::env::var("SUDO_USER").ok()) {
        Some(u) if u != "root" => u,
        _ => bail!("which user do the agents run as? Give --agents-user"),
    };
    let mac = cfg!(target_os = "macos");
    let agents_home = match (mac, &root) {
        (true, None) => agents_home_mac(&agents)?,
        _ => {
            let passwd = std::fs::read_to_string(under("/etc/passwd")).unwrap_or_default();
            let passwd = if passwd.is_empty() { std::fs::read_to_string("/etc/passwd")? } else { passwd };
            user(&agents, &passwd)?.1
        }
    };
    if root.is_none() && !a.dry_run && std::net::TcpListener::bind(&a.listen).is_err() {
        let stop = if mac { "agentflow launch-agent --remove" } else { "systemctl --user disable --now agentflow" };
        bail!(
            "something listens on {} already (the single-user AgentFlow?). Stop it first, as {agents}: {stop}",
            a.listen
        );
    }
    let bin = std::env::current_exe()?;
    if root.is_none() && (mac || !under("/usr/lib/systemd/system/agentflow.service").exists()) {
        check_binary(&bin)?;
    }
    let exists = |p: &str| under(p).exists();
    let steps = if mac {
        let ids = if root.is_some() { MacIds::from_listings("", "")? } else { MacIds::here()? };
        plan_mac(&a, &agents, &agents_home, &bin, &exists, ids)?
    } else {
        plan(&a, &agents, &agents_home, &bin, &exists)?
    };
    for step in &steps {
        match step {
            Step::Write { path, text, mode, why } => {
                println!("write {} ({why})", path.display());
                if a.dry_run {
                    continue;
                }
                use std::os::unix::fs::PermissionsExt;
                let path = under(&path.to_string_lossy());
                std::fs::create_dir_all(path.parent().context("no folder")?)?;
                std::fs::write(&path, text)?;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(*mode))?;
            }
            Step::Run { argv, why } => {
                println!("run   {} ({why})", argv.join(" "));
                if a.dry_run || root.is_some() {
                    continue;
                }
                let ok = std::process::Command::new(&argv[0]).args(&argv[1..]).status()?.success();
                if !ok {
                    bail!("{} failed; fix that and run setup again", argv.join(" "));
                }
            }
            Step::Launch { domain, label, plist, why } => {
                for argv in crate::launchd::reload(domain, label, plist) {
                    println!("run   {} ({why})", argv.join(" "));
                }
                if a.dry_run || root.is_some() {
                    continue;
                }
                crate::launchd::load(std::slice::from_ref(domain), label, plist)?;
            }
            Step::Import { from } => {
                let data = if mac { MAC_DATA } else { DATA };
                println!("copy  {} → {data} (the database as a consistent copy)", from.display());
                if !a.dry_run {
                    import(from, &under(data))?;
                }
            }
        }
    }
    if mac {
        println!(
            "\nNow, as {agents}, start the helper (it runs while {agents} is logged in):\n  \
             launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/{HANDS_LABEL}.plist\n\
             Then make the admin account and its passkey with the link it prints (valid 15 minutes):\n  \
             sudo flow server setup\nThe server's log: {MAC_LOGS}/agentflow.log"
        );
        return Ok(());
    }
    println!(
        "\nNow, as {agents} (fish works too):\n  systemctl --user daemon-reload; systemctl --user enable --now agentflow-hands\n\
         Then make the admin account and its passkey with the link it prints (valid 15 minutes):\n  sudo flow server setup"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(root: &Path) -> SetupArgs {
        SetupArgs {
            public_url: "https://flow.example.org/".into(),
            listen: "127.0.0.1:8790".into(),
            agents_user: Some("viber".into()),
            import: None,
            dry_run: false,
            root: Some(root.to_owned()),
        }
    }

    /// Linux's install (a Mac's: `macos_setup_writes_the_files`).
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn writes_the_system_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("etc")).unwrap();
        std::fs::write(
            root.path().join("etc/passwd"),
            "root:x:0:0::/root:/bin/sh\nviber:x:1000:1000::/home/viber:/usr/bin/fish\n",
        )
        .unwrap();
        setup(args(root.path())).unwrap();
        let read = |p: &str| std::fs::read_to_string(root.path().join(p)).unwrap();
        let config: crate::config::Config = toml::from_str(&read("etc/agentflow/config.toml")).unwrap();
        assert_eq!(config.public_url, "https://flow.example.org");
        assert_eq!((config.agents_home.as_str(), config.data_dir.as_str()), ("/home/viber", DATA));
        assert_eq!(config.hands_socket, "/run/agentflow-hands/hands.sock");
        assert_eq!(read("etc/tmpfiles.d/agentflow-hands.conf"), "d /run/agentflow-hands 2750 viber agentflow -\n");
        let unit = read("etc/systemd/system/agentflow.service");
        assert!(unit.contains("User=agentflow") && unit.contains("ProtectHome=yes") && !unit.contains("@BIN@"));
        assert!(read("etc/systemd/user/agentflow-hands.service").contains(" hands"));
        // A shell for the consultant's tmux session: sysusers gives nologin when the line has none.
        let user = read("etc/sysusers.d/agentflow.conf");
        assert!(user.lines().any(|l| l.starts_with("u agentflow ") && l.ends_with(" /bin/bash")), "{user}");
        // A second run keeps the config.
        std::fs::write(root.path().join("etc/agentflow/config.toml"), "listen = \"127.0.0.1:9\"\n").unwrap();
        setup(args(root.path())).unwrap();
        assert_eq!(read("etc/agentflow/config.toml"), "listen = \"127.0.0.1:9\"\n");
    }

    #[test]
    fn refuses_a_public_listen_and_unknown_users() {
        let root = tempfile::tempdir().unwrap();
        let mut a = args(root.path());
        a.listen = "0.0.0.0:8790".into();
        assert!(plan(&a, "viber", Path::new("/home/viber"), Path::new("/usr/bin/agentflow"), &|_| false).is_err());
        assert!(user("nobody-here", "viber:x:1000:1000::/home/viber:/bin/sh\n").is_err());
    }

    fn mac_steps(ids: MacIds, exists: &dyn Fn(&str) -> bool) -> Vec<Step> {
        let a = args(Path::new("/"));
        plan_mac(&a, "viber", Path::new("/Users/viber"), Path::new("/usr/local/bin/agentflow"), exists, ids).unwrap()
    }

    fn argv(step: &Step) -> String {
        match step {
            Step::Run { argv, .. } => argv.join(" "),
            Step::Launch { domain, label, plist, .. } => {
                crate::launchd::reload(domain, label, plist).map(|a| a.join(" ")).join(" && ")
            }
            Step::Write { path, .. } => format!("write {}", path.display()),
            Step::Import { from } => format!("import {}", from.display()),
        }
    }

    fn written<'a>(steps: &'a [Step], file: &str) -> &'a str {
        steps
            .iter()
            .find_map(|s| match s {
                Step::Write { path, text, .. } if path == Path::new(file) => Some(text.as_str()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{file} isn't written"))
    }

    /// A Mac's system install (D-328): the same install as Linux's, made with dscl and launchd.
    #[test]
    fn a_macs_setup_plan() {
        let ids = MacIds::from_listings("root 0\nviber 501\nagentflow-builder 401\n", "staff 20\n").unwrap();
        assert_eq!(ids, MacIds { user: None, group: None, free_uid: 402, free_gid: 401 });
        let steps = mac_steps(ids, &|_| false);
        let all: Vec<String> = steps.iter().map(argv).collect();
        for want in [
            "dscl . -create /Groups/agentflow PrimaryGroupID 401",
            "dscl . -create /Users/agentflow UniqueID 402",
            "dscl . -create /Users/agentflow PrimaryGroupID 401",
            "dscl . -create /Users/agentflow NFSHomeDirectory /Library/AgentFlow/data",
            "dscl . -create /Users/agentflow UserShell /bin/bash",
            "dscl . -create /Users/agentflow IsHidden 1",
            "install -d -o agentflow -g agentflow -m 700 /Library/AgentFlow/data /Library/AgentFlow/run /Library/Logs/AgentFlow",
            "install -d -o viber -g agentflow -m 750 /Library/AgentFlow/hands",
            "write /Library/LaunchDaemons/ch.giosuel.agentflow.plist",
            "write /Users/viber/Library/LaunchAgents/ch.giosuel.agentflow-hands.plist",
            "chown viber /Users/viber/Library/LaunchAgents/ch.giosuel.agentflow-hands.plist",
            "install -d -o viber -g staff -m 755 /Users/viber/Library/LaunchAgents",
        ] {
            assert!(all.iter().any(|s| s == want), "{want} is missing:\n{all:#?}");
        }
        // The user is made after its group, the server started last, in place of one running.
        let at = |s: &str| all.iter().position(|x| x.starts_with(s)).unwrap();
        assert!(at("dscl . -create /Groups/agentflow") < at("dscl . -create /Users/agentflow"));
        assert_eq!(
            all.last().unwrap(),
            "launchctl bootout system/ch.giosuel.agentflow && launchctl bootstrap system /Library/LaunchDaemons/ch.giosuel.agentflow.plist"
        );
        let config: crate::config::Config = toml::from_str(written(&steps, "/etc/agentflow/config.toml")).unwrap();
        assert_eq!((config.data_dir.as_str(), config.agents_home.as_str()), (MAC_DATA, "/Users/viber"));
        assert_eq!(config.hands_socket, "/Library/AgentFlow/hands/hands.sock");
        assert_eq!(config.admin_socket, "/Library/AgentFlow/run/admin.sock");
        let daemon = written(&steps, "/Library/LaunchDaemons/ch.giosuel.agentflow.plist");
        for want in [
            "<key>UserName</key><string>agentflow</string>\n  <key>GroupName</key><string>agentflow</string>",
            "<array><string>/usr/local/bin/agentflow</string><string>--config</string><string>/etc/agentflow/config.toml</string><string>serve</string></array>",
            "<key>HOME</key><string>/Library/AgentFlow/data</string>",
            "<key>Umask</key><integer>63</integer>",
            "<string>/Library/Logs/AgentFlow/agentflow.log</string>",
        ] {
            assert!(daemon.contains(want), "{want} is missing:\n{daemon}");
        }
        let hands = written(&steps, "/Users/viber/Library/LaunchAgents/ch.giosuel.agentflow-hands.plist");
        for want in [
            "<array><string>/usr/local/bin/agentflow</string><string>hands</string><string>--socket</string><string>/Library/AgentFlow/hands/hands.sock</string></array>",
            "<key>PATH</key><string>/Users/viber/.local/bin:/opt/homebrew/bin:",
            "<string>/Users/viber/Library/Logs/agentflow-hands.log</string>",
        ] {
            assert!(hands.contains(want), "{want} is missing:\n{hands}");
        }
        assert!(!hands.contains("UserName"), "a LaunchAgent runs as the user it's loaded for");

        // Again, with the user there and a config kept: neither is made anew.
        let again =
            mac_steps(MacIds { user: Some(402), group: Some(401), ..ids }, &|p| p == "/etc/agentflow/config.toml");
        let all: Vec<String> = again.iter().map(argv).collect();
        assert!(!all.iter().any(|s| s.starts_with("dscl") || s == "write /etc/agentflow/config.toml"), "{all:#?}");

        let mut public = args(Path::new("/"));
        public.listen = "0.0.0.0:8790".into();
        assert!(plan_mac(&public, "viber", Path::new("/Users/viber"), Path::new("/a"), &|_| false, ids).is_err());
    }

    #[test]
    fn a_macs_single_user_agent() {
        let p = user_agent("/Users/me/.local/bin/agentflow", Path::new("/Users/me"));
        for want in [
            "<key>Label</key><string>ch.giosuel.agentflow</string>",
            "<array><string>/Users/me/.local/bin/agentflow</string><string>serve</string></array>",
            "<key>PATH</key><string>/Users/me/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>",
            "<key>RUST_LOG</key><string>agentflow=info,warn</string>",
            "<key>Umask</key><integer>63</integer>",
            "<string>/Users/me/Library/Logs/agentflow.log</string>",
        ] {
            assert!(p.contains(want), "{want} is missing:\n{p}");
        }
        assert!(!p.contains("UserName"));
    }

    /// The Mac's setup writes its files (under a folder, running nothing), and plutil, the Mac's
    /// own checker, takes its launchd jobs. Not run: dscl and launchctl, which need root.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_setup_writes_the_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("etc")).unwrap();
        std::fs::write(root.path().join("etc/passwd"), "viber:*:501:20::/Users/viber:/bin/zsh\n").unwrap();
        setup(args(root.path())).unwrap();
        let config: crate::config::Config =
            toml::from_str(&std::fs::read_to_string(root.path().join("etc/agentflow/config.toml")).unwrap()).unwrap();
        assert_eq!(config.data_dir, MAC_DATA);
        for plist in [
            "Library/LaunchDaemons/ch.giosuel.agentflow.plist",
            "Users/viber/Library/LaunchAgents/ch.giosuel.agentflow-hands.plist",
        ] {
            let out = std::process::Command::new("/usr/bin/plutil")
                .arg("-lint")
                .arg(root.path().join(plist))
                .output()
                .unwrap();
            assert!(out.status.success(), "{plist}: {}", String::from_utf8_lossy(&out.stdout));
        }
        let user = root.path().join("me.plist");
        std::fs::write(&user, user_agent("/Users/me/.local/bin/agentflow", Path::new("/Users/me"))).unwrap();
        assert!(std::process::Command::new("/usr/bin/plutil").arg("-lint").arg(&user).status().unwrap().success());
    }

    #[tokio::test]
    async fn imports_a_single_user_folder() {
        let from = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&from.path().join("flow.db")).await.unwrap();
        db.run(async |c| crate::projects::create(c, "vinculum", "Vinculum", "t").await).await.unwrap();
        std::fs::write(from.path().join("vapid.key"), "k").unwrap();
        std::fs::create_dir_all(from.path().join("builds/vinculum")).unwrap();
        std::fs::write(from.path().join("builds/vinculum/b.tar.zst"), "b").unwrap();
        let to = tempfile::tempdir().unwrap();
        import(from.path(), to.path()).unwrap();
        let mut copy = crate::db::connect(&to.path().join("flow.db").into(), true).await.unwrap();
        let n: i64 = q!("SELECT count(*) FROM projects").one(&mut copy).await.unwrap();
        assert_eq!(n, 1);
        assert_eq!(std::fs::read_to_string(to.path().join("vapid.key")).unwrap(), "k");
        assert!(to.path().join("builds/vinculum/b.tar.zst").exists());
    }

    /// Review of #191, item 4: a backup's files folder is hard links to the notes and screenshots,
    /// and stays that after the import instead of becoming a full copy per backup.
    #[tokio::test]
    async fn an_import_keeps_a_backups_hard_links() {
        use std::os::unix::fs::MetadataExt;
        let from = tempfile::tempdir().unwrap();
        crate::db::Db::open(&from.path().join("flow.db")).await.unwrap();
        let note = from.path().join("notes/vinculum/N-1.md");
        std::fs::create_dir_all(note.parent().unwrap()).unwrap();
        std::fs::write(&note, "report").unwrap();
        let backups = ["backups/files-2026-11-29/notes/vinculum", "backups/files-2026-11-30/notes/vinculum"];
        for b in backups {
            std::fs::create_dir_all(from.path().join(b)).unwrap();
            std::fs::hard_link(&note, from.path().join(b).join("N-1.md")).unwrap();
        }
        let to = tempfile::tempdir().unwrap();
        import(from.path(), to.path()).unwrap();
        let copied = std::fs::metadata(to.path().join("notes/vinculum/N-1.md")).unwrap();
        assert_eq!(copied.nlink(), 3, "one file under three names");
        assert_ne!(copied.ino(), std::fs::metadata(&note).unwrap().ino(), "a copy, not a link to the old folder");
        for b in backups {
            let m = std::fs::metadata(to.path().join(b).join("N-1.md")).unwrap();
            assert_eq!(m.ino(), copied.ino(), "{b}");
        }
    }
}
