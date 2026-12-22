//! `flow connect`, `disconnect`, `status`, `update`, the owner's admin jobs (`flow token`,
//! `project`, `import-prs`) and `flow server add-passkey` (the owner, 2026-11-13).
//!
//! Connecting and the admin jobs wait for the owner's approval on the page (see
//! [`crate::approvals`]): flow shows a link and a short code, opens the browser when it can, and
//! polls until the owner approves or denies.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::cli::{Client, ClientArgs, connection_file, server_url};
use crate::util::expand_home;

/// Where `flow connect` keeps the machine's token.
pub fn token_file() -> PathBuf {
    expand_home("~/.config/agentflow/token")
}

/// This machine as the owner sees it on the approval page: "viber@mothman".
pub fn machine_name() -> String {
    format!("{}@{}", crate::sys::user_name(), crate::machine::hostname())
}

/// Opens a link in the browser when this machine has a desktop; on a server it doesn't, and the
/// link and code are printed for the owner to open on their phone.
fn open_browser(url: &str) -> bool {
    let desktop = std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some();
    if !desktop && !cfg!(windows) {
        return false;
    }
    let mut cmd = if cfg!(windows) {
        // What `start` does, without a shell that would read the link's & itself.
        let mut c = std::process::Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else {
        std::process::Command::new("xdg-open")
    };
    cmd.arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}

/// Asks for something the owner approves on the page, and waits for their answer. Returns the
/// result the server hands over once (e.g. a new token).
pub fn approve(client: &Client, action: &str, args: Value) -> anyhow::Result<Value> {
    let asked =
        client.post_json("/api/approvals", &json!({"action": action, "args": args, "machine": machine_name()}))?;
    let code = asked["code"].as_str().context("no code in the answer")?.to_owned();
    let url = asked["url"].as_str().context("no link in the answer")?.to_owned();
    let poll = asked["poll"].as_str().context("no poll secret in the answer")?.to_owned();
    let wait = Duration::from_secs(asked["expires_in"].as_u64().unwrap_or(600) + 5);
    let opened = open_browser(&url);
    {
        use crate::ui::{Tone, paint};
        let on = crate::ui::color(true);
        eprintln!("Approve this in your browser{}:", if opened { " (opened)" } else { "" });
        eprintln!("  {}", paint(Tone::Number, &url, on));
        eprintln!("The page shows the code {}; approve only if it matches.", paint(Tone::Bold, &code, on));
    }
    let anon = Client::anonymous(&client.base);
    let start = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(2));
        let got = match anon.post_json("/api/approvals/poll", &json!({"poll": poll})) {
            Ok(v) => v,
            // A dropped connection isn't an answer: try again until the request expires.
            Err(_) if start.elapsed() < wait => continue,
            Err(e) => return Err(e),
        };
        match got["state"].as_str().unwrap_or("") {
            "pending" if start.elapsed() < wait => continue,
            "pending" | "expired" => {
                bail!("nobody approved it within {} minutes; run it again", crate::approvals::MINUTES)
            }
            "approved" => return Ok(got["result"].clone()),
            "denied" => bail!("denied on the page; nothing was done"),
            "failed" => bail!("approved, but it failed: {}", got["error"].as_str().unwrap_or("no reason given")),
            "done" => bail!("this was approved and handed out already"),
            other => bail!("unexpected answer {other:?}"),
        }
    }
}

/// Writes a token where only this user can read it, replacing the old one in one step.
pub fn write_secret(path: &Path, secret: &str) -> anyhow::Result<()> {
    let dir = path.parent().context("a token file needs a folder")?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{}.new", path.file_name().and_then(|n| n.to_str()).unwrap_or("token")));
    let _ = std::fs::remove_file(&tmp);
    let mut f = crate::sys::create_private(&tmp)?;
    writeln!(f, "{secret}")?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn connect(url: &str) -> anyhow::Result<()> {
    let url = url.trim().trim_end_matches('/');
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        bail!("give the server's address, e.g. flow connect https://flow.example");
    }
    let tf = token_file();
    if tf.exists() && connection_file().exists() {
        let saved = server_url(Path::new("/nonexistent"), &ClientArgs::default()).unwrap_or_default();
        // The install command run again: nothing to do.
        if saved.trim_end_matches('/') == url {
            eprintln!("This machine is connected to {url} already.");
            return Ok(());
        }
        bail!(
            "this machine is connected already ({saved}); see `flow status`, or `flow disconnect` first to connect it anew"
        );
    }
    let client = Client::anonymous(url);
    let result = approve(&client, "connect", json!({}))?;
    let token = result["token"].as_str().context("the server sent no token")?;
    write_secret(&tf, token)?;
    std::fs::write(connection_file(), format!("url = {}\n", toml::Value::String(url.to_owned())))?;
    println!("Connected to {url} as {}.", result["name"].as_str().unwrap_or("this machine"));
    println!("Try it: flow status, or flow run to list the test builds.");
    Ok(())
}

pub fn disconnect(config_path: &Path) -> anyhow::Result<()> {
    let tf = token_file();
    if !tf.exists() {
        bail!("this machine isn't connected (no {})", tf.display());
    }
    let revoked = Client::new(config_path, &ClientArgs::default()).and_then(|c| c.delete("/api/tokens/self"));
    let _ = std::fs::remove_file(&tf);
    let _ = std::fs::remove_file(connection_file());
    match revoked {
        Ok(_) => println!("Disconnected: the token is revoked on the server and removed here."),
        Err(e) => println!(
            "Removed the token here, but the server couldn't revoke it ({e:#}). Revoke it in AgentFlow's Settings."
        ),
    }
    Ok(())
}

