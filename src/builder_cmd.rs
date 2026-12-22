//! `flow builder add | list | edit | remove` (the owner, 2026-11-13): build machines are added
//! from the machine itself, with the owner's approval in the browser. By default the builder gets
//! a user of its own ("Do you want to add a new user for the builder? [Y/n]"), so projects' build
//! scripts and tests never see the owner's files; its service keeps running when nobody is logged
//! in (linger). One builder per user.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde_json::json;

use crate::cli::{Client, ClientArgs};
use crate::winservice;

const UNIT: &str = "agentflow-builder.service";

/// A Mac: the builder is a launchd job there (no systemd), its own user made with dscl.
const MAC: bool = cfg!(target_os = "macos");

/// Windows: the builder is a service with an account of its own (`winservice`).
const WINDOWS: bool = cfg!(windows);

/// The builder's launchd label on a Mac: one per user, as the systemd unit is on Linux.
fn label(user: &str) -> String {
    format!("ch.giosuel.agentflow-builder.{user}")
}

/// The PATH a Mac's builder runs its scripts with: the system's programs first, so nothing a job
/// leaves in a folder it can write to stands in for one (a job's own PATH adds those).
const MAC_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin";

/// The launchd job of a Mac's builder: a LaunchAgent of this user's (`user` None: it runs while
/// they're logged in), or a LaunchDaemon run as the builder's own user, from boot with nobody
/// logged in (Linux's linger). Restarted when it ends; its output in ~/Library/Logs.
fn plist_text(label: &str, program: &Path, home: &Path, user: Option<&str>) -> String {
    crate::launchd::Job {
        label,
        about: "AgentFlow's builder (written by flow builder add)",
        args: vec![program.display().to_string()],
        user: user.map(|u| (u, "staff")),
        home,
        env: vec![("PATH", MAC_PATH.into())],
        log: home.join("Library/Logs/agentflow-builder.log"),
        umask: None,
    }
    .plist()
}

/// The first user id free for a builder's user on a Mac: below 500, so it isn't offered at the
/// login window, above the system's role accounts. From `dscl . -list /Users UniqueID` (or
/// `/Groups PrimaryGroupID`, for a group's id).
pub(crate) fn free_mac_uid(listing: &str) -> Option<u32> {
    let used: std::collections::HashSet<u32> =
        listing.lines().filter_map(|l| l.split_whitespace().last()?.parse().ok()).collect();
    (401..500).find(|u| !used.contains(u))
}

/// This user's launchd domain for an agent: their login session's, or without one (over ssh) the
/// user's own.
fn mac_domains() -> [String; 2] {
    crate::launchd::user_domains(crate::sys::uid())
}

/// Restarts (`kickstart -k`) or stops (`bootout`) this user's launchd builder, in whichever domain
/// it runs.
fn mac_agent(verb: &str) {
    let label = label(&me());
    for d in mac_domains() {
        let target = format!("{d}/{label}");
        let args: Vec<&str> = if verb == "kickstart" { vec!["kickstart", "-k", &target] } else { vec![verb, &target] };
        let ok = std::process::Command::new("launchctl")
            .args(&args)
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return;
        }
    }
}

/// This user's builder agent's file on a Mac.
fn mac_agent_plist() -> PathBuf {
    crate::util::home_dir().join("Library/LaunchAgents").join(format!("{}.plist", label(&me())))
}

fn ask(question: &str, default: &str) -> anyhow::Result<String> {
    use std::io::BufRead;
    if default.is_empty() {
        eprint!("{question}: ");
    } else {
        eprint!("{question} [{default}]: ");
    }
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let line = line.trim();
    Ok(if line.is_empty() { default.to_owned() } else { line.to_owned() })
}

fn yes(question: &str, default_yes: bool) -> anyhow::Result<bool> {
    let a = ask(&format!("{question} {}", if default_yes { "[Y/n]" } else { "[y/N]" }), "")?;
    Ok(match a.to_lowercase().as_str() {
        "" => default_yes,
        "y" | "yes" => true,
        _ => false,
    })
}

/// A Unix user name we create: lowercase letters, digits, `-` and `_`.
fn check_user(u: &str) -> anyhow::Result<()> {
    let ok = !u.is_empty()
        && u.len() <= 32
        && u.starts_with(|c: char| c.is_ascii_lowercase())
        && u.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !ok {
        bail!("a user name is lowercase letters, digits, - and _, starting with a letter");
    }
    Ok(())
}

