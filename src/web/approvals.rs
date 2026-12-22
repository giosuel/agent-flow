//! What `flow` needs from the server besides the agents' API: asking for approvals and polling
//! them (see [`crate::approvals`]), the owner's approval page, the install script and the `flow`
//! download (public: the repository is public anyway), `flow status`, and revoking its own token
//! (`flow disconnect`).

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Form, Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::pages::{Nav, nav, render};
use super::{AppError, AppResult, AppState, ClientIp, json_error};
use crate::activity::{self, Action, Entry, Via};
use crate::approvals::{self, Approval};
use crate::auth::Actor;
use crate::push::{self, Notification};

pub fn routes() -> Router<AppState> {
    Router::new()
        // Anyone may post here, and a request is a few short fields.
        .route("/api/approvals", post(request).layer(DefaultBodyLimit::max(16 * 1024)))
        .route("/api/approvals/poll", post(poll))
        .route("/approve/{code}", get(page).post(decide))
        .route("/api/status", get(status))
        .route("/api/tokens", get(tokens))
        .route("/api/projects", get(projects))
        .route("/api/tokens/self", axum::routing::delete(revoke_self))
        .route("/install.sh", get(install_script))
        .route("/install.ps1", get(install_script_windows))
        .route("/api/setup/redeem", post(redeem))
        .route("/api/setup/done", post(set_up))
        .route("/download/flow.sha256", get(flow_sum))
        .route("/download/agentflow-builder.sha256", get(builder_sum))
}

/// Paths anyone may call: asking to connect, polling with the secret only `flow` has, the install
/// script and the programs it installs (for Linux, Macs and Windows) with their checksums.
pub fn is_public(path: &str) -> bool {
    matches!(
        path,
        "/api/approvals"
            | "/api/approvals/poll"
            | "/api/setup/redeem"
            | "/install.sh"
            | "/install.ps1"
            | "/download/flow"
            | "/download/agentflow"
            | "/download/flow.sha256"
            | "/download/agentflow-builder"
            | "/download/agentflow-builder.sha256"
            | "/download/macos-aarch64/flow"
            | "/download/macos-aarch64/flow.sha256"
            | "/download/macos-aarch64/agentflow-builder"
            | "/download/macos-aarch64/agentflow-builder.sha256"
            | "/download/windows-x86_64/flow.exe"
            | "/download/windows-x86_64/flow.exe.sha256"
    )
}

#[derive(Deserialize)]
struct RequestBody {
    action: String,
    #[serde(default)]
    args: Value,
    machine: String,
}

/// `flow` asks for something. Connecting needs no token (that's how a machine gets one); the
/// owner's admin jobs come from a connected machine (a device token) and still need approval.
async fn request(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    Json(body): Json<RequestBody>,
) -> Response {
    if !approvals::ACTIONS.contains(&body.action.as_str()) {
        return json_error(StatusCode::BAD_REQUEST, format!("unknown request {:?}", body.action));
    }
    let requested_by = match (&actor, body.action.as_str()) {
        (_, "connect") => match &actor {
            Actor::Anonymous => String::new(),
            other => other.name(),
        },
        (Actor::Device { name, .. }, _) => name.clone(),
        _ => {
            return json_error(
                StatusCode::FORBIDDEN,
                "this needs a connected machine: run `flow connect <server>` first (agents' tokens can't ask for it)",
            );
        }
    };
    let args = if body.args.is_null() { json!({}) } else { body.args };
    let (action, machine, by, ip2) = (body.action.clone(), body.machine.clone(), requested_by.clone(), ip.clone());
    let created = state
        .db
        .run(async move |c| {
            let made = approvals::create(c, &action, &args, &machine, &by, Some(&ip2)).await?;
            let a = approvals::by_code(c, &made.0).await?;
            Ok((made, a))
        })
        .await;
    let ((code, poll), a) = match created {
        Ok(((code, poll), Some(a))) => ((code, poll), a),
        Ok((_, None)) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "the request vanished"),
        Err(e) => return json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    let what = approvals::describe(&a);
    let e = Entry::new(&actor, Via::Api, Action::Write, format!("approval {code} asked: {what} ({})", a.machine))
        .ip(Some(ip.clone()));
    activity::write(&state.db, e).await;
    let url = format!("{}/approve/{code}", state.config.public_url.trim_end_matches('/'));
    state.push.spawn(
        push::Kind::Review,
        Notification {
            title: format!("Approve? {what}"),
            body: format!("From {} ({ip}). Code {code}.", a.machine),
            url: format!("/approve/{code}"),
            tag: Some(format!("approve-{code}")),
        },
    );
    Json(json!({"code": code, "poll": poll, "url": url, "expires_in": approvals::MINUTES * 60})).into_response()
}

