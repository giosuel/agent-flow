//! The consultant, run by the server (the owner, 2026-11-13: "the consultant should be managed by
//! the agentflow server. no setup, nothing. it just runs together with the server"): switched on
//! and off in Settings; a Claude Code session with Remote Control in tmux ("so i can access it
//! directly", "a link to the claude.ai remote control session", "no input field"), in its own folder
//! in the data folder, as the server's user, on Opus 5.5. Agents reach it with SendMessage as
//! before. Turning it on needs a claude.ai login of the server's user and fails with an error
//! otherwise.
//!
//! Its permissions: AgentFlow's tools are allowed; shell commands and edits ask, and the owner
//! answers in tmux or on claude.ai. Otherwise any agent could have it run commands as the
//! server's user by messaging it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::json;

use crate::auth::{self, TokenKind};
use crate::q;
use crate::sql::Conn;

/// Its tmux session, and the name it has in Remote Control (agents message it by this name).
pub const TMUX: &str = "agentflow-consultant";
pub const NAME: &str = "AgentFlow Consultant";
pub const MODEL: &str = "claude-opus-5-5";

pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("consultant")
}

/// Its tmux server's socket, in its folder: the service may have a /tmp of its own, where the
/// owner's shell wouldn't find tmux's usual socket.
pub fn tmux_socket(data_dir: &Path) -> PathBuf {
    dir(data_dir).join("tmux.sock")
}

/// The owner's command to reach it directly.
pub fn attach_command(data_dir: &Path) -> String {
    format!("tmux -S {} attach -t {TMUX}", tmux_socket(data_dir).display())
}

/// The server's own home: the consultant runs as the server's user, whose home isn't the agents'
/// (`crate::util::home_dir` is the agents' when `agents_home` is set).
pub fn own_home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// Where Claude Code keeps the server's user's config: `CLAUDE_CONFIG_DIR`, else the home.
fn claude_config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The consultant's conversations live with the server's user's Claude Code.
pub fn transcripts_root() -> PathBuf {
    claude_config_dir().unwrap_or_else(|| own_home().join(".claude")).join("projects")
}

/// Claude Code's own state file of the server's user (it keeps folder trust there).
pub fn claude_json() -> PathBuf {
    match claude_config_dir() {
        Some(d) => d.join(".claude.json"),
        None => own_home().join(".claude.json"),
    }
}

/// Claude Code: on PATH, else where its installer puts it (a service's PATH is short).
pub fn claude_program() -> PathBuf {
    let home = own_home();
    let on_path = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).map(|d| d.join("claude")).find(|c| c.is_file()))
        .unwrap_or_default();
    on_path
        .or_else(|| {
            [home.join(".local/bin/claude"), home.join(".claude/local/claude"), PathBuf::from("/usr/local/bin/claude")]
                .into_iter()
                .find(|c| c.is_file())
        })
        .unwrap_or_else(|| PathBuf::from("claude"))
}

async fn setting(c: &mut Conn, key: &str) -> anyhow::Result<Option<String>> {
    q!("SELECT value FROM settings WHERE name = ?1", key).opt_one(c).await
}

async fn set_setting(c: &mut Conn, key: &str, value: &str) -> anyhow::Result<()> {
    q!(
        "INSERT INTO settings (name, value) VALUES (?1, ?2) ON CONFLICT (name) DO UPDATE SET value = excluded.value",
        key,
        value
    )
    .exec(c)
    .await?;
    Ok(())
}

pub async fn is_on(c: &mut Conn) -> anyhow::Result<bool> {
    Ok(setting(c, "consultant.on").await?.as_deref() == Some("1"))
}

pub async fn set_on(c: &mut Conn, on: bool) -> anyhow::Result<()> {
    set_setting(c, "consultant.on", if on { "1" } else { "0" }).await
}

/// A conversation to continue on its first start (the session moved in from the consultant that
/// ran by itself before).
pub async fn resume_first(c: &mut Conn) -> anyhow::Result<Option<String>> {
    setting(c, "consultant.resume").await
}

pub async fn set_resume_first(c: &mut Conn, session: &str) -> anyhow::Result<()> {
    set_setting(c, "consultant.resume", session).await
}