/// A user's home, from the system's user database (dscl's on a Mac).
fn home_of(user: &str) -> Option<PathBuf> {
    if MAC {
        let path = format!("/Users/{user}");
        let out = std::process::Command::new("dscl").args([".", "-read", &path, "NFSHomeDirectory"]).output().ok()?;
        if !out.status.success() {
            return None;
        }
        return String::from_utf8_lossy(&out.stdout)
            .split_once(':')
            .map(|(_, h)| PathBuf::from(h.trim()))
            .filter(|h| h.is_absolute());
    }
    let out = std::process::Command::new("getent").args(["passwd", user]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().split(':').nth(5).map(PathBuf::from)
}

fn me() -> String {
    crate::sys::user_name()
}

/// Shows a command, then runs it (sudo asks for the password itself).
pub(crate) fn run_shown(argv: &[&str], input: Option<&[u8]>) -> anyhow::Result<()> {
    eprintln!("  $ {}", argv.join(" "));
    let mut cmd = std::process::Command::new(argv[0]);
    cmd.args(&argv[1..]);
    if input.is_some() {
        cmd.stdin(std::process::Stdio::piped());
    }
    let mut child = cmd.spawn().with_context(|| format!("running {}", argv[0]))?;
    if let Some(data) = input {
        child.stdin.take().context("stdin")?.write_all(data)?;
    }
    let status = child.wait()?;
    if !status.success() {
        bail!("{} failed", argv.join(" "));
    }
    Ok(())
}

/// The agentflow-builder program to run: a package's, else the one next to this flow.
fn builder_program() -> anyhow::Result<PathBuf> {
    let packaged = PathBuf::from("/usr/bin/agentflow-builder");
    if packaged.is_file() {
        return Ok(packaged);
    }
    let me = std::env::current_exe()?;
    let file = if WINDOWS { "agentflow-builder.exe" } else { "agentflow-builder" };
    let next = me.parent().map(|d| d.join(file)).filter(|p| p.is_file());
    next.context("agentflow-builder isn't installed next to flow (install it with the install command or the package)")
}

fn unit_text(program: &Path) -> String {
    format!(
        "# AgentFlow's builder (written by flow builder add).\n[Unit]\nDescription=AgentFlow builder\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nExecStart={}\nRestart=always\nRestartSec=5\nLimitCORE=0\n\n[Install]\nWantedBy=default.target\n",
        program.display()
    )
}

fn packaged_unit() -> bool {
    Path::new("/usr/lib/systemd/user").join(UNIT).is_file()
}

fn linger_on(user: &str) -> bool {
    std::process::Command::new("loginctl")
        .args(["show-user", user, "-p", "Linger", "--value"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "yes")
        .unwrap_or(false)
}

pub struct AddArgs {
    pub name: Option<String>,
    pub user: Option<String>,
    pub current_user: bool,
}

/// `flow builder add`.
pub fn add(config_path: &Path, args: &ClientArgs, a: AddArgs) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    if WINDOWS {
        if a.user.is_some() || a.current_user {
            bail!(
                "on Windows the builder is a service with an account of its own: leave out --user and --current-user"
            );
        }
        needs_admin("flow builder add")?;
        winservice::git_root().context(winservice::NEEDS_GIT)?;
    }
    let client = Client::new(config_path, args)
        .context("adding a builder needs a connected machine: flow connect <server> first")?;
    let interactive = std::io::stdin().is_terminal();
    let host = crate::machine::hostname();
    // Its own user, unless asked otherwise (the owner, 2026-11-13: new user by default).
    let new_user = if a.current_user || WINDOWS {
        false
    } else if a.user.is_some() || !interactive {
        a.user.is_some()
    } else {
        yes("Do you want to add a new user for the builder?", true)?
    };
    let user = if new_user {
        let u = match a.user {
            Some(u) => u,
            None => ask("User name", "agentflow-builder")?,
        };
        check_user(&u)?;
        u
    } else if WINDOWS {
        winservice::SERVICE.to_owned()
    } else {
        me()
    };
    let name = match a.name {
        Some(n) => n,
        None if interactive => ask("Builder name", &host)?,
        None => host.clone(),
    };
    // One builder per user.
    let home = if new_user {
        home_of(&user).unwrap_or_else(|| PathBuf::from(format!("{}/{user}", if MAC { "/Users" } else { "/home" })))
    } else {
        crate::util::home_dir()
    };
    let conf = config_dir(&home).join("builder.toml");
    let exists = if WINDOWS {
        winservice::installed()
    } else if new_user && user != me() {
        std::process::Command::new("sudo")
            .args(["-n", "test", "-e"])
            .arg(&conf)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    } else {
        conf.exists()
    };
    if exists {
        let current = std::fs::read_to_string(&conf)
            .ok()
            .and_then(|t| t.parse::<toml::Table>().ok())
            .and_then(|t| t.get("name").and_then(|v| v.as_str()).map(str::to_owned));
        bail!(
            "A builder is already registered for this {}{}. Change it with `flow builder edit`, or remove it with `flow builder remove` first.",
            if WINDOWS { "machine" } else { "user" },
            current.map(|c| format!(" ({c})")).unwrap_or_default()
        );
    }
    let program = builder_program()?;
    // As this user: its systemd must be reachable, and keep running after logout (linger), before
    // anything is created (the owner, 2026-11-17, from a shell entered with su: "Failed to connect
    // to user scope bus … $XDG_RUNTIME_DIR not defined"). A Mac has neither: its agent runs while
    // the user is logged in.
    if !new_user && MAC {
        eprintln!("{user}'s builder runs while {user} is logged in; one with a user of its own runs from boot.");
    } else if !new_user && !WINDOWS {
        let runtime = PathBuf::from(format!("/run/user/{}", crate::sys::uid()));
        if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
            if runtime.is_dir() {
                // SAFETY: still single-threaded here; the systemctl calls below read it.
                unsafe { std::env::set_var("XDG_RUNTIME_DIR", &runtime) };
            } else {
                bail!(
                    "{user}'s systemd isn't running (no {}). Turn linger on once, then run this again:\n  sudo loginctl enable-linger {user}",
                    runtime.display()
                );
            }
        }
        if !linger_on(&user) {
            eprintln!("{user}'s builder would stop when {user} logs out. To keep it running, once:");
            eprintln!("  sudo loginctl enable-linger {user}");
            if interactive && !yes("Go on without it?", false)? {
                return Ok(());
            }
        }
    }
    let (threads, memory_gb) = crate::machine::threads_and_memory();
    let result = crate::connect::approve(
        &client,
        "builder_create",
        json!({"name": name, "threads": threads, "memory_gb": memory_gb, "user": user}),
    )?;
    let token = result["token"].as_str().context("the server sent no token")?.to_owned();
    // Taking over an existing builder: its name as the server writes it.
    let name = result["name"].as_str().map(str::to_owned).unwrap_or(name);
    eprintln!("{}", crate::ui::ok(&format!("approved: builder {name}")));
    let toml_text =
        format!("url = {}\nname = {}\n", toml::Value::String(client.base.clone()), toml::Value::String(name.clone()));
    if WINDOWS {
        winservice::install(&program, &toml_text, &token)?;
    } else if new_user {
        set_up_other_user(&user, &program, &toml_text, &token)?;
    } else {
        set_up_here(&program, &toml_text, &token)?;
    }
    eprintln!(
        "  ✓ limits to start with: another job while {} threads and {} GB are free; jobs pause below {} GB",
        result["min_threads"], result["min_memory_gb"], result["reserve_memory_gb"]
    );
    // Wait until it's online.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(30) {
        if let Ok(list) = client.get("/api/builders")
            && let Some(b) = list["builders"].as_array().and_then(|a| a.iter().find(|b| b["name"] == name.as_str()))
            && b["online"].as_bool().unwrap_or(false)
        {
            println!(
                "{name} is online: {} threads, {} GB{}.",
                b["threads"].as_u64().unwrap_or(threads),
                b["memory_gb"].as_f64().unwrap_or(memory_gb),
                if new_user || WINDOWS { format!(", as {user}") } else { String::new() }
            );
            println!(
                "Projects use it once you pick it in their Settings; agents set up their tools with flow remote --setup --name \"…\" -- …"
            );
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    if WINDOWS {
        bail!("{name} didn't come online within 30 s; see {}", winservice::data_dir().join("builder.log").display())
    }
    if MAC {
        bail!(
            "{name} didn't come online within 30 s; see {}",
            home.join("Library/Logs/agentflow-builder.log").display()
        )
    }
    bail!("{name} didn't come online within 30 s; see journalctl --user -u agentflow-builder (as {user})")
}

/// Writes a file with a mode (creating its folder).
fn write_mode(path: &Path, text: &str, mode: u32) -> anyhow::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("new");
    let _ = std::fs::remove_file(&tmp);
    let mut f = crate::sys::create_with_mode(&tmp, mode)?;
    f.write_all(text.as_bytes())?;
    crate::sys::set_mode(&tmp, mode)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn set_up_here(program: &Path, toml_text: &str, token: &str) -> anyhow::Result<()> {
    let home = crate::util::home_dir();
    write_mode(&home.join(".config/agentflow/builder.toml"), toml_text, 0o600)?;
    write_mode(&home.join(".config/agentflow/builder.token"), &format!("{token}\n"), 0o600)?;
    if MAC {
        std::fs::create_dir_all(home.join("Library/Logs"))?;
        let label = label(&me());
        let plist = mac_agent_plist();
        write_mode(&plist, &plist_text(&label, program, &home, None), 0o644)?;
        // One loaded from before (a builder removed and added again) gives way to the new one.
        mac_agent("bootout");
        let [gui, user] = mac_domains();
        let p = plist.display().to_string();
        if run_shown(&["launchctl", "bootstrap", &gui, &p], None).is_err() {
            run_shown(&["launchctl", "bootstrap", &user, &p], None)?;
        }
        eprintln!(
            "{}",
            crate::ui::ok(&format!("config and token in ~/.config/agentflow, launchd agent {label} running"))
        );
        return Ok(());
    }
    if !packaged_unit() {
        write_mode(&home.join(".config/systemd/user").join(UNIT), &unit_text(program), 0o644)?;
    }
    run_shown(&["systemctl", "--user", "daemon-reload"], None)?;
    run_shown(&["systemctl", "--user", "enable", "--now", UNIT], None)?;
    eprintln!("{}", crate::ui::ok(&format!("config and token in ~/.config/agentflow, service {UNIT} running")));
    Ok(())
}

/// Writes `data` into a file of another user's with sudo, through stdin, so a token is in no
/// command line. Linux's `install` reads /dev/stdin; a Mac's (BSD) makes an empty file from
/// /dev/null with the mode set, and `cat` fills it.
fn sudo_put(path: &Path, owner: &str, group: &str, mode: &str, data: &[u8]) -> anyhow::Result<()> {
    let p = path.display().to_string();
    if MAC {
        run_shown(&["sudo", "install", "-o", owner, "-g", group, "-m", mode, "/dev/null", &p], None)?;
        run_shown(&["sudo", "sh", "-c", "cat > \"$1\"", "sh", &p], Some(data))
    } else {
        run_shown(&["sudo", "install", "-o", owner, "-g", group, "-m", mode, "/dev/stdin", &p], Some(data))
    }
}

/// A Mac's user for the builder: hidden from the login window, no password, no shell; its group
/// is staff, as a Mac's users' is.
fn make_mac_user(user: &str) -> anyhow::Result<()> {
    let listing = std::process::Command::new("dscl").args([".", "-list", "/Users", "UniqueID"]).output()?;
    let uid = free_mac_uid(&String::from_utf8_lossy(&listing.stdout)).context("no free user id from 401 to 499")?;
    let path = format!("/Users/{user}");
    run_shown(&["sudo", "dscl", ".", "-create", &path], None)?;
    for (key, value) in [
        ("UniqueID", uid.to_string()),
        ("PrimaryGroupID", "20".into()),
        ("UserShell", "/usr/bin/false".into()),
        ("RealName", "AgentFlow builder".into()),
        ("NFSHomeDirectory", path.clone()),
        ("Password", "*".into()),
        ("IsHidden", "1".into()),
    ] {
        run_shown(&["sudo", "dscl", ".", "-create", &path, key, &value], None)?;
    }
    run_shown(&["sudo", "install", "-d", "-o", user, "-g", "staff", "-m", "700", &path], None)
}

/// A Mac's builder with a user of its own: the user (dscl), the program, config and token in its
/// home, and a LaunchDaemon that runs it as that user from boot.
fn set_up_other_user_mac(user: &str, program: &Path, toml_text: &str, token: &str) -> anyhow::Result<()> {
    if home_of(user).is_none() {
        make_mac_user(user)?;
    } else {
        eprintln!("{}", crate::ui::ok(&format!("the user {user} exists already")));
    }
    let home = home_of(user).context("the new user has no home")?;
    let h = |p: &str| home.join(p).display().to_string();
    let dirs = [h(".config"), h(".config/agentflow"), h(".local"), h(".local/bin"), h("Library"), h("Library/Logs")];
    let mut argv = vec!["sudo", "install", "-d", "-o", user, "-g", "staff", "-m", "700"];
    argv.extend(dirs.iter().map(String::as_str));
    run_shown(&argv, None)?;
    let to = home.join(".local/bin/agentflow-builder");
    let (from, to_s) = (program.display().to_string(), to.display().to_string());
    run_shown(&["sudo", "install", "-o", user, "-g", "staff", "-m", "755", &from, &to_s], None)?;
    sudo_put(&home.join(".config/agentflow/builder.toml"), user, "staff", "600", toml_text.as_bytes())?;
    eprintln!("  (the token goes in through stdin, so it's in no command line)");
    sudo_put(&home.join(".config/agentflow/builder.token"), user, "staff", "600", format!("{token}\n").as_bytes())?;
    let label = label(user);
    let plist = PathBuf::from(format!("/Library/LaunchDaemons/{label}.plist"));
    sudo_put(&plist, "root", "wheel", "644", plist_text(&label, &to, &home, Some(user)).as_bytes())?;
    let _ = std::process::Command::new("sudo")
        .args(["launchctl", "bootout", &format!("system/{label}")])
        .stderr(std::process::Stdio::null())
        .status();
    run_shown(&["sudo", "launchctl", "bootstrap", "system", &plist.display().to_string()], None)?;
    eprintln!("{}", crate::ui::ok(&format!("user {user}, its config, token and launchd daemon {label} running")));
    Ok(())
}

/// A user of its own: made with sudo (every command shown first), linger on, the program, config,
/// token and service in its home, the service started as that user.
fn set_up_other_user(user: &str, program: &Path, toml_text: &str, token: &str) -> anyhow::Result<()> {
    if MAC {
        return set_up_other_user_mac(user, program, toml_text, token);
    }
    if home_of(user).is_none() {
        run_shown(&["sudo", "useradd", "--create-home", "--shell", "/usr/sbin/nologin", user], None)?;
    } else {
        eprintln!("{}", crate::ui::ok(&format!("the user {user} exists already")));
    }
    run_shown(&["sudo", "loginctl", "enable-linger", user], None)?;
    let home = home_of(user).context("the new user has no home")?;
    let h = |p: &str| home.join(p).display().to_string();
    run_shown(
        &[
            "sudo",
            "install",
            "-d",
            "-o",
            user,
            "-g",
            user,
            "-m",
            "700",
            &h(".config"),
            &h(".config/agentflow"),
            &h(".config/systemd"),
            &h(".config/systemd/user"),
            &h(".local"),
            &h(".local/bin"),
        ],
        None,
    )?;
    let program_there = if program.starts_with("/usr/") {
        program.to_path_buf()
    } else {
        let to = home.join(".local/bin/agentflow-builder");
        run_shown(
            &[
                "sudo",
                "install",
                "-o",
                user,
                "-g",
                user,
                "-m",
                "755",
                &program.display().to_string(),
                &to.display().to_string(),
            ],
            None,
        )?;
        to
    };
    sudo_put(&home.join(".config/agentflow/builder.toml"), user, user, "600", toml_text.as_bytes())?;
    eprintln!("  (the token goes in through stdin, so it's in no command line)");
    sudo_put(&home.join(".config/agentflow/builder.token"), user, user, "600", format!("{token}\n").as_bytes())?;
    if !packaged_unit() {
        let unit = unit_text(&program_there);
        sudo_put(&home.join(".config/systemd/user").join(UNIT), user, user, "644", unit.as_bytes())?;
    }
    let machine = format!("{user}@");
    run_shown(&["sudo", "systemctl", "--user", "-M", &machine, "daemon-reload"], None)?;
    run_shown(&["sudo", "systemctl", "--user", "-M", &machine, "enable", "--now", UNIT], None)?;
    eprintln!("{}", crate::ui::ok(&format!("user {user} with linger, its config, token and service running")));
    Ok(())
}

pub fn list(config_path: &Path, args: &ClientArgs) -> anyhow::Result<()> {
    let client = Client::new(config_path, args)?;
    let v = client.get("/api/builders")?;
    let rows = v["builders"].as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        println!("No builders yet: flow builder add, on the machine.");
        return Ok(());
    }
    use crate::ui::{Tone, fit, paint, wrap};
    let on = crate::ui::color(false);
    for b in rows {
        let online = b["online"].as_bool().unwrap_or(false);
        let jobs = b["jobs"].as_i64().unwrap_or(0);
        let machine = b["threads"].as_u64().map(|t| format!("{t} threads · {} GB", b["memory_gb"])).unwrap_or_default();
        println!(
            "{}",
            fit(
                "",
                4,
                &[
                    (if online { Tone::Good } else { Tone::Dim }, if online { "●" } else { "○" }),
                    (Tone::Bold, b["name"].as_str().unwrap_or("")),
                    (if online { Tone::Good } else { Tone::Dim }, if online { "online" } else { "offline" }),
                    (Tone::Number, &format!("{jobs} job{}", if jobs == 1 { "" } else { "s" })),
                    (Tone::Dim, &machine),
                ],
                on
            )
        );
        println!(
            "{}",
            wrap(
                4,
                Tone::Dim,
                &format!(
                    "starts a job at {} threads and {} GB free; pauses below {} GB; {} per project at once; folders kept {} days",
                    b["min_threads"],
                    b["min_memory_gb"],
                    b["reserve_memory_gb"],
                    b["slots"].as_i64().unwrap_or(1),
                    b["keep_days"]
                ),
                on
            )
        );
    }
    println!("\n{}  follows one live", paint(Tone::Bold, "flow builder status <name>", on));
    Ok(())
}

