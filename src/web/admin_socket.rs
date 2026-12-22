//! The server's local door for `sudo flow server setup`, `invite` and `add-device` (the owner,
//! 2026-11-13 and 2026-11-25: D-273, D-274): a Unix socket only root may use. Whoever can do that
//! has the machine, which is the proof left when every passkey is lost; agents (another user, no
//! sudo) can't. Each link is logged and announced with a push notification, so one nobody asked
//! for shows.
//!
//! On the very first start, while nobody is set up, the server also prints a setup link in its log
//! (`journalctl -u agentflow`; on a Mac its log file, see `crate::setup`), which only root and the
//! log's groups read.

use std::path::Path;

use anyhow::{Context, bail};
use serde_json::json;
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

use super::AppState;
use crate::activity::{self, Action, Entry, Via};
use crate::auth::{self, Actor, purpose};
use crate::people;
use crate::push::{self, Notification};

#[cfg(not(unix))]
pub fn spawn(_: AppState) {}

#[cfg(unix)]
pub fn spawn(state: AppState) {
    crate::background::supervise(state, "admin socket", None, |state, beat| async move {
        let path = state.config.admin_socket();
        if let Err(e) = listen(&state, &path, &beat).await {
            tracing::warn!("no admin socket at {}: {e:#} (flow server setup won't reach this server)", path.display());
        }
    });
}

#[cfg(unix)]
async fn listen(state: &AppState, path: &Path, beat: &crate::background::Beat) -> anyhow::Result<()> {
    let dir = path.parent().context("the socket needs a folder")?;
    // Only a folder made here is closed to others; an existing one (a mistaken path such as /tmp)
    // keeps its permissions (the security review).
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
        crate::sys::set_mode(dir, 0o700)?;
    }
    claim(path)?;
    let listener = UnixListener::bind(path)?;
    crate::sys::set_mode(path, 0o600)?;
    tracing::info!("admin socket at {} ({} server setup)", path.display(), sudo_flow());
    let me = rustix::process::geteuid().as_raw();
    beat.round();
    loop {
        // An error here is about one connection, or a passing shortage (out of file handles):
        // the socket stays. Returning ended it, and `sudo flow server setup` with it, until a
        // restart (A-7).
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                tracing::warn!("admin socket: {e}");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        };
        beat.round();
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(&state, stream, me).await {
                tracing::warn!("admin socket: {e:#}");
            }
        });
    }
}

#[cfg(unix)]
async fn handle(state: &AppState, mut stream: UnixStream, me: u32) -> anyhow::Result<()> {
    let uid = stream.peer_cred()?.uid();
    // Only root: where the server runs as the agents' own user (a single-user install), its uid
    // is theirs too, so accepting it would hand any agent the owner's way in.
    let _ = me;
    if uid != 0 {
        let e = Entry::new(&Actor::Anonymous, Via::Cli, Action::Denied, format!("admin socket: refused uid {uid}"));
        activity::write(&state.db, e).await;
        let error = if namespaced(uid) {
            tracing::warn!("admin socket: {NAMESPACED}");
            NAMESPACED.to_owned()
        } else {
            "only root may ask: run it with sudo".to_owned()
        };
        stream.write_all(format!("{}\n", json!({"error": error})).as_bytes()).await?;
        return Ok(());
    }
    let (read, mut write) = stream.split();
    let mut line = String::new();
    let mut reader = BufReader::new(read).take(4096);
    tokio::time::timeout(std::time::Duration::from_secs(10), reader.read_line(&mut line)).await??;
    let req: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
    let reply = match answer(state, &req).await {
        Ok(v) => v,
        Err(e) => json!({"error": format!("{e:#}")}),
    };
    write.write_all(format!("{reply}\n").as_bytes()).await?;
    Ok(())
}