#[derive(Deserialize)]
struct PollBody {
    poll: String,
}

async fn poll(State(state): State<AppState>, Json(body): Json<PollBody>) -> Response {
    match state.db.run(async move |c| approvals::poll(c, &body.poll).await).await {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such request"),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

#[derive(askama::Template)]
#[template(path = "approve.html")]
struct ApprovePage {
    nav: Nav,
    a: Approval,
    what: String,
    details: Vec<(&'static str, String)>,
    asked: String,
    /// After a decision: what came of it.
    outcome: Option<(bool, String)>,
}

fn details(a: &Approval) -> Vec<(&'static str, String)> {
    let mut d = vec![("Machine", a.machine.clone())];
    if let Some(ip) = &a.ip {
        d.push(("From", ip.clone()));
    }
    if !a.requested_by.is_empty() {
        d.push(("Asked by", a.requested_by.clone()));
    }
    if let Some(o) = a.args.as_object() {
        for (k, v) in o {
            let v = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            d.push(("Detail", format!("{k}: {v}")));
        }
    }
    d
}

async fn page(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(code): Path<String>,
) -> AppResult<Response> {
    actor.require_owner()?;
    let a = state.db.run(async move |c| approvals::by_code(c, &code).await).await?.ok_or(AppError::NotFound)?;
    let now = crate::util::now_ms();
    render(ApprovePage {
        nav: nav(&state, &actor, "/settings").await,
        what: approvals::describe(&a),
        details: details(&a),
        asked: crate::util::ago(a.created_at, now),
        outcome: None,
        a,
    })
}

#[derive(Deserialize)]
struct DecideForm {
    decision: String,
    /// "clients": decided in the Settings list, back there afterwards.
    #[serde(default)]
    back: String,
}

async fn decide(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    Path(code): Path<String>,
    Form(f): Form<DecideForm>,
) -> AppResult<Response> {
    actor.require_owner()?;
    let approve = match f.decision.as_str() {
        "approve" => true,
        "deny" => false,
        _ => return Err(AppError::BadRequest("approve or deny".into())),
    };
    // Deciding, doing it and recording it run in a task of their own. A client that went away
    // halfway (a phone losing its signal) left the request approved with nothing done, which
    // `flow` waited on until it gave up and a second press refused, or made a token nobody was
    // handed (A-8). The request waits for it as long as it stays open.
    let work = decide_now(state.clone(), actor.clone(), ip, code.clone(), approve);
    let (what, outcome) = crate::background::detached(work).await??;
    let now = crate::util::now_ms();
    if f.back == "clients" {
        let done = match (approve, outcome.0) {
            (false, _) => "denied",
            (true, true) => "approved",
            (true, false) => "approve-failed",
        };
        return Ok(axum::response::Redirect::to(&format!("/settings?s=clients&done={done}")).into_response());
    }
    let a2 = state.db.run(async move |c| approvals::by_code(c, &code).await).await?.ok_or(AppError::NotFound)?;
    render(ApprovePage {
        nav: nav(&state, &actor, "/settings").await,
        what,
        details: details(&a2),
        asked: crate::util::ago(a2.created_at, now),
        outcome: Some(outcome),
        a: a2,
    })
}

/// Decides, does what was approved, and logs it. Returns what it was and how it went.
async fn decide_now(
    state: AppState,
    actor: Actor,
    ip: String,
    code: String,
    approve: bool,
) -> AppResult<(String, (bool, String))> {
    let c2 = code.clone();
    let me = actor.person();
    let a = match state.db.run(async move |c| approvals::decide(c, &c2, approve, me).await).await {
        Ok(a) => a,
        Err(e) => return Err(AppError::BadRequest(format!("{e:#}"))),
    };
    let what = approvals::describe(&a);
    let outcome = if !approve {
        (true, "Denied. Nothing was done.".to_owned())
    } else {
        let done = carry_out(&state, &a, &actor).await;
        let line = match &done {
            Ok(_) => "Approved and done. The terminal that asked has it now.".to_owned(),
            Err(e) => format!("Approved, but it failed: {e:#}"),
        };
        let id = a.id;
        let ok = done.is_ok();
        state.db.run(async move |c| approvals::finish(c, id, &done).await).await?;
        if ok && (a.action == "builder_create" || a.action == "builder_remove") {
            crate::remote::reload(&state).await;
        }
        (ok, line)
    };
    let verb = if approve { "approved" } else { "denied" };
    let e = Entry::new(&actor, Via::Page, Action::Write, format!("approval {code} {verb}: {what} ({})", a.machine))
        .ip(Some(ip));
    activity::write(&state.db, e).await;
    Ok((what, outcome))
}

/// Does what `by` approved, in their name. Importing PRs asks GitHub first, outside the database.
async fn carry_out(state: &AppState, a: &Approval, by: &Actor) -> anyhow::Result<Value> {
    if a.action == "import_prs" {
        let s = |k: &str| a.args.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        let n = |k: &str| a.args.get(k).and_then(Value::as_i64).unwrap_or(0);
        let (slug, from, to) = (s("project"), n("from"), n("to"));
        let p = state.db.run(async move |c| crate::projects::require(c, &slug).await).await?;
        let repo = p.repo.trim().to_owned();
        let all = crate::github::all_prs(&repo, 1000).await?;
        let wanted: Vec<_> = all.into_iter().filter(|i| (from..=to).contains(&i.number)).collect();
        let who = by.name();
        let (added, linked) =
            state.db.run(async move |c| crate::prs::import(c, &p, &repo, &wanted, &who).await).await?;
        return Ok(json!({"imported": added, "linked": linked}));
    }
    let (a, by) = (a.clone(), by.clone());
    state.db.run(async move |c| approvals::execute(c, &a, &by).await).await
}

#[derive(Deserialize)]
struct RedeemBody {
    code: String,
    machine: String,
}

/// `flow project setup` with a setup code from the page: the code, once, for a new token of its
/// project. Public: the code is the proof (about 59 bits, 15 minutes, once).
async fn redeem(
    State(state): State<AppState>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    Json(b): Json<RedeemBody>,
) -> Response {
    let machine = match approvals::check_machine(&b.machine) {
        Ok(m) => m,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    let m2 = machine.clone();
    match state.db.run(async move |c| crate::onboard::redeem_setup_code(c, &b.code, &m2).await).await {
        Ok((p, token)) => {
            let e = Entry::new(
                &Actor::Anonymous,
                Via::Api,
                Action::Write,
                format!("setup code used for {} on {machine}", p.slug),
            )
            .project(p.slug.clone())
            .ip(Some(ip));
            activity::write(&state.db, e).await;
            Json(json!({"project": p.slug, "name": p.name, "token": token})).into_response()
        }
        Err(e) => {
            // Guessing codes in a loop doesn't get a row each.
            if state.log_denial(&ip) {
                let e2 = Entry::new(&Actor::Anonymous, Via::Api, Action::Denied, format!("setup code refused: {e:#}"))
                    .ip(Some(ip));
                activity::write(&state.db, e2).await;
            }
            json_error(StatusCode::FORBIDDEN, format!("{e:#}"))
        }
    }
}

#[derive(Deserialize)]
struct DoneBody {
    folder: String,
    machine: String,
}

/// `flow project setup` reports where the project now lies.
async fn set_up(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(b): Json<DoneBody>,
) -> Response {
    let Actor::Project { project_id, .. } = actor else {
        return json_error(StatusCode::FORBIDDEN, "this needs the project's token");
    };
    match state.db.run(async move |c| crate::onboard::mark_set_up(c, project_id, &b.folder, &b.machine).await).await {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

/// `flow status`: the server's version, who the token belongs to, and how its loops are.
async fn status(State(state): State<AppState>, Extension(actor): Extension<Actor>) -> Response {
    if matches!(actor, Actor::Anonymous) {
        return json_error(StatusCode::UNAUTHORIZED, "sign in or send a token");
    }
    let who = match &actor {
        Actor::Device { name, .. } => json!({"kind": "device", "name": name}),
        Actor::Project { slug, .. } => json!({"kind": "project", "name": slug}),
        Actor::Admin { name, .. } => json!({"kind": "consultant", "name": name}),
        // A person in a browser: their own name (it said "owner" for everyone).
        _ => json!({"kind": "owner", "name": actor.name()}),
    };
    // The background loops, so one that stopped or hangs shows (A-15).
    let loops = state.loops.status(crate::util::now_ms());
    Json(json!({"version": env!("APP_VERSION"), "who": who, "loops": loops})).into_response()
}

/// `flow token list`: every token without its secret. For the owner's machines and the page.
async fn tokens(State(state): State<AppState>, Extension(actor): Extension<Actor>) -> Response {
    if !matches!(actor, Actor::Device { .. } | Actor::Owner { .. }) {
        return json_error(StatusCode::FORBIDDEN, "only your own machines list tokens");
    }
    match state.db.run(async |c| crate::auth::list_tokens(c).await).await {
        Ok(list) => Json(json!({"tokens": list})).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

/// `flow project list`: every project with its folder. Any token may read it.
async fn projects(State(state): State<AppState>, Extension(actor): Extension<Actor>) -> Response {
    if matches!(actor, Actor::Anonymous) {
        return json_error(StatusCode::UNAUTHORIZED, "sign in or send a token");
    }
    match state.db.run(async |c| crate::projects::list(c).await).await {
        Ok(list) => {
            let rows: Vec<Value> = list
                .iter()
                .map(|p| json!({"slug": p.slug, "name": p.name, "status": p.status, "checkout": p.checkout}))
                .collect();
            Json(json!({"projects": rows})).into_response()
        }
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

/// `flow disconnect`: a machine revokes its own token, so a copy left on its disk is worthless.
async fn revoke_self(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
) -> Response {
    let Some(id) = actor.token_id() else { return json_error(StatusCode::BAD_REQUEST, "this needs a token") };
    match state.db.run(async move |c| crate::auth::revoke_token(c, id).await).await {
        Ok(_) => {
            let e = Entry::new(
                &actor,
                Via::Api,
                Action::Write,
                format!("token {id} revoked by its machine (flow disconnect)"),
            )
            .ip(Some(ip));
            activity::write(&state.db, e).await;
            Json(json!({"revoked": id})).into_response()
        }
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

/// The SHA-256 of the `flow` the server hands out, for the install script and `flow update`.
async fn flow_sum(State(state): State<AppState>) -> Response {
    sum_of(state.config.flow_bin()).await
}

async fn builder_sum(State(state): State<AppState>) -> Response {
    sum_of(super::builds::builder_bin(&state)).await
}

/// A file's checksum, worked out again only when the file changed (another file, length or time):
/// these are public, and hashing the whole program on every request costs a core's time for each.
pub(super) async fn sum_of(path: std::path::PathBuf) -> Response {
    type Sums = std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, ((u64, u64, i128), String)>>;
    static SUMS: std::sync::LazyLock<Sums> = std::sync::LazyLock::new(Default::default);
    let Ok(meta) = tokio::fs::metadata(&path).await else { return StatusCode::NOT_FOUND.into_response() };
    let key = (crate::sys::file_id(&meta), meta.len(), crate::sys::mtime_ns(&meta));
    let known = SUMS.lock().unwrap_or_else(|e| e.into_inner()).get(&path).cloned();
    let sum = match known {
        Some((k, sum)) if k == key => sum,
        _ => {
            let p = path.clone();
            let hashed = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
                Ok(crate::builds::sha256_of(std::fs::File::open(&p)?)?.0)
            })
            .await;
            let Ok(Ok(sum)) = hashed else { return StatusCode::NOT_FOUND.into_response() };
            SUMS.lock().unwrap_or_else(|e| e.into_inner()).insert(path, (key, sum.clone()));
            sum
        }
    };
    ([(header::CONTENT_TYPE, "text/plain")], format!("{sum}\n")).into_response()
}

/// One command to install `flow` (the owner, 2026-11-13: "lets make it a one-command install
/// like wget ... | bash"): `curl -fsSL <server>/install.sh | sh`.
async fn install_script(State(state): State<AppState>) -> Response {
    let url = state.config.public_url.trim_end_matches('/').to_owned();
    let flow = state.config.flow_bin();
    let (glibc, platform) = tokio::task::spawn_blocking(move || (flow_glibc(&flow), flow_platform(&flow)))
        .await
        .unwrap_or((String::new(), Platform::HERE));
    let script = INSTALL_SH
        .replace("@URL@", &url)
        .replace("@GLIBC@", &glibc)
        .replace("@UNAME@", platform.uname)
        .replace("@OFFERED@", &offered(platform));
    ([(header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8")], script).into_response()
}

async fn install_script_windows(State(state): State<AppState>) -> Response {
    let script = INSTALL_PS1.replace("@URL@", state.config.public_url.trim_end_matches('/'));
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], script).into_response()
}

/// The newest glibc the `flow` handed out needs, e.g. "2.35" (empty if it can't be told), for the
/// install script and Settings. Not this machine's own glibc: the programs handed out are often
/// built for an older one, so they run on machines older than the server. Worked out once per file
/// (its size and time), from the versions the program asks for.
pub(crate) fn flow_glibc(path: &std::path::Path) -> String {
    type Key = (std::path::PathBuf, u64, Option<std::time::SystemTime>);
    static LAST: std::sync::Mutex<Option<(Key, String)>> = std::sync::Mutex::new(None);
    let Ok(meta) = std::fs::metadata(path) else { return String::new() };
    let key = (path.to_owned(), meta.len(), meta.modified().ok());
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((k, v)) = last.as_ref()
        && *k == key
    {
        return v.clone();
    }
    let v = std::fs::read(path).ok().and_then(|b| glibc_needed(&b)).unwrap_or_default();
    *last = Some((key, v.clone()));
    v
}

/// The platforms the install script serves, in words: the server's own `flow`, and Macs with
/// Apple silicon (from the clients folder or the release) when that isn't already its own.
fn offered(own: Platform) -> String {
    if own == Platform::MAC_ARM { own.name.to_owned() } else { format!("{} and Macs with Apple silicon", own.name) }
}

/// What a program handed out runs on: as `uname -s`-`uname -m` say it, and in words.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Platform {
    pub uname: &'static str,
    pub name: &'static str,
}

impl Platform {
    const LINUX_X86: Platform = Platform { uname: "Linux-x86_64", name: "Linux x86-64" };
    const LINUX_ARM: Platform = Platform { uname: "Linux-aarch64", name: "Linux ARM64" };
    const MAC_ARM: Platform = Platform { uname: "Darwin-arm64", name: "macOS on Apple silicon" };
    const MAC_X86: Platform = Platform { uname: "Darwin-x86_64", name: "macOS on Intel" };
    /// This server's own, which the `flow` next to it is built for.
    pub const HERE: Platform = if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") { Self::MAC_ARM } else { Self::MAC_X86 }
    } else if cfg!(target_arch = "aarch64") {
        Self::LINUX_ARM
    } else {
        Self::LINUX_X86
    };
}

/// The platform of the `flow` handed out, from its header (a server on a Mac hands out a Mac's
/// `flow` unless `flow_bin` names another); this server's own when it can't be told.
pub(crate) fn flow_platform(path: &std::path::Path) -> Platform {
    use std::io::Read;
    let mut head = [0u8; 20];
    let read = std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head));
    if read.is_err() {
        return Platform::HERE;
    }
    platform_of(&head).unwrap_or(Platform::HERE)
}

/// Whether the `flow` handed out is itself a Mac's (a server on a Mac, D-328): then it's also what
/// Macs get at `/download/macos-aarch64/`. Only from the file's header, never this server's guess.
pub(crate) fn flow_is_mac(path: &std::path::Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 20];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok()
        && platform_of(&head) == Some(Platform::MAC_ARM)
}

/// ELF's machine (at 18) or a 64-bit Mach-O's CPU type (at 4).
fn platform_of(head: &[u8; 20]) -> Option<Platform> {
    let le16 = u16::from_le_bytes([head[18], head[19]]);
    let le32 = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
    match &head[..4] {
        b"\x7fELF" if le16 == 0x3e => Some(Platform::LINUX_X86),
        b"\x7fELF" if le16 == 0xb7 => Some(Platform::LINUX_ARM),
        b"\xcf\xfa\xed\xfe" if le32 == 0x0100_000c => Some(Platform::MAC_ARM),
        b"\xcf\xfa\xed\xfe" if le32 == 0x0100_0007 => Some(Platform::MAC_X86),
        _ => None,
    }
}

/// The highest `GLIBC_x.y` a 64-bit little-endian ELF program asks for in its version needs
/// (`.gnu.version_r`, what `objdump -T … | grep GLIBC_` lists); None for anything else, or a
/// program that asks for none (linked statically).
fn glibc_needed(elf: &[u8]) -> Option<String> {
    // A little-endian number of `n` bytes at `base + off`.
    let rd = |base: usize, off: usize, n: usize| -> Option<usize> {
        let start = base.checked_add(off)?;
        let b = elf.get(start..start.checked_add(n)?)?;
        usize::try_from(b.iter().rev().fold(0u64, |v, x| (v << 8) | u64::from(*x))).ok()
    };
    if elf.get(..6)? != b"\x7fELF\x02\x01" {
        return None;
    }
    let (shoff, shentsize, shnum) = (rd(0, 0x28, 8)?, rd(0, 0x3a, 2)?, rd(0, 0x3c, 2)?);
    // A section header's type, offset, link and info.
    let section = |i: usize| -> Option<(usize, usize, usize, usize)> {
        let h = shoff.checked_add(i.checked_mul(shentsize)?)?;
        Some((rd(h, 4, 4)?, rd(h, 24, 8)?, rd(h, 40, 4)?, rd(h, 44, 4)?))
    };
    // SHT_GNU_verneed: its link is the string table, its info the number of entries.
    let (_, mut need, link, count) = (0..shnum).filter_map(&section).find(|s| s.0 == 0x6fff_fffe)?;
    let strings = section(link)?.1;
    let name = |o: usize| -> Option<&str> {
        let s = elf.get(strings.checked_add(o)?..)?;
        std::str::from_utf8(&s[..s.iter().position(|b| *b == 0)?]).ok()
    };
    let mut best: Option<Vec<u32>> = None;
    for _ in 0..count.min(64) {
        // Verneed: vn_cnt at 2, vn_aux at 8, vn_next at 12. Vernaux: vna_name at 8, vna_next at 12.
        let mut aux = need.checked_add(rd(need, 8, 4)?)?;
        for _ in 0..rd(need, 2, 2)?.min(256) {
            if let Some(v) = name(rd(aux, 8, 4)?).and_then(|n| n.strip_prefix("GLIBC_"))
                && let Ok(v) = v.split('.').map(str::parse).collect::<Result<Vec<u32>, _>>()
                && best.as_ref().is_none_or(|b| v > *b)
            {
                best = Some(v);
            }
            aux = aux.checked_add(rd(aux, 12, 4)?)?;
        }
        match rd(need, 12, 4)? {
            0 => break,
            next => need = need.checked_add(next)?,
        }
    }
    best.map(|v| v.iter().map(u32::to_string).collect::<Vec<_>>().join("."))
}

/// A minimal ELF program that asks for these versions of libc.so.6, for tests.
#[cfg(test)]
pub(crate) fn elf_needing(versions: &[&str]) -> Vec<u8> {
    let le16 = |v: u16| v.to_le_bytes().to_vec();
    let le32 = |v: u32| v.to_le_bytes().to_vec();
    let le64 = |v: u64| v.to_le_bytes().to_vec();
    // The string table at 64, the version needs at 256, the section headers at 512.
    let mut strings = b"\0libc.so.6\0".to_vec();
    let mut names = Vec::new();
    for v in versions {
        names.push(strings.len() as u32);
        strings.extend_from_slice(v.as_bytes());
        strings.push(0);
    }
    let mut elf = b"\x7fELF\x02\x01\x01".to_vec();
    // Its machine, x86-64: without one it passed for this server's own kind of program.
    elf.resize(18, 0);
    elf.extend(le16(0x3e));
    elf.resize(0x28, 0);
    elf.extend(le64(512));
    elf.resize(0x3a, 0);
    elf.extend(le16(64));
    elf.extend(le16(3));
    elf.resize(64, 0);
    elf.extend(&strings);
    elf.resize(256, 0);
    let n = versions.len() as u16;
    elf.extend([le16(1), le16(n), le32(1), le32(16), le32(0)].concat());
    for (i, name) in names.iter().enumerate() {
        let next = if i + 1 < names.len() { 16 } else { 0 };
        elf.extend([le32(0), le16(0), le16(0), le32(*name), le32(next)].concat());
    }
    elf.resize(512, 0);
    let header = |kind: u32, offset: u64, size: u64, link: u32, info: u32| {
        [le32(0), le32(kind), le64(0), le64(0), le64(offset), le64(size), le32(link), le32(info), le64(0), le64(0)]
            .concat()
    };
    elf.extend(vec![0; 64]);
    elf.extend(header(3, 64, strings.len() as u64, 0, 0));
    elf.extend(header(0x6fff_fffe, 256, 16 + 16 * versions.len() as u64, 1, 1));
    elf
}

const INSTALL_SH: &str = r#"#!/bin/sh
# Installs flow, AgentFlow's command, and agentflow-builder (for `flow builder add`) into
# ~/.local/bin, puts that on the PATH, and connects flow to @URL@.
# Run it as the user who'll use flow:  curl -fsSL @URL@/install.sh | sh
# (Until the packages take over.)
set -eu
url='@URL@'
need='@GLIBC@'
say() { printf '%s\n' "$*" >&2; }
build_it() {
  say "Build it with Rust (https://rustup.rs), then connect it:"
  say "  cargo install --locked --git https://github.com/giosuel/agent-flow --bin flow --bin agentflow-builder agentflow"
  say "  flow connect $url"
  exit 1
}
os=$(uname -s) arch=$(uname -m)
# A terminal under Rosetta says x86_64 on Apple silicon too.
if [ "$os-$arch" = Darwin-x86_64 ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ]; then arch=arm64; fi
mac=
if [ "$os" = Darwin ]; then mac=1; fi
# The server's own platform first (its own flow), then Macs (the programs added for them).
case "$os-$arch" in
  @UNAME@) dl="$url/download" ;;
  Darwin-arm64) dl="$url/download/macos-aarch64" need= ;;
  *) say "This server hands out flow for @OFFERED@; this is $os $arch."
     build_it ;;
esac
have=$(ldd --version 2>/dev/null | head -n1 | grep -oE '[0-9]+\.[0-9]+$' || true)
if [ -n "$have" ] && [ -n "$need" ] && [ "$(printf '%s\n%s\n' "$need" "$have" | sort -V | head -n1)" != "$need" ]; then
  say "flow needs glibc $need or newer; this machine has $have."; exit 1
fi
fetch() {
  if command -v curl >/dev/null 2>&1; then curl -fsSL "$1" -o "$2"
  elif command -v wget >/dev/null 2>&1; then wget -qO "$2" "$1"
  else say "This needs curl or wget."; exit 1; fi
}
sum() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}
bin="$HOME/.local/bin"
mkdir -p "$bin"
# One program: downloaded, checked against its checksum, then moved into place. (curl and wget
# mark nothing as downloaded from the internet, so a Mac's Gatekeeper lets it run as it is: signed
# ad hoc, as every program built for Apple silicon is.)
get() {
  tmp=$(mktemp "$bin/.$1.XXXXXX")
  if ! fetch "$dl/$1" "$tmp" || ! fetch "$dl/$1.sha256" "$tmp.sum"; then
    rm -f "$tmp" "$tmp.sum"; return 1
  fi
  if [ "$(sum "$tmp")" != "$(cut -d' ' -f1 "$tmp.sum")" ]; then
    rm -f "$tmp" "$tmp.sum"; say "$1 doesn't match its checksum; it wasn't installed."; exit 1
  fi
  chmod 755 "$tmp"
  mv "$tmp" "$bin/$1"
  rm -f "$tmp.sum"
}
if ! get flow; then
  if [ -n "$mac" ]; then
    say "This server has no flow for Macs of its own version (it gets one with each live install or release)."
    build_it
  fi
  say "Couldn't download flow from $url."; exit 1
fi
say "Installed $("$bin/flow" --version) in $bin."
if get agentflow-builder; then
  say "Installed agentflow-builder (for flow builder add) in $bin."
  # A builder of this user's that runs: it takes the new program now.
  if [ -n "$mac" ]; then
    label="ch.giosuel.agentflow-builder.${USER:-$(id -un)}"
    for d in "gui/$(id -u)" "user/$(id -u)"; do
      if launchctl print "$d/$label" >/dev/null 2>&1; then
        launchctl kickstart -k "$d/$label" && say "Restarted this user's builder with it."
        break
      fi
    done
  else
    [ -n "${XDG_RUNTIME_DIR:-}" ] || { [ -d "/run/user/$(id -u)" ] && export XDG_RUNTIME_DIR="/run/user/$(id -u)"; } || true
    if systemctl --user is-active --quiet agentflow-builder.service 2>/dev/null; then
      systemctl --user restart agentflow-builder.service && say "Restarted this user's builder with it."
    fi
  fi
else
  say "This server doesn't offer agentflow-builder; flow builder add needs it."
fi
# ~/.local/bin on the PATH, for this user's shell, once.
case ":$PATH:" in
  *":$bin:"*) ;;
  *)
    sh_name=$(basename "${SHELL:-sh}")
    line='export PATH="$HOME/.local/bin:$PATH"'
    case "$sh_name" in
      fish) fish -c 'fish_add_path -U $HOME/.local/bin' && say "Added ~/.local/bin to fish's PATH." ;;
      bash) rc="$HOME/.bashrc" ;;
      zsh) rc="$HOME/.zshrc" ;;
      *) rc="$HOME/.profile" ;;
    esac
    if [ "$sh_name" != fish ]; then
      if ! grep -qs '.local/bin' "$rc"; then printf '\n%s\n' "$line" >> "$rc"; fi
      say "Added ~/.local/bin to the PATH in $rc."
    fi
    say "Open a new terminal for it; until then: $bin/flow"
    ;;