/// Where a builder's config and token are: in its user's home, but on Windows with its service.
fn config_dir(home: &Path) -> PathBuf {
    if WINDOWS { winservice::data_dir() } else { home.join(".config/agentflow") }
}

/// Setting up, changing and removing Windows' service takes an administrator's terminal.
fn needs_admin(what: &str) -> anyhow::Result<()> {
    if WINDOWS && !crate::sys::elevated() {
        bail!("run {what} in a terminal started with \"Run as administrator\"");
    }
    Ok(())
}

/// This user's builder, from its config; on Windows this machine's, which only an administrator
/// can read.
fn mine() -> Option<(String, String, String)> {
    let dir = config_dir(&crate::util::home_dir());
    let t: toml::Table = std::fs::read_to_string(dir.join("builder.toml")).ok()?.parse().ok()?;
    let token = std::fs::read_to_string(dir.join("builder.token")).ok()?.trim().to_owned();
    Some((t.get("name")?.as_str()?.to_owned(), t.get("url")?.as_str()?.to_owned(), token))
}

pub struct EditArgs {
    pub name: Option<String>,
    pub rename: Option<String>,
    pub min_threads: Option<f64>,
    pub min_memory: Option<f64>,
    pub reserve_memory: Option<f64>,
    pub keep_days: Option<i64>,
    pub slots: Option<i64>,
}