/// Its one token: a new one each time it's set up; any other consultant token is revoked.
pub async fn new_token(c: &mut Conn) -> anyhow::Result<String> {
    let mut tx = crate::sql::tx(c).await?;
    q!(
        "UPDATE tokens SET revoked_at = ?1 WHERE kind = 'admin' AND name = ?2 AND revoked_at IS NULL",
        crate::util::now_ms(),
        NAME
    )
    .exec(&mut tx)
    .await?;
    let (_, secret) = auth::create_token(&mut tx, TokenKind::Admin, NAME, None).await?;
    tx.commit().await?;
    Ok(secret)
}

/// Is the server's user signed in to claude.ai (needed for Remote Control)?
pub async fn login_ok() -> anyhow::Result<()> {
    let out = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::process::Command::new(claude_program()).args(["auth", "status", "--json"]).kill_on_drop(true).output(),
    )
    .await
    .context("claude auth status took too long")?
    .context("Claude Code isn't installed for the server's user (claude)")?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    if v["loggedIn"].as_bool() != Some(true) || v["authMethod"].as_str() != Some("claude.ai") {
        // The full path: Claude Code installed for the server's user alone isn't on sudo's PATH.
        bail!(
            "the server's user isn't signed in to claude.ai with a subscription (Remote Control needs that). Sign it in once, as the server's user: {0} auth login (e.g. sudo -u agentflow {0} auth login)",
            claude_program().display()
        );
    }
    Ok(())
}

/// Its folder: AgentFlow's MCP server with its token, AgentFlow's tools allowed.
pub fn write_folder(data_dir: &Path, token: &str, public_url: &str, flow: &Path) -> anyhow::Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let d = dir(data_dir);
    std::fs::create_dir_all(d.join(".claude"))?;
    let token_file = d.join("token");
    let tmp = d.join(".token.new");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    writeln!(f, "{token}")?;
    std::fs::rename(&tmp, &token_file)?;
    let mcp = json!({"mcpServers": {"agentflow": {
        "type": "http",
        "url": format!("{}/mcp", public_url.trim_end_matches('/')),
        // Shell words: Claude Code runs it through a shell (08-11).
        "headersHelper": format!(
            "{} mcp-headers --token-file {}",
            crate::onboard::shell_word(&flow.display().to_string()),
            crate::onboard::shell_word(&token_file.display().to_string())
        ),
    }}});
    std::fs::write(d.join(".mcp.json"), serde_json::to_string_pretty(&mcp)? + "\n")?;
    let settings = json!({
        "enabledMcpjsonServers": ["agentflow"],
        "permissions": {"allow": ["mcp__agentflow"]},
        "env": {"AGENTFLOW_TOKEN_FILE": token_file.display().to_string(), "AGENTFLOW_URL": public_url.trim_end_matches('/')},
    });
    std::fs::write(d.join(".claude/settings.local.json"), serde_json::to_string_pretty(&settings)? + "\n")?;
    Ok(d)
}

/// Trusts the consultant's folder for Claude Code, so its first start doesn't wait at the trust
/// question (the owner, 2026-11-17). Claude Code has no setting for this; its documentation says
/// to set `projects["<folder>"].hasTrustDialogAccepted` in `~/.claude.json`. Only when the server
/// runs as a user of its own: then the only Claude Code writing that file is the consultant, and
/// this runs before it starts and only while no Claude Code of this user runs. Only that one key
/// changes; a file it can't read is left alone. Returns whether it wrote.
pub fn trust_folder(folder: &Path) -> anyhow::Result<bool> {
    if claude_running() {
        bail!("a Claude Code of the server's user is running; trust the folder in tmux instead");
    }
    trust_in(&claude_json(), folder)
}

fn trust_in(file: &Path, folder: &Path) -> anyhow::Result<bool> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut v: serde_json::Value = match std::fs::read(file) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| format!("{} isn't JSON; left as it is", file.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
    };
    let key = folder.display().to_string();
    if v["projects"][&key]["hasTrustDialogAccepted"].as_bool() == Some(true) {
        return Ok(false);
    }
    let root = v.as_object_mut().context("~/.claude.json isn't an object; left as it is")?;
    let projects = root.entry("projects").or_insert_with(|| json!({}));
    let entry =
        projects.as_object_mut().context("its projects aren't an object")?.entry(key).or_insert_with(|| json!({}));
    entry
        .as_object_mut()
        .context("the folder's entry isn't an object")?
        .insert("hasTrustDialogAccepted".into(), json!(true));
    let dir = file.parent().context("a folder for it")?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".claude.json.agentflow-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(serde_json::to_string_pretty(&v)?.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, file)?;
    Ok(true)
}