esac
# Piped into sh, stdin is the script: connect reads from the terminal, if there is one.
if (exec </dev/tty) 2>/dev/null; then
  exec "$bin/flow" connect "$url" </dev/tty
else
  say "Now connect it: flow connect $url"
fi
"#;

/// The same for Windows, for PowerShell: `irm @URL@/install.ps1 | iex` runs it in the user's own
/// window, so it never calls `exit`, which would close that. (Invoke-WebRequest marks nothing as
/// downloaded from the internet, so SmartScreen doesn't ask about it.)
const INSTALL_PS1: &str = r#"# Installs flow, AgentFlow's command, into %USERPROFILE%\.local\bin, puts that on
# the PATH, and connects flow to @URL@. As the user who'll use flow, in PowerShell:
#   irm @URL@/install.ps1 | iex
& {
  $ErrorActionPreference = 'Stop'
  $ProgressPreference = 'SilentlyContinue'
  $url = '@URL@'
  $bin = Join-Path $env:USERPROFILE '.local\bin'
  $flow = Join-Path $bin 'flow.exe'
  $new = Join-Path $bin '.flow.new.exe'
  New-Item -ItemType Directory -Force $bin | Out-Null
  try {
    Invoke-WebRequest -UseBasicParsing "$url/download/windows-x86_64/flow.exe" -OutFile $new
    $sum = Invoke-RestMethod -UseBasicParsing "$url/download/windows-x86_64/flow.exe.sha256"
  } catch {
    Remove-Item -Force -ErrorAction SilentlyContinue $new
    throw "Couldn't download flow from $url (it has one for Windows with each live install or release): $_"
  }
  if ((Get-FileHash -Algorithm SHA256 $new).Hash -ne ("$sum" -split '\s+')[0]) {
    Remove-Item -Force $new
    throw "flow.exe doesn't match its checksum; it wasn't installed."
  }
  $version = & $new --version
  if ($LASTEXITCODE -ne 0) { Remove-Item -Force $new; throw "flow.exe doesn't run on this machine." }
  # One that's running can't be overwritten, but it can be renamed.
  if (Test-Path $flow) { Move-Item -Force $flow (Join-Path $bin 'flow.old.exe') }
  Move-Item -Force $new $flow
  Write-Host "Installed $version in $bin."
  # The user's PATH as it's written in the registry, with its %variables% left alone.
  $key = 'HKCU:\Environment'
  $path = [string](Get-Item $key).GetValue('Path', '', 'DoNotExpandEnvironmentNames')
  if (($path -split ';') -notcontains $bin) {
    Set-ItemProperty $key Path (($path.TrimEnd(';'), $bin | Where-Object { $_ }) -join ';') -Type ExpandString
    # Setting any variable this way tells Windows that they changed: new terminals see the PATH.
    [Environment]::SetEnvironmentVariable('AGENTFLOW_INSTALL', $null, 'User')
    Write-Host "Added $bin to your PATH."
  }
  if (($env:Path -split ';') -notcontains $bin) { $env:Path = "$env:Path;$bin" }
  & $flow connect $url
}
"#;