/// Why root is refused when the server runs in a user namespace of its own.
#[cfg(unix)]
const NAMESPACED: &str = "this server runs in a user namespace that maps only its own user, so root arrives as \
     nobody and can't be told apart from anyone else. Its systemd user unit has PrivateTmp, ProtectSystem or other \
     Private*/Protect* sandboxing, which systemd gives a user service that way: remove those lines (AgentFlow's \
     packaging/agentflow.service has none), then `systemctl --user daemon-reload` and restart it";

/// Whether root may have arrived as `uid` because this server runs in a user namespace. Only on
/// Linux: a Mac has no user namespaces, and its nobody is uid 4294967294.
#[cfg(target_os = "linux")]
fn namespaced(uid: u32) -> bool {
    uid == overflow_uid() && partial_user_namespace(&std::fs::read_to_string("/proc/self/uid_map").unwrap_or_default())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn namespaced(_: u32) -> bool {
    false
}

/// The uid that stands for any user a namespace doesn't map (65534 unless changed).
#[cfg(target_os = "linux")]
fn overflow_uid() -> u32 {
    std::fs::read_to_string("/proc/sys/kernel/overflowuid").ok().and_then(|s| s.trim().parse().ok()).unwrap_or(65534)
}

/// Whether `/proc/self/uid_map` maps fewer than every uid: systemd gives a user service such a
/// namespace for PrivateTmp and the like, and root's peer uid then reads as the overflow uid. On
/// 2026-12-11 that refused `sudo flow server add-device` on live with "run it with sudo".
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn partial_user_namespace(uid_map: &str) -> bool {
    !uid_map.lines().any(|l| l.split_whitespace().eq(["0", "0", "4294967295"]))
}

/// The command to give for `flow server …`: `sudo flow`, or flow's full path when it isn't in a
/// folder sudo searches (its usual `secure_path`). A user install keeps flow in `~/.local/bin`,
/// where `sudo flow` isn't found (2026-12-11).
pub fn sudo_flow() -> &'static str {
    static CMD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CMD.get_or_init(|| sudo_flow_in(std::env::current_exe().ok().as_deref().and_then(Path::parent)))
}

fn sudo_flow_in(dir: Option<&Path>) -> String {
    const SUDO_PATH: [&str; 6] = ["/usr/local/sbin", "/usr/local/bin", "/usr/sbin", "/usr/bin", "/sbin", "/bin"];
    match dir {
        Some(d) if !SUDO_PATH.iter().any(|p| Path::new(p) == d) && d.join("flow").is_file() => {
            format!("sudo {}", d.join("flow").display())
        }
        _ => "sudo flow".to_owned(),
    }
}

/// Takes the socket's path for this server. Never another running server's: a test server started
/// as the same user once deleted the live one's, and `sudo flow server …` reached the test server
/// instead (T-237). A socket nobody answers on is a leftover and goes.
#[cfg(unix)]
fn claim(path: &Path) -> anyhow::Result<()> {
    if std::os::unix::net::UnixStream::connect(path).is_ok() {
        bail!("another AgentFlow server already answers there; give this one its own admin_socket in its config");
    }
    // Only a leftover socket goes; anything else at that path is a mistake in the config.
    match std::fs::symlink_metadata(path) {
        Ok(m) if std::os::unix::fs::FileTypeExt::is_socket(&m.file_type()) => std::fs::remove_file(path)?,
        Ok(_) => bail!("{} isn't a socket; admin_socket must name a free path", path.display()),
        Err(_) => {}
    }
    Ok(())
}