/// Is a Claude Code of this user running (it rewrites ~/.claude.json)?
#[cfg(target_os = "macos")]
fn claude_running() -> bool {
    let me = rustix::process::getuid().as_raw();
    crate::macos::processes().values().any(|p| p.uid == me && p.comm == "claude")
}

/// Is a Claude Code of this user running (it rewrites ~/.claude.json)?
#[cfg(not(target_os = "macos"))]
fn claude_running() -> bool {
    let me = own_uid();
    let Ok(rd) = std::fs::read_dir("/proc") else { return true };
    rd.flatten().any(|e| {
        let p = e.path();
        let mine = std::fs::read_to_string(p.join("status")).ok().is_some_and(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|u| u.parse::<u32>().ok())
                == Some(me)
        });
        mine && std::fs::read_to_string(p.join("comm")).is_ok_and(|c| c.trim() == "claude")
    })
}

#[cfg(not(target_os = "macos"))]
fn own_uid() -> u32 {
    std::fs::metadata("/proc/self").map(|m| std::os::unix::fs::MetadataExt::uid(&m)).unwrap_or(u32::MAX)
}

/// Is it waiting at Claude Code's trust question (its first start in a folder not yet trusted)?
pub async fn waiting_for_trust(data_dir: &Path) -> bool {
    let out = tokio::process::Command::new("tmux")
        .arg("-S")
        .arg(tmux_socket(data_dir))
        .args(["capture-pane", "-p", "-t", TMUX])
        .stderr(std::process::Stdio::null())
        .output()
        .await;
    out.is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("I trust this folder"))
}