pub fn status(config_path: &Path, args: &ClientArgs) -> anyhow::Result<()> {
    use crate::ui::{Tone, paint, wrap};
    let on = crate::ui::color(false);
    let key = |k: &str| paint(Tone::Dim, &format!("{k:<9}"), on);
    let mine = env!("APP_VERSION");
    println!("{}{}", key("flow"), paint(Tone::Bold, mine, on));
    let url = match server_url(config_path, args) {
        Ok(u) => u,
        Err(e) => {
            println!("{}{}", key("server"), paint(Tone::Bad, "not connected", on));
            println!("{}", wrap(9, Tone::Dim, &format!("{e:#}"), on));
            return Ok(());
        }
    };
    println!("{}{url}", key("server"));
    let tf = args.token_file.clone().unwrap_or_else(token_file);
    println!("{}{}", key("token"), paint(Tone::Dim, &tf.display().to_string(), on));
    let client = match Client::new(config_path, args) {
        Ok(c) => c,
        Err(e) => {
            println!("{}", wrap(9, Tone::Bad, &format!("{e:#}"), on));
            return Ok(());
        }
    };
    match client.get("/api/status") {
        Ok(s) => {
            let theirs = s["version"].as_str().unwrap_or("?");
            if theirs == mine {
                println!("{}{} {}", key("version"), theirs, paint(Tone::Good, "●", on));
            } else {
                println!(
                    "{}{}  {}",
                    key("version"),
                    theirs,
                    paint(
                        Tone::Commit,
                        if SERVER_FLOW.is_some() {
                            "differs from flow's: run flow update"
                        } else {
                            "differs from flow's: build it again (cargo install --force …, as you installed it)"
                        },
                        on
                    )
                );
            }
            println!(
                "{}{} {}",
                key("as"),
                paint(Tone::Bold, s["who"]["name"].as_str().unwrap_or("?"), on),
                paint(Tone::Dim, &format!("({})", s["who"]["kind"].as_str().unwrap_or("?")), on)
            );
            // The server's background loops: a line for each one that's wrong (older servers
            // don't say).
            if let Some(loops) = s["loops"].as_array().filter(|l| !l.is_empty()) {
                let wrong = loops_wrong(loops);
                if wrong.is_empty() {
                    println!("{}{} running {}", key("loops"), loops.len(), paint(Tone::Good, "●", on));
                }
                for (i, (bad, line)) in wrong.iter().enumerate() {
                    let tone = if *bad { Tone::Bad } else { Tone::Commit };
                    println!("{}{}", key(if i == 0 { "loops" } else { "" }), paint(tone, line, on));
                }
            }
        }
        Err(e) => println!("{}{}", key(""), paint(Tone::Bad, &format!("unreachable: {e:#}"), on)),
    }
    Ok(())
}

/// The loops of `/api/status` that stopped, are late or panicked, as (bad, line).
fn loops_wrong(loops: &[Value]) -> Vec<(bool, String)> {
    loops
        .iter()
        .filter_map(|l| {
            let name = l["name"].as_str().unwrap_or("?");
            let quiet = crate::times::fmt_ms(l["quiet_s"].as_i64().unwrap_or(0) * 1000);
            let panics = l["panics"].as_i64().unwrap_or(0);
            if l["stopped"].as_bool() == Some(true) {
                Some((true, format!("{name}: stopped (the server's log says why)")))
            } else if l["late"].as_bool() == Some(true) {
                Some((true, format!("{name}: no round for {quiet}")))
            } else if panics > 0 {
                Some((false, format!("{name}: started again after {panics} panic(s); see the Log")))
            } else {
                None
            }
        })
        .collect()
}

/// Where the server hands out the `flow` for this machine's system: Linux on x86-64, Macs with
/// Apple silicon (D-328) and Windows (D-334; see [`crate::clients`]). None elsewhere.
const SERVER_FLOW: Option<&str> = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("/download/flow")
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some("/download/macos-aarch64/flow")
} else if cfg!(all(windows, target_arch = "x86_64")) {
    Some("/download/windows-x86_64/flow.exe")
} else {
    None
};

/// How to update `flow` where the server hands out none: build it again.
const BUILD_IT_YOURSELF: &str = "build it again to update it: cargo install --locked --force --git \
https://github.com/giosuel/agent-flow --bin flow --bin agentflow-builder agentflow";

/// Replaces this `flow` with the one the server hands out, checked against its checksum.
pub fn update(config_path: &Path, args: &ClientArgs) -> anyhow::Result<()> {
    // Only the server's flow for this system: another would replace this one with a program
    // that can't run here.
    let Some(path) = SERVER_FLOW else {
        bail!(
            "the server hands out flow for Linux on x86-64, Macs with Apple silicon and Windows only; {BUILD_IT_YOURSELF}"
        );
    };
    let url = server_url(config_path, args)?;
    let client = Client::anonymous(&url).with_timeout(Duration::from_secs(600));
    let me = std::env::current_exe().context("finding this program")?;
    let dir = me.parent().context("this program's folder")?;
    let tmp = dir.join(if cfg!(windows) { ".flow.update.exe" } else { ".flow.update" });
    if let Err(e) = client.download(path, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        // A server hands Macs and Windows only programs of its own version, and may have none yet.
        if cfg!(any(target_os = "macos", windows)) && e.to_string().starts_with("404") {
            bail!(
                "the server has no flow of its version for this system (it gets one with each live install or release); {BUILD_IT_YOURSELF}"
            );
        }
        return Err(e);
    }
    let want = client_text(&client, &format!("{path}.sha256"))?;
    let have = crate::builds::sha256_of(std::fs::File::open(&tmp)?)?.0;
    if want.split_whitespace().next() != Some(have.as_str()) {
        let _ = std::fs::remove_file(&tmp);
        bail!("the download doesn't match its checksum; nothing was changed");
    }
    let version = install(&tmp, &me)?;
    println!("Updated {}: {} → {version}", me.display(), env!("APP_VERSION"));
    Ok(())
}