/// What `flow server …` asks for.
#[cfg_attr(not(unix), allow(dead_code))]
async fn answer(state: &AppState, req: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    match req["request"].as_str().unwrap_or("") {
        // Who the admin is, so `setup` can say what setting up again removes before asking.
        "status" => {
            let (admin, everyone) = state
                .db
                .run(async |c| {
                    let admin = match people::admin(c).await? {
                        Some(a) => {
                            let (keys, browsers) = people::counts(c, a.id).await?;
                            // What they approved stops working with them: named before asking.
                            let cut: Vec<String> = people::tokens_to_cut(c, a.id).await?.iter().map(|t| t.whose()).collect();
                            Some(
                                json!({"name": a.name(), "username": a.username, "passkeys": keys, "browsers": browsers, "tokens": cut}),
                            )
                        }
                        None => None,
                    };
                    Ok((admin, people::list(c).await?.len()))
                })
                .await?;
            Ok(json!({"admin": admin, "people": everyone, "url": state.config.public_url}))
        }
        "setup" => {
            // Setting up again needs the admin's username typed back (or "yes" before they picked
            // one): it removes their passkeys and signs out their browsers when the link is used.
            let confirm = req["confirm"].as_str().unwrap_or("").trim().to_owned();
            let admin = state
                .db
                .run(async move |c| {
                    let Some(a) = people::admin(c).await? else { return Ok(None) };
                    let ok = match &a.username {
                        Some(u) => u.eq_ignore_ascii_case(&confirm),
                        None => confirm.eq_ignore_ascii_case("yes"),
                    };
                    if !ok {
                        bail!("that isn't the admin's username; nothing was made");
                    }
                    Ok(Some(a.id))
                })
                .await?;
            let again = admin.is_some();
            // The link is for this state: the first setup (no admin) or this admin anew. Used
            // when things changed (an admin made since, another admin), it's refused.
            let (url, until) = link(state, purpose::SETUP, admin, None, auth::LINK_MINUTES).await?;
            announce(
                state,
                if again {
                    "A link to set up the admin again was made on the server"
                } else {
                    "A setup link was made on the server"
                },
            )
            .await;
            Ok(json!({"url": url, "expires_at": until, "again": again}))
        }
        "invite" => {
            let admin = state
                .db
                .run(async |c| people::admin(c).await)
                .await?
                .context("nobody is set up yet: run `sudo flow server setup` first")?;
            let (url, until) = link(state, purpose::INVITE, None, Some(admin.id), auth::INVITE_MINUTES).await?;
            announce(state, "An invite was made on the server").await;
            Ok(json!({"url": url, "expires_at": until, "by": admin.name()}))
        }
        "add_device" => {
            let who = req["username"].as_str().unwrap_or("").trim().to_owned();
            let person = state
                .db
                .run(async move |c| {
                    if who.is_empty() {
                        people::admin(c).await?.context("nobody is set up yet: run `sudo flow server setup` first")
                    } else {
                        people::by_username(c, &who).await?.with_context(|| format!("nobody here is called {who:?}"))
                    }
                })
                .await?;
            let (url, until) = link(state, purpose::DEVICE, Some(person.id), None, auth::LINK_MINUTES).await?;
            announce(state, &format!("A link to add a device for {} was made on the server", person.name())).await;
            Ok(json!({"url": url, "expires_at": until, "person": person.name(), "admin": person.admin}))
        }
        "add_passkey" => bail!(
            "`flow server add-passkey` is now `flow server add-device` (a new device) or `flow server setup` (the admin lost every passkey)"
        ),
        _ => bail!("unknown request"),
    }
}

/// Makes a one-time link and returns its address and when it stops working.
async fn link(
    state: &AppState,
    kind: &'static str,
    person: Option<i64>,
    made_by: Option<i64>,
    minutes: i64,
) -> anyhow::Result<(String, i64)> {
    let secret = state.db.run(async move |c| auth::create_login_link(c, kind, person, made_by, minutes).await).await?;
    let url = format!("{}/{kind}/{secret}", state.config.public_url.trim_end_matches('/'));
    Ok((url, crate::util::now_ms() + minutes * 60_000))
}