pub async fn running(data_dir: &Path) -> bool {
    tokio::process::Command::new("tmux")
        .arg("-S")
        .arg(tmux_socket(data_dir))
        .args(["has-session", "-t", TMUX])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Starts it in tmux: the conversation moved in (once), else the folder's last one, else new.
pub async fn start(data_dir: &Path, folder: &Path, resume: Option<&str>, has_history: bool) -> anyhow::Result<()> {
    let mut cmd = vec![claude_program().display().to_string()];
    match resume {
        Some(id) => cmd.extend(["--resume".into(), id.to_owned()]),
        None if has_history => cmd.push("--continue".into()),
        None => {}
    }
    // The name other sessions find it by (ListAgents, SendMessage) and its title on claude.ai.
    cmd.extend(["--name".into(), NAME.into(), "--remote-control".into(), NAME.into(), "--model".into(), MODEL.into()]);
    let shell = cmd.iter().map(|w| crate::remote::sh_quote(w)).collect::<Vec<_>>().join(" ");
    // In a scope of its own, so restarting AgentFlow's service doesn't end it (systemd stops
    // everything in a service's group); plain when there's no user manager. A Mac has no systemd:
    // launchd ends only a job's own process group when it stops, and tmux's server starts a
    // session of its own, so it outlives a restart there too.
    let tmux_args = |c: &mut tokio::process::Command| {
        // tmux runs the command with $SHELL; a server user made before it had a shell has
        // nologin there, which would end the session at once.
        if std::env::var("SHELL").is_ok_and(|s| s.ends_with("/nologin") || s.ends_with("/false")) {
            c.env("SHELL", "/bin/sh");
        }
        c.arg("tmux")
            .arg("-S")
            .arg(tmux_socket(data_dir))
            .args(["new-session", "-d", "-s", TMUX, "-x", "200", "-y", "50", "-c"])
            .arg(folder)
            .arg(&shell);
    };
    let mut scoped = tokio::process::Command::new("systemd-run");
    scoped.args(["--user", "--scope", "--quiet", "--collect", "--unit", "agentflow-consultant"]);
    tmux_args(&mut scoped);
    let scoped = if cfg!(target_os = "linux") { scoped.output().await.ok() } else { None };
    let out = match scoped {
        Some(o) if o.status.success() => o,
        _ => {
            let mut plain = tokio::process::Command::new("env");
            tmux_args(&mut plain);
            plain.output().await.context("running tmux (is it installed for the server's user?)")?
        }
    };
    if !out.status.success() {
        bail!("tmux: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

pub async fn stop(data_dir: &Path) -> anyhow::Result<()> {
    let _ = tokio::process::Command::new("tmux")
        .arg("-S")
        .arg(tmux_socket(data_dir))
        .args(["kill-session", "-t", TMUX])
        .output()
        .await?;
    Ok(())
}

/// Has it talked in this folder before (Claude Code keeps its conversations by folder)?
pub fn has_history(transcripts: &Path, folder: &Path) -> bool {
    let d = transcripts.join(crate::usage::folder_for(&folder.display().to_string()));
    std::fs::read_dir(d)
        .map(|rd| rd.flatten().any(|e| e.path().extension().is_some_and(|x| x == "jsonl")))
        .unwrap_or(false)
}

/// Its newest claude.ai link (from its own conversations' Remote Control lines).
pub async fn session_link(c: &mut Conn, folder: &Path) -> anyhow::Result<Option<String>> {
    let f = crate::usage::folder_for(&folder.display().to_string());
    let urls = q!("SELECT url FROM remote_sessions WHERE folder = ?1 ORDER BY at DESC LIMIT 20", f)
        .col::<String>(c)
        .await
        .map(|v| v.into_iter().map(anyhow::Ok))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(urls.into_iter().find(|u| crate::usage::is_session_url(u)))
}

/// Reads what's new in its conversations (the server reads no other transcripts when
/// `local_transcripts` is off).
pub async fn ingest(c: &mut Conn, transcripts: &Path, folder: &Path) -> anyhow::Result<usize> {
    let d = transcripts.join(crate::usage::folder_for(&folder.display().to_string()));
    let mut calls = 0;
    for path in crate::usage::transcripts(&d) {
        let (offset, first_at) = crate::usage::file_state(c, &path).await?;
        if let Some(read) = crate::usage::read_new(transcripts, &path, offset, first_at)? {
            calls += crate::usage::store(c, &read).await?;
        }
    }
    Ok(calls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[tokio::test]
    async fn one_token_and_a_folder_that_only_allows_agentflow() {
        let db = Db::open_memory();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_owned();
        db.run(async move |c| {
            let a = super::new_token(c).await?;
            let b = super::new_token(c).await?;
            assert!(auth::token_actor(c, &a, "x").await?.is_none(), "the older one is revoked");
            assert!(auth::token_actor(c, &b, "x").await?.is_some());
            let d = write_folder(&data, &b, "https://flow.example", Path::new("/usr/bin/flow"))?;
            let s = std::fs::read_to_string(d.join(".claude/settings.local.json"))?;
            assert!(s.contains("mcp__agentflow") && !s.contains("Bash"), "{s}");
            let m = std::fs::read_to_string(d.join(".mcp.json"))?;
            assert!(m.contains("mcp-headers --token-file") && !m.contains(&b), "the token stays in its file");
            super::set_on(c, true).await?;
            assert!(super::is_on(c).await?);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[test]
    fn trust_sets_one_key_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        let folder = Path::new("/var/lib/agentflow/consultant");
        // No file yet: made with just the trust.
        assert!(trust_in(&file, folder).unwrap());
        assert!(!trust_in(&file, folder).unwrap(), "already trusted: nothing written");
        std::fs::write(&file, r#"{"oauthAccount": {"x": 1}, "projects": {"/other": {"allowedTools": []}}}"#).unwrap();
        assert!(trust_in(&file, folder).unwrap());
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(v["oauthAccount"]["x"], 1);
        assert!(v["projects"]["/other"]["allowedTools"].is_array());
        assert_eq!(v["projects"]["/var/lib/agentflow/consultant"]["hasTrustDialogAccepted"], true);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::write(&file, "{ broken").unwrap();
        assert!(trust_in(&file, folder).is_err(), "a file it can't read stays as it is");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{ broken");
    }
}