/// Puts the downloaded `flow` at `me` once it has run here, and returns its version. One that
/// doesn't start (built against a newer glibc than this machine's, say) is thrown away: it would
/// leave no working `flow`, and so no `flow update` to undo it with.
fn install(tmp: &Path, me: &Path) -> anyhow::Result<String> {
    let tried =
        crate::sys::set_mode(tmp, 0o755).and_then(|_| std::process::Command::new(tmp).arg("--version").output());
    let version = match &tried {
        Ok(out) if out.status.success() => {
            String::from_utf8_lossy(&out.stdout).trim().strip_prefix("flow ").map(str::to_owned)
        }
        _ => None,
    };
    let Some(version) = version else {
        let _ = std::fs::remove_file(tmp);
        let why = match tried {
            Ok(out) => String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            Err(e) => e.to_string(),
        };
        bail!("the server's flow doesn't run on this machine, so this one stays: {why}");
    };
    crate::sys::replace_program(tmp, me)?;
    Ok(version)
}

fn client_text(client: &Client, path: &str) -> anyhow::Result<String> {
    let tmp = tempfile::NamedTempFile::new()?;
    client.download(path, tmp.path())?;
    Ok(std::fs::read_to_string(tmp.path())?)
}

/// `flow token create project <project> [--file]`, `consultant`; list; revoke; rotate.
pub fn token_create(
    config_path: &Path,
    args: &ClientArgs,
    kind: &str,
    project: Option<&str>,
    name: Option<&str>,
    file: Option<&Path>,
) -> anyhow::Result<()> {
    let client = Client::new(config_path, args)?;
    let kind = if kind == "consultant" { "admin" } else { kind };
    let result = approve(
        &client,
        "token_create",
        json!({"kind": kind, "project": project.unwrap_or(""), "name": name.unwrap_or("")}),
    )?;
    hand_over_token(&result, file)
}

fn hand_over_token(result: &Value, file: Option<&Path>) -> anyhow::Result<()> {
    let token = result["token"].as_str().context("the server sent no token")?;
    match file {
        Some(f) => {
            write_secret(f, token)?;
            println!(
                "Token {} ({}) written to {} (only you can read it).",
                result["id"],
                result["name"].as_str().unwrap_or(""),
                f.display()
            );
        }
        None => {
            println!("{token}");
            eprintln!(
                "Token {} ({}): shown once; AgentFlow keeps only its hash.",
                result["id"],
                result["name"].as_str().unwrap_or("")
            );
        }
    }
    Ok(())
}