/// Logs a link made on the server and pushes a notification about it.
async fn announce(state: &AppState, what: &str) {
    let e = Entry::new(&Actor::System("admin-socket"), Via::Cli, Action::Write, format!("{what}, as root"));
    activity::write(&state.db, e).await;
    let n = Notification {
        title: what.to_owned(),
        body: "As root. If it wasn't you, check who has root on the server.".into(),
        url: "/settings".into(),
        tag: Some("admin-link".into()),
    };
    // The tests wait for it: their in-memory database shares its cache, where the push's reads
    // and the next request's write fail at once ("table is locked") when they meet, instead of
    // waiting. A link used right after it was made was refused that way, once in many runs.
    #[cfg(test)]
    let _ = state.push.send(push::Kind::Urgent, &n).await;
    #[cfg(not(test))]
    state.push.spawn(push::Kind::Urgent, n);
}

/// On a server nobody is set up on yet, the way in: a setup link in the log.
pub async fn first_start_link(state: &AppState) {
    let none = state.db.run(async |c| Ok(people::admin(c).await?.is_none())).await.unwrap_or(false);
    // Only when the server runs as its own user: otherwise its log is the agents' to read.
    if !none || state.config.agents_home.is_empty() {
        if none {
            tracing::info!("Nobody is set up yet. Make the admin with a link from: {} server setup", sudo_flow());
        }
        return;
    }
    match link(state, purpose::SETUP, None, None, auth::LINK_MINUTES).await {
        Ok((url, _)) => {
            announce(state, "A setup link was made at the first start").await;
            tracing::info!("Nobody is set up yet. Make the admin (the link works once, for 15 minutes): {url}");
        }
        Err(e) => tracing::warn!("couldn't make the first setup link: {e:#}"),
    }
}

/// A setup, invite or device link, as `flow server …` would get it (tests).
#[cfg(all(test, unix))]
pub async fn test_link(state: &AppState, req: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    answer(state, &req).await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_running_servers_socket_is_left_alone() {
        let dir = std::env::temp_dir().join(format!("af-claim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("admin.sock");
        let live = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(claim(&path).is_err(), "another server answers there");
        assert!(path.exists());
        drop(live);
        claim(&path).unwrap();
        assert!(!path.exists(), "a leftover goes");
        std::fs::write(&path, "not a socket").unwrap();
        assert!(claim(&path).is_err(), "a file at that path stays");
        assert!(path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_namespace_that_maps_only_some_users_is_recognised() {
        assert!(!partial_user_namespace("         0          0 4294967295\n"), "the machine's own");
        assert!(
            partial_user_namespace("      1000       1000          1\n"),
            "systemd's for a user service with PrivateTmp"
        );
        assert!(partial_user_namespace(""));
    }

    /// The user unit must leave the server in the machine's user namespace, or root can't use the
    /// admin socket (2026-12-11): no Private*/Protect* sandboxing, which a user manager provides
    /// through a namespace that maps only the user.
    #[test]
    fn the_user_unit_has_no_sandboxing_that_needs_a_user_namespace() {
        let unit = include_str!("../../packaging/agentflow.service");
        for line in unit.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
            let key = line.split('=').next().unwrap_or("");
            let namespaced = key.starts_with("Private")
                || key.starts_with("Protect")
                || key.ends_with("Paths")
                || ["TemporaryFileSystem", "RestrictNamespaces", "MountAPIVFS"].contains(&key);
            assert!(!namespaced, "packaging/agentflow.service: {line}");
        }
    }

    #[test]
    fn flow_is_named_by_its_path_where_sudo_wouldnt_find_it() {
        assert_eq!(sudo_flow_in(Some(Path::new("/usr/bin"))), "sudo flow");
        assert_eq!(sudo_flow_in(None), "sudo flow");
        let dir = std::env::temp_dir().join(format!("af-sudo-flow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(sudo_flow_in(Some(&dir)), "sudo flow", "no flow next to it");
        std::fs::write(dir.join("flow"), "").unwrap();
        assert_eq!(sudo_flow_in(Some(&dir)), format!("sudo {}", dir.join("flow").display()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