pub fn edit(config_path: &Path, args: &ClientArgs, e: EditArgs) -> anyhow::Result<()> {
    let client = Client::new(config_path, args)?;
    let name = match e.name.or_else(|| mine().map(|m| m.0)) {
        Some(n) => n,
        None => bail!("which builder? flow builder edit <name> (flow builder list shows them)"),
    };
    let body = json!({"name": e.rename, "min_threads": e.min_threads, "min_memory_gb": e.min_memory, "reserve_memory_gb": e.reserve_memory, "keep_days": e.keep_days, "slots": e.slots});
    let res = client.request_json(reqwest::Method::PATCH, &format!("/api/builders/edit/{name}"), &body)?;
    let now = res["name"].as_str().unwrap_or(&name).to_owned();
    // The builder here was renamed: its config follows.
    if now != name && mine().is_some_and(|m| m.0 == name) {
        let path = config_dir(&crate::util::home_dir()).join("builder.toml");
        let text = std::fs::read_to_string(&path)?.replace(&format!("name = \"{name}\""), &format!("name = \"{now}\""));
        write_mode(&path, &text, 0o600)?;
        if WINDOWS {
            winservice::restart()?;
        } else if MAC {
            mac_agent("kickstart");
        } else {
            let _ = std::process::Command::new("systemctl").args(["--user", "restart", UNIT]).status();
        }
    }
    println!("Saved{}.", if now != name { format!(" ({name} is now {now})") } else { String::new() });
    Ok(())
}