pub fn token_list(config_path: &Path, args: &ClientArgs) -> anyhow::Result<()> {
    let client = Client::new(config_path, args)?;
    let list = client.get("/api/tokens")?;
    for t in list["tokens"].as_array().cloned().unwrap_or_default() {
        if !t["revoked_at"].is_null() {
            continue;
        }
        println!(
            "{:>4}  {:<8} {:<28} {:<14} …{}",
            t["id"],
            t["kind"].as_str().unwrap_or(""),
            t["name"].as_str().unwrap_or(""),
            t["project"].as_str().unwrap_or("-"),
            t["hint"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

pub fn token_revoke(config_path: &Path, args: &ClientArgs, id: i64) -> anyhow::Result<()> {
    let client = Client::new(config_path, args)?;
    approve(&client, "token_revoke", json!({"id": id}))?;
    println!("Token {id} is revoked.");
    Ok(())
}

pub fn token_rotate(config_path: &Path, args: &ClientArgs, id: i64, file: Option<&Path>) -> anyhow::Result<()> {
    let client = Client::new(config_path, args)?;
    let result = approve(&client, "token_rotate", json!({"id": id}))?;
    hand_over_token(&result, file)
}

pub fn project_add(config_path: &Path, args: &ClientArgs, slug: &str, name: &str) -> anyhow::Result<()> {
    let client = Client::new(config_path, args)?;
    approve(&client, "project_add", json!({"slug": slug, "name": name}))?;
    println!("Project {slug} added.");
    Ok(())
}

pub fn project_list(config_path: &Path, args: &ClientArgs) -> anyhow::Result<()> {
    let client = Client::new(config_path, args)?;
    let list = client.get("/api/projects")?;
    for p in list["projects"].as_array().cloned().unwrap_or_default() {
        println!(
            "{:<16} {:<24} {:<8} {}",
            p["slug"].as_str().unwrap_or(""),
            p["name"].as_str().unwrap_or(""),
            p["status"].as_str().unwrap_or(""),
            p["checkout"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

pub fn import_prs(config_path: &Path, args: &ClientArgs, project: &str, range: &str) -> anyhow::Result<()> {
    let (from, to) = range
        .split_once(['-', '–'])
        .and_then(|(a, b)| {
            Some((
                a.trim().trim_start_matches('#').parse::<i64>().ok()?,
                b.trim().trim_start_matches('#').parse::<i64>().ok()?,
            ))
        })
        .context("give a range of PR numbers, e.g. 300-374")?;
    let client = Client::new(config_path, args)?;
    let r = approve(&client, "import_prs", json!({"project": project, "from": from, "to": to}))?;
    println!(
        "Imported {} PRs into {project}; {} task links by branch.",
        r["imported"].as_array().map(Vec::len).unwrap_or(0),
        r["linked"]
    );
    Ok(())
}

/// The sockets a running server may listen on for `flow server add-passkey`: a system install's,
/// then a user install's (on a Mac, in each user's home).
#[cfg(unix)]
fn admin_sockets() -> Vec<PathBuf> {
    let mut v = vec![PathBuf::from(crate::config::SYSTEM_ADMIN_SOCKET)];
    let (dir, socket) = if cfg!(target_os = "macos") {
        ("/Users", crate::config::MAC_USER_ADMIN_SOCKET)
    } else {
        ("/run/user", "agentflow/admin.sock")
    };
    if let Ok(rd) = std::fs::read_dir(dir) {
        let mut users: Vec<PathBuf> = rd.flatten().map(|e| e.path().join(socket)).collect();
        users.sort();
        v.extend(users);
    }
    v
}

/// The server runs on Linux and macOS only.
#[cfg(not(unix))]
fn admin_request(_: Option<&Path>, _: Value) -> anyhow::Result<Value> {
    bail!("no AgentFlow server runs on Windows: use this on the server's own machine")
}

/// Asks the server on this machine over its local socket, which only root may use (D-273, D-274).
#[cfg(unix)]
fn admin_request(socket: Option<&Path>, req: Value) -> anyhow::Result<Value> {
    use std::io::{BufRead, BufReader};
    let candidates = match socket {
        Some(s) => vec![s.to_path_buf()],
        None => admin_sockets(),
    };
    let mut tried = Vec::new();
    for path in candidates {
        let mut stream = match std::os::unix::net::UnixStream::connect(&path) {
            Ok(s) => s,
            Err(e) => {
                if path.exists() {
                    tried.push(format!("{}: {e}", path.display()));
                }
                continue;
            }
        };
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        writeln!(stream, "{req}")?;
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line)?;
        let v: Value = serde_json::from_str(&line).context("a broken answer from the server")?;
        if let Some(e) = v["error"].as_str() {
            bail!("{}", printable(e));
        }
        // Say which server answered: another user's socket can answer too, and root should see
        // whose it was (the security review).
        let owner = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&path)?);
        eprintln!("(the AgentFlow server at {}, run by uid {owner})", path.display());
        return Ok(v);
    }
    if tried.is_empty() {
        bail!("no AgentFlow server is running on this machine (no admin socket found)");
    }
    bail!("couldn't reach the server's socket: {} (run it with sudo)", tried.join("; "))
}

/// A string from the server, without control characters (it's printed on root's terminal).
fn printable(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// A field of the server's answer, printable.
fn field(v: &Value, k: &str) -> String {
    printable(v[k].as_str().unwrap_or(""))
}

/// "15 minutes" when it's that, otherwise "until Wed 2 Dec 15:40".
fn works_until(v: &Value) -> String {
    let at = v["expires_at"].as_i64().unwrap_or(0);
    let left = at - crate::util::now_ms();
    if left <= 16 * 60_000 {
        "for 15 minutes".into()
    } else {
        let tz = crate::tz::Tz::default();
        format!("until {} {}", tz.day_label(at).split(' ').next().unwrap_or(""), tz.short(at))
    }
}

/// `sudo flow server setup`: a link that makes the admin, or makes the admin anew when they lost
/// their passkeys (their passkeys go and their browsers are signed out when it's used).
pub fn server_setup(socket: Option<&Path>) -> anyhow::Result<()> {
    let status = admin_request(socket, json!({"request": "status"}))?;
    let at = status["url"].as_str().unwrap_or("this server").to_owned();
    let mut confirm = String::new();
    if let Some(admin) = status["admin"].as_object() {
        let name = printable(admin["name"].as_str().unwrap_or("the admin"));
        let others = status["people"].as_i64().unwrap_or(1) - 1;
        println!(
            "This AgentFlow already has an admin: {name} ({} passkey{}, {} signed-in browser{}).",
            admin["passkeys"],
            if admin["passkeys"] == 1 { "" } else { "s" },
            admin["browsers"],
            if admin["browsers"] == 1 { "" } else { "s" }
        );
        println!("Setting it up again makes the admin anew: when the link is used, {name}'s passkeys,");
        println!("unused links and devices' notifications are removed and their browsers signed out.");
        // The tokens the admin approved go too (the second review): whoever lost the passkeys'
        // browser could have approved them.
        let cut: Vec<String> = admin
            .get("tokens")
            .and_then(|t| t.as_array())
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str())
            .map(printable)
            .collect();
        if !cut.is_empty() {
            println!("What {name} approved stops working too, and has to be connected again:");
            for t in &cut {
                println!("  {t}");
            }
        }
        println!("Projects, records and the {others} other {} stay.", if others == 1 { "person" } else { "people" });
        let prompt =
            if admin["username"].is_string() { "Type the admin's username to go on" } else { "Type yes to go on" };
        confirm = ask(prompt, "")?;
    } else {
        println!("AgentFlow at {at} has no admin yet.");
    }
    let v = admin_request(socket, json!({"request": "setup", "confirm": confirm}))?;
    if v["again"].as_bool() == Some(true) {
        println!("Open this link to make a new passkey for the admin.");
    } else {
        println!("Open this link to make the admin account and its first passkey.");
    }
    println!("It works once, {}:", works_until(&v));
    println!("  {}", field(&v, "url"));
    if v["again"].as_bool() != Some(true) {
        println!("Then you pick your username, email and icon.");
    }
    Ok(())
}

/// `sudo flow server invite`: a link for someone new, from the admin; it works once, for 7 days.
pub fn server_invite(socket: Option<&Path>) -> anyhow::Result<()> {
    let v = admin_request(socket, json!({"request": "invite"}))?;
    println!("Send this link to the person you're inviting.");
    println!("It works once, {}:", works_until(&v));
    println!("  {}", field(&v, "url"));
    println!("They make a passkey there and pick their name and icon.");
    println!("Settings › People lists it until it's used, with Withdraw.");
    Ok(())
}

/// `sudo flow server add-device [username]`: a link that adds a passkey for a new device to that
/// person's account (the admin's if no one is named).
pub fn server_add_device(socket: Option<&Path>, username: Option<&str>) -> anyhow::Result<()> {
    let v = admin_request(socket, json!({"request": "add_device", "username": username.unwrap_or("")}))?;
    let who = field(&v, "person");
    let admin = if v["admin"].as_bool() == Some(true) { " (the admin)" } else { "" };
    println!("Open this link on the new device to add a passkey to {who}{admin}.");
    println!("It works once, {}:", works_until(&v));
    println!("  {}", field(&v, "url"));
    if username.is_none() {
        println!("For someone else: sudo flow server add-device <username>");
    }
    Ok(())
}

/// Asks a question on the terminal; Enter takes the default.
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

/// Reads a line without showing it (the setup code).
fn ask_hidden(question: &str) -> anyhow::Result<String> {
    crate::sys::without_echo(|| ask(question, ""))
}

/// The GitHub repository of a folder's `origin`, as owner/name, if it's on GitHub.
fn github_repo(folder: &Path) -> Option<String> {
    let out =
        std::process::Command::new("git").arg("-C").arg(folder).args(["remote", "get-url", "origin"]).output().ok()?;
    let url = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let rest = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("git@github.com:"))
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))?;
    let repo = rest.trim_end_matches('/').trim_end_matches(".git").to_owned();
    crate::projects::looks_like_repo(&repo).then_some(repo)
}

/// "speculum-tool" → "Speculum Tool"
fn title_of(name: &str) -> String {
    name.split(['-', '_', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `flow project setup [folder]` (the owner, 2026-11-13): sets a project up in this folder (or the
/// one given), with a setup code from its page, or, with none, creates it (with the owner's
/// approval). Writes the folder's git repository, the project's token, the agent's first memory
/// note and its Claude Code setup, tells the server where it lies, and sends the folder's earlier
/// conversations once. Running it again changes nothing that's there and sends nothing twice.
pub fn project_setup(
    config_path: &Path,
    args: &ClientArgs,
    folder: Option<PathBuf>,
    code: Option<String>,
    name: Option<String>,
) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    let cwd = std::env::current_dir()?;
    let folder = match folder {
        Some(f) if f.is_absolute() => f,
        Some(f) => cwd.join(f),
        None => cwd,
    };
    let home = crate::util::home_dir();
    if folder == home || [".config", ".claude", ".local", ".ssh"].iter().any(|d| folder.starts_with(home.join(d))) {
        bail!("{} can't be a project's folder; use one of its own, e.g. ~/speculum", folder.display());
    }
    let interactive = std::io::stdin().is_terminal();
    // Set up before: refresh what's there, with the token it has; nothing new is created.
    let setup = match code {
        Some(_) => None,
        None => {
            let server = server_url(config_path, args).ok();
            check_setup(&folder, &token_dirs(config_path), server.as_deref()).unwrap_or_else(|why| {
                eprintln!("{}", crate::ui::note(&format!("· {}'s settings weren't used: {why}", folder.display())));
                None
            })
        }
    };
    if let Some((url, token)) = setup
        && let Ok(st) = Client::with_token(&url, &token).get("/api/status")
        && st["who"]["kind"] == "project"
    {
        let slug = s(&st["who"]["name"]);
        // The settings are the folder's own word (a cloned repository may bring them, naming
        // another project's token file here): the server says where that project is set up.
        // Anywhere else, its token isn't given to this folder's agent unasked (T-181).
        let checkout = Client::with_token(&url, &token)
            .get("/api/projects")
            .ok()
            .and_then(|v| {
                v["projects"].as_array()?.iter().find(|p| p["slug"] == slug.as_str()).map(|p| s(&p["checkout"]))
            })
            .unwrap_or_default();
        if !same_folder(&checkout, &folder) {
            let what = format!(
                "{}'s settings name {slug}'s token, but {slug} is set up in {}",
                folder.display(),
                if checkout.is_empty() { "no folder yet" } else { checkout.as_str() }
            );
            if !interactive {
                bail!(
                    "{what}. Not set up here as {slug}: run flow project setup in a terminal to confirm it, or with a setup code from the project's page"
                );
            }
            let answer = ask(&format!("{what}. Set this folder up as {slug} too? (y/n)"), "n")?;
            if !matches!(answer.to_lowercase().as_str(), "y" | "yes") {
                bail!("left as it is");
            }
        }
        println!("{} is set up already as {slug} on {url}; refreshing its setup.", folder.display());
        // The name its hooks give the session stays (Imaginarium's agent, 2026-11-18: a refresh
        // had turned "--session Imaginarium" into the slug).
        let name = session_name(&folder).unwrap_or_else(|| slug.clone());
        return finish_setup(&folder, &url, &slug, &name, &token, &machine_name());
    }
    let code = match code {
        Some(c) => c,
        None if interactive => ask_hidden("Setup code (or press Enter to create a new project)")?,
        None => String::new(),
    };
    let machine = machine_name();
    let (url, slug, project_name, token) = if !code.trim().is_empty() {
        let url = match &args.url {
            Some(u) => u.clone(),
            None => server_url(config_path, args)
                .context("which server? pass --url <server> (the page shows the command)")?,
        };
        let got = Client::anonymous(&url)
            .post_json("/api/setup/redeem", &json!({"code": code.trim(), "machine": machine}))?;
        (url, s(&got["project"]), s(&got["name"]), s(&got["token"]))
    } else {
        let client = Client::new(config_path, args)
            .context("creating a project needs a connected machine: flow connect <server> first")?;
        let base = folder.file_name().and_then(|n| n.to_str()).unwrap_or("project");
        let default = title_of(base);
        let project_name = match name {
            Some(n) => n,
            None if interactive => {
                ask(&format!("New project \"{}\": name", crate::onboard::slug_for(&default)), &default)?
            }
            None => default,
        };
        let slug = crate::onboard::slug_for(&project_name);
        let repo = github_repo(&folder).unwrap_or_default();
        let got = approve(
            &client,
            "project_create",
            json!({"name": project_name, "slug": slug, "folder": folder.display().to_string(), "repo": repo}),
        )?;
        eprintln!("{}", crate::ui::ok("approved"));
        (client.base.clone(), s(&got["project"]), s(&got["name"]), s(&got["token"]))
    };
    if token.is_empty() || slug.is_empty() {
        bail!("the server sent no project or token");
    }
    println!("{project_name} ({slug}) on {url}");
    finish_setup(&folder, &url, &slug, &project_name, &token, &machine)
}

/// The server and token file a folder's setup names (`.claude/settings.local.json`), unchecked.
fn named_setup(folder: &Path) -> Option<(String, PathBuf)> {
    let text = std::fs::read_to_string(folder.join(".claude/settings.local.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let token_file = v["env"]["AGENTFLOW_TOKEN_FILE"].as_str()?;
    // Set up before AGENTFLOW_URL was written there: the MCP server's address says it.
    let url = match v["env"]["AGENTFLOW_URL"].as_str() {
        Some(u) => u.to_owned(),
        None => {
            let mcp: Value = serde_json::from_str(&std::fs::read_to_string(folder.join(".mcp.json")).ok()?).ok()?;
            mcp["mcpServers"]["agentflow"]["url"].as_str()?.trim_end_matches('/').trim_end_matches("/mcp").to_owned()
        }
    };
    Some((url, PathBuf::from(token_file)))
}

/// Where this machine keeps its projects' tokens: flow's own folder, and the server's when this
/// machine has its config (a project made on the server's page).
pub(crate) fn token_dirs(config_path: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![expand_home("~/.config/agentflow/tokens")];
    if config_path.exists()
        && let Ok(c) = crate::config::Config::load(config_path)
    {
        dirs.push(c.token_dir());
    }
    dirs
}

/// The server and token of a folder's setup, when it's this machine's own: the token file is one
/// of this machine's project tokens (in one of `token_dirs`, holding an AgentFlow token), and the
/// server is the one this machine uses (`server`: `--url`, else the one it's connected to). A
/// folder's settings are anyone's (a cloned repository may commit them): unchecked, they'd pick
/// any one-line file to send as a token, and any server to send it to (T-181). Ok(None) when the
/// folder names no setup; Err says why the one it names isn't used.
fn check_setup(
    folder: &Path,
    token_dirs: &[PathBuf],
    server: Option<&str>,
) -> Result<Option<(String, String)>, String> {
    let Some((url, file)) = named_setup(folder) else { return Ok(None) };
    let url = url.trim_end_matches('/');
    match server.map(|s| s.trim_end_matches('/')) {
        Some(s) if s == url => {}
        Some(s) => return Err(format!("they name the server {url}, not {s}")),
        None => {
            return Err(format!(
                "they name the server {url}, and this machine isn't connected; pass --url {url} if it's yours"
            ));
        }
    }
    let ours = std::fs::canonicalize(&file).is_ok_and(|f| {
        token_dirs.iter().filter_map(|d| std::fs::canonicalize(d).ok()).any(|d| f.parent() == Some(d.as_path()))
    });
    if !ours {
        return Err(format!("{} isn't one of this machine's AgentFlow tokens", file.display()));
    }
    let token = crate::cli::read_token(&file).map_err(|e| format!("{e:#}"))?;
    // A folder is a project's: its settings never pick the consultant's token, or a machine's or
    // a builder's, which may lie in a token folder too.
    if !token.starts_with("af_prj_") {
        return Err(format!("{} isn't a project's token", file.display()));
    }
    Ok(Some((url.to_owned(), token)))
}

/// Is `folder` where the server says the project is set up (its checkout)?
fn same_folder(checkout: &str, folder: &Path) -> bool {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_owned());
    !checkout.trim().is_empty() && real(&expand_home(checkout.trim())) == real(folder)
}

/// The server and token of a folder's setup, when it's this machine's own (see [`check_setup`]).
pub(crate) fn existing_setup(folder: &Path, token_dirs: &[PathBuf], server: Option<&str>) -> Option<(String, String)> {
    check_setup(folder, token_dirs, server).ok().flatten()
}

/// The session name a folder's AgentFlow hooks give (`flow hello --session <name>`), if they do.
fn session_name(folder: &Path) -> Option<String> {
    let text = std::fs::read_to_string(folder.join(".claude/settings.local.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    session_name_in(&v)
}

fn session_name_in(v: &Value) -> Option<String> {
    let groups = v["hooks"]["SessionStart"].as_array()?;
    let command = groups
        .iter()
        .flat_map(|g| g["hooks"].as_array().into_iter().flatten())
        .filter_map(|h| h["command"].as_str())
        .find(|c| c.contains(" hello ") && c.contains(" --session "))?;
    let rest: Vec<char> = command.split(" --session ").nth(1)?.chars().collect();
    // One shell word, as onboard::shell_word writes it: plain, or in single quotes with '\'' for a
    // quote inside.
    let (mut name, mut i) = (String::new(), 0);
    while i < rest.len() {
        match rest[i] {
            '\'' => {
                i += 1;
                while i < rest.len() && rest[i] != '\'' {
                    name.push(rest[i]);
                    i += 1;
                }
                i += 1;
            }
            '\\' if i + 1 < rest.len() => {
                name.push(rest[i + 1]);
                i += 2;
            }
            c if c.is_whitespace() => break,
            c => {
                name.push(c);
                i += 1;
            }
        }
    }
    (!name.is_empty()).then_some(name)
}

/// The local part of a setup: folder, git, token file, first note, Claude Code setup; then where
/// it lies, and the folder's earlier conversations (only what the server doesn't have yet).
fn finish_setup(
    folder: &Path,
    url: &str,
    slug: &str,
    project_name: &str,
    token: &str,
    machine: &str,
) -> anyhow::Result<()> {
    // The slug is the server's answer; it names the token's file and goes into the hooks.
    crate::projects::check_slug(slug)?;
    let p = crate::onboard::NewProject { name: project_name.to_owned(), slug: slug.to_owned(), ..Default::default() };
    let token_dir = expand_home("~/.config/agentflow/tokens");
    let outcome = crate::onboard::create_files(&p, folder, token, &token_dir, &crate::sync::transcripts_root(), url)?;
    for step in &outcome.steps {
        println!("  ✓ {step}");
    }
    let client = Client::with_token(url, token);
    client.post_json("/api/setup/done", &json!({"folder": folder.display().to_string(), "machine": machine}))?;
    // The handbook: a copy on this machine, and Claude Code's global CLAUDE.md including it (the
    // owner, 2026-11-18, D-209).
    match crate::cli::sync_handbook(&client) {
        Ok(_) => println!("  ✓ the handbook's copy is in {}", crate::cli::handbook_dir().display()),
        Err(e) => println!("  ! the handbook's copy wasn't made: {e:#}"),
    }
    if crate::cli::handbook_dir().join("CLAUDE.md").exists() {
        match include_handbook(&crate::util::home_dir()) {
            Ok(Some(what)) => println!("  ✓ {what}"),
            Ok(None) => {}
            Err(e) => println!("  ! ~/.claude/CLAUDE.md wasn't changed: {e:#}"),
        }
    }
    let (n, _) = crate::sync::session_count(folder);
    if n > 0 {
        let files = crate::sync::conversations(folder);
        let calls = crate::sync::send(&client.with_timeout(Duration::from_secs(300)), &files)?;
        let plural = if n == 1 { "conversation" } else { "conversations" };
        if calls > 0 {
            println!("  ✓ sent the folder's {n} earlier {plural} to AgentFlow ({calls} calls it didn't have)");
        } else {
            println!("  ✓ AgentFlow has the folder's {n} earlier {plural} already");
        }
        println!();
        println!("This folder already has {n} Claude Code conversation{}.", if n == 1 { "" } else { "s" });
        println!("If its agent keeps the project's plans, decisions or tasks in its own files,");
        println!("you can now tell it to move them into AgentFlow.");
    }
    println!();
    println!("The project has been set up.");
    Ok(())
}

/// Makes `~/.claude/CLAUDE.md` include the handbook's copy: a line including the old ai-handbook
/// checkout's CLAUDE.md is replaced, else the include is added. Says what it did; None when it
/// was so already.
pub fn include_handbook(home: &Path) -> anyhow::Result<Option<String>> {
    let path = home.join(".claude/CLAUDE.md");
    let line = format!("@{}", crate::cli::handbook_dir().join("CLAUDE.md").display());
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let Some(new) = with_handbook_include(&text, &line) else { return Ok(None) };
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&path, &new)?;
    Ok(Some(if text.contains("ai-handbook/CLAUDE.md") {
        "~/.claude/CLAUDE.md includes the handbook from AgentFlow's copy now, instead of ~/ai-handbook".to_owned()
    } else {
        "~/.claude/CLAUDE.md includes the handbook now".to_owned()
    }))
}

/// The text with the handbook's include in it, or None when it has it already.
fn with_handbook_include(text: &str, line: &str) -> Option<String> {
    if text.lines().any(|l| l.trim() == line) {
        return None;
    }
    let mut replaced = false;
    let mut out: Vec<String> = text
        .lines()
        .map(|l| {
            let t = l.trim();
            if !replaced && t.starts_with('@') && t.ends_with("ai-handbook/CLAUDE.md") {
                replaced = true;
                line.to_owned()
            } else {
                l.to_owned()
            }
        })
        .collect();
    if !replaced {
        if out.last().is_some_and(|l| !l.trim().is_empty()) {
            out.push(String::new());
        }
        out.push(line.to_owned());
    }
    Some(out.join("\n") + "\n")
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T-181: a folder's own settings can't pick the file sent as a token, or the server it goes to.
    #[test]
    fn a_foreign_setup_cannot_pick_the_token_or_server() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join("tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        std::fs::write(tokens.join("app.token"), "af_prj_x\n").unwrap();
        std::fs::write(tokens.join("gh.token"), "ghp_not_an_agentflow_token\n").unwrap();
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, "af_dev_the_machines_own\n").unwrap();
        let folder = dir.path().join("app");
        std::fs::create_dir_all(folder.join(".claude")).unwrap();
        let set = |file: &Path, url: &str| {
            let v = json!({"env": {"AGENTFLOW_TOKEN_FILE": file, "AGENTFLOW_URL": url}});
            std::fs::write(folder.join(".claude/settings.local.json"), v.to_string()).unwrap();
        };
        // From a subfolder too, as Client::for_project looks (every folder upwards).
        let dirs = [tokens.clone()];
        let found =
            |server: Option<&str>| folder.join("a/b").ancestors().find_map(|d| existing_setup(d, &dirs, server));
        let (ours, theirs) = ("https://flow.example", "https://attacker.example");
        // This machine's own: a project token from its token folder, for the server it uses.
        set(&tokens.join("app.token"), ours);
        assert_eq!(found(Some(ours)), Some((ours.to_owned(), "af_prj_x".to_owned())));
        assert_eq!(found(None), None, "not connected anywhere");
        // Another server: not even this machine's own token goes there.
        set(&tokens.join("app.token"), theirs);
        assert_eq!(found(Some(ours)), None);
        // Any other file, even with the server it names.
        set(&secret, theirs);
        assert_eq!(found(Some(theirs)), None, "a file outside the token folder was read");
        set(&tokens.join("../secret.txt"), ours);
        assert_eq!(found(Some(ours)), None);
        set(&tokens.join("gh.token"), ours);
        assert_eq!(found(Some(ours)), None, "a file that isn't an AgentFlow token was read");
        // Review of #194, item 5: nor a token of the token folder that isn't a project's.
        for (file, token) in [("consultant.token", "af_adm_x"), ("builder.token", "af_bld_x"), ("token", "af_dev_x")] {
            std::fs::write(tokens.join(file), format!("{token}\n")).unwrap();
            set(&tokens.join(file), ours);
            assert_eq!(found(Some(ours)), None, "{file} was picked by a folder's settings");
        }
    }

    /// Review of #194, item 5: a refresh goes on unasked only in the folder the server knows as
    /// the project's.
    #[test]
    fn a_refresh_is_for_the_projects_own_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (app, other) = (dir.path().join("app"), dir.path().join("cloned"));
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let checkout = app.display().to_string();
        assert!(same_folder(&checkout, &app));
        assert!(same_folder(&format!("{checkout}/"), &dir.path().join("cloned/../app")));
        assert!(!same_folder(&checkout, &other));
        assert!(!same_folder("", &app), "a project without a folder yet");
    }

    #[test]
    fn a_refresh_keeps_the_session_name() {
        let hooks = |cmd: &str| {
            json!({"hooks": {"SessionStart": [{"hooks": [
                {"type": "command", "command": "/x/flow hello --doc --token-file t"},
                {"type": "command", "command": cmd}]}]}})
        };
        let name = |cmd: &str| session_name_in(&hooks(cmd));
        assert_eq!(name("/x/flow hello --no-doc --session Imaginarium --token-file t").as_deref(), Some("Imaginarium"));
        assert_eq!(name("/x/flow hello --no-doc --session 'Cold Trace' --token-file t").as_deref(), Some("Cold Trace"));
        assert_eq!(name(r"/x/flow hello --no-doc --session 'it'\''s' --token-file t").as_deref(), Some("it's"));
        assert_eq!(session_name_in(&json!({})), None);
    }

    #[test]
    fn an_update_that_doesnt_start_here_keeps_the_old_flow() {
        let dir = tempfile::tempdir().unwrap();
        let (me, tmp) = (dir.path().join("flow"), dir.path().join(".flow.update"));
        std::fs::write(&me, "the old flow").unwrap();
        std::fs::write(&tmp, "#!/bin/sh\necho 'flow: version GLIBC_2.44 not found' >&2\nexit 1\n").unwrap();
        let err = install(&tmp, &me).unwrap_err().to_string();
        assert!(err.contains("GLIBC_2.44"), "{err}");
        assert_eq!(std::fs::read_to_string(&me).unwrap(), "the old flow");
        assert!(!tmp.exists(), "the download is thrown away");
        // One that runs takes its place.
        std::fs::write(&tmp, "#!/bin/sh\necho 'flow 0.9.1'\n").unwrap();
        assert_eq!(install(&tmp, &me).unwrap(), "0.9.1");
        assert!(std::fs::read_to_string(&me).unwrap().contains("flow 0.9.1") && !tmp.exists());
    }

    #[test]
    fn the_handbook_include_replaces_the_old_one_or_is_added_once() {
        let line = "@/home/u/.local/share/agentflow/handbook/CLAUDE.md";
        let old = "@/home/u/ai-handbook/CLAUDE.md\n";
        assert_eq!(with_handbook_include(old, line).unwrap(), format!("{line}\n"));
        let other = "# Mine\n\nBe brief.\n";
        assert_eq!(with_handbook_include(other, line).unwrap(), format!("# Mine\n\nBe brief.\n\n{line}\n"));
        assert_eq!(with_handbook_include(&format!("{line}\n"), line), None, "once");
        assert_eq!(with_handbook_include("", line).unwrap(), format!("{line}\n"));
    }

    /// `flow status` names the server's loops that stopped, hang or panicked; the rest is one line.
    #[test]
    fn flow_status_names_the_loops_that_are_wrong() {
        let loops = json!([
            {"name": "GitHub poller", "quiet_s": 20, "late": false, "stopped": false, "panics": 2},
            {"name": "admin socket", "quiet_s": 0, "late": false, "stopped": true, "panics": 0},
            {"name": "archiver", "quiet_s": 600, "late": false, "stopped": false, "panics": 0},
            {"name": "usage", "quiet_s": 10800, "late": true, "stopped": false, "panics": 0},
        ]);
        let wrong = loops_wrong(loops.as_array().unwrap());
        assert_eq!(
            wrong,
            [
                (false, "GitHub poller: started again after 2 panic(s); see the Log".to_owned()),
                (true, "admin socket: stopped (the server's log says why)".to_owned()),
                (true, "usage: no round for 3 h".to_owned()),
            ]
        );
    }
}