#[cfg(test)]
mod tests {
    /// A server on a Mac hands out a Mac's flow (D-328): its install script and Settings say so,
    /// rather than offering it to Linux machines.
    #[test]
    fn a_macs_flow_is_told_from_a_linux_one() {
        use super::{Platform, platform_of};
        let head = |magic: &[u8], at4: u32, at18: u16| {
            let mut h = [0u8; 20];
            h[..4].copy_from_slice(magic);
            h[4..8].copy_from_slice(&at4.to_le_bytes());
            h[18..20].copy_from_slice(&at18.to_le_bytes());
            h
        };
        assert_eq!(platform_of(&head(b"\x7fELF", 0x0001_0102, 0x3e)), Some(Platform::LINUX_X86));
        assert_eq!(platform_of(&head(b"\x7fELF", 0x0001_0102, 0xb7)), Some(Platform::LINUX_ARM));
        assert_eq!(platform_of(&head(b"\xcf\xfa\xed\xfe", 0x0100_000c, 0)), Some(Platform::MAC_ARM));
        assert_eq!(platform_of(&head(b"\xcf\xfa\xed\xfe", 0x0100_0007, 0)), Some(Platform::MAC_X86));
        assert_eq!(platform_of(&head(b"#!/b", 0, 0)), None);
        // This test program is built for the machine it runs on.
        let me = super::flow_platform(&std::env::current_exe().unwrap());
        assert_eq!(me, Platform::HERE);
        let unknown = super::flow_platform(std::path::Path::new("/no/such/flow"));
        assert_eq!(unknown, Platform::HERE);
    }