pub fn remove(config_path: &Path, args: &ClientArgs, name: Option<String>) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    if WINDOWS && winservice::installed() && name.is_none() {
        needs_admin("flow builder remove")?;
    }
    let here = mine();
    let local = match (&name, &here) {
        (None, Some(_)) => true,
        (Some(n), Some(m)) => n == &m.0,
        _ => false,
    };
    if local {
        let (n, url, token) = here.context("this user's builder")?;
        Client::with_token(&url, &token).delete("/api/builders/self")?;
        if WINDOWS {
            let delete = std::io::stdin().is_terminal()
                && yes("Delete its account's folder (work folders, stored files, tools; they can be rebuilt)?", true)?;
            winservice::remove(delete)?;
            println!("{n} is removed: its token no longer works, its service is gone.");
            return Ok(());
        }
        let home = crate::util::home_dir();
        if MAC {
            mac_agent("bootout");
            let _ = std::fs::remove_file(mac_agent_plist());
        } else {
            let _ = std::process::Command::new("systemctl").args(["--user", "disable", "--now", UNIT]).status();
            let _ = std::fs::remove_file(home.join(".config/systemd/user").join(UNIT));
        }
        for f in [".config/agentflow/builder.toml", ".config/agentflow/builder.token"] {
            let _ = std::fs::remove_file(home.join(f));
        }
        let delete = if std::io::stdin().is_terminal() {
            yes("Delete its work folders and stored files (they can be rebuilt)?", true)?
        } else {
            false
        };
        if delete {
            let _ = std::fs::remove_dir_all(home.join("agentflow"));
            let _ = std::fs::remove_dir_all(home.join(".local/share/agentflow-builder"));
        }
        println!(
            "{n} is removed: its token no longer works, its service is off{}.",
            if delete { ", its folders are gone" } else { "" }
        );
        return Ok(());
    }
    let Some(name) = name else { bail!("which builder? flow builder remove <name> (flow builder list shows them)") };
    let client = Client::new(config_path, args)?;
    crate::connect::approve(&client, "builder_remove", json!({"name": name}))?;
    println!(
        "{name} is removed: its token no longer works. On that machine, its service keeps trying until you stop it."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Mac's builder (D-326): its launchd job runs the program as its user, with the system's
    /// programs first on its PATH and its home set, and comes back when it ends.
    #[test]
    fn a_macs_launchd_job() {
        let daemon = plist_text(
            &label("agentflow-builder"),
            Path::new("/Users/agentflow-builder/.local/bin/agentflow-builder"),
            Path::new("/Users/agentflow-builder"),
            Some("agentflow-builder"),
        );
        for want in [
            "<key>Label</key><string>ch.giosuel.agentflow-builder.agentflow-builder</string>",
            "<key>UserName</key><string>agentflow-builder</string>",
            "<array><string>/Users/agentflow-builder/.local/bin/agentflow-builder</string></array>",
            "<key>HOME</key><string>/Users/agentflow-builder</string>",
            "<key>PATH</key><string>/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin</string>",
            "<key>KeepAlive</key><true/>",
            "<string>/Users/agentflow-builder/Library/Logs/agentflow-builder.log</string>",
        ] {
            assert!(daemon.contains(want), "{want} is missing:\n{daemon}");
        }
        let agent = plist_text("l", Path::new("/a&b/agentflow-builder"), Path::new("/Users/me"), None);
        assert!(!agent.contains("UserName") && agent.contains("/a&amp;b/agentflow-builder"), "{agent}");
    }

    #[test]
    fn a_macs_builder_user_gets_a_free_hidden_id() {
        let listing = "_www                     70\nroot                     0\nme                       501\nold-builder              401\n";
        assert_eq!(free_mac_uid(listing), Some(402));
        let full: String = (401..500).map(|u| format!("u{u} {u}\n")).collect();
        assert_eq!(free_mac_uid(&full), None);
    }
}