    #[test]
    fn glibc_needed_is_the_highest_version_asked_for() {
        let elf = super::elf_needing(&["GLIBC_2.2.5", "GLIBC_2.17", "GLIBC_PRIVATE", "GLIBC_2.4"]);
        assert_eq!(super::glibc_needed(&elf).as_deref(), Some("2.17"));
        assert_eq!(super::glibc_needed(&super::elf_needing(&[])), None, "linked statically");
        assert_eq!(super::glibc_needed(b"#!/bin/sh\necho flow\n"), None);
        assert_eq!(super::glibc_needed(&elf[..300]), None, "cut short");
        // A real program: this test runs here, so it needs this machine's glibc at most.
        let me = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let need = super::glibc_needed(&me).expect("the test program asks for glibc versions");
        let version = |v: &str| v.split('.').map(|n| n.parse::<u32>().unwrap()).collect::<Vec<_>>();
        let ldd = std::process::Command::new("ldd").arg("--version").output().ok();
        let have = ldd.and_then(|o| {
            String::from_utf8_lossy(&o.stdout).lines().next()?.split_whitespace().last().map(str::to_owned)
        });
        if let Some(have) = have.filter(|h| h.starts_with("2.")) {
            assert!(version(&need) <= version(&have), "{need} > {have}");
        }
        assert!(version(&need) >= version("2.2.5"), "{need}");
    }
}
