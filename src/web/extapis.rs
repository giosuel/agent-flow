//! External APIs on the web (D-339, D-340): `/ext/<name>/<path>`, where agents' calls are passed
//! on with the service's key, and Settings › External APIs, where the owner registers services,
//! answers agents' requests and sets limits. What they are and the rules: [`crate::extapis`].

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use askama::Template;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{any, get, post};
use axum::{Extension, Form, Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AppError, AppResult, AppState, ClientIp, json_error};
use crate::activity::{self, Action, Entry, Via};
use crate::auth::Actor;
use crate::extapis::{self, Api, Connection, KeyIn, Mask, Refused};
use crate::q;
use crate::tz::Tz;

/// The largest body a call may send (audio to transcribe, images).
const MAX_SENT: usize = 50 * 1024 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/ext/{*rest}",
            any(forward)
                .layer(axum::extract::DefaultBodyLimit::disable())
                .layer(axum::middleware::from_fn(super::answer_refused_uploads)),
        )
        .route("/api/external-apis", get(mine))
        .route("/api/external-apis/{name}/ask", post(ask))
        .route("/settings/apis", post(add))
        .route("/settings/apis/{name}/{what}", post(change))
}

// ---------------------------------------------------------------------------------------------
// Passing calls on

/// The token of a call to `/ext/` whose client sends it the service's way: the services' own
/// libraries put what they're given as the key into the service's header (`xi-api-key`).
pub fn token_in(headers: &HeaderMap) -> Option<String> {
    headers.values().filter_map(|v| v.to_str().ok()).find_map(|v| {
        let word = v.rsplit(' ').next().unwrap_or(v);
        word.starts_with("af_prj_").then(|| word.to_owned())
    })
}

/// One client for all services. It never follows a redirect: the key goes only to the address the
/// owner registered, and the agent gets the redirect as the service sent it.
static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .connect_timeout(Duration::from_secs(20))
        // Between two pieces of an answer, and until its first: generating audio takes a while.
        .read_timeout(Duration::from_secs(600))
        .build()
        .expect("http client")
});

/// Headers that are about one connection, not the call.
fn is_hop(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// The agent's headers as the service gets them: without AgentFlow's token (wherever it is),
/// cookies, and what AgentFlow's own proxy added; then the key.
fn headers_out(headers: &HeaderMap, api: &Api, key: &str) -> anyhow::Result<HeaderMap> {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        let n = name.as_str();
        let ours = is_hop(n)
            || n.starts_with("x-forwarded-")
            || n.starts_with("x-agentflow-")
            // An answer that isn't compressed can be looked through for the key.
            || ["host", "content-length", "authorization", "cookie", "accept-encoding", "expect", "forwarded", "via", "x-real-ip"]
                .contains(&n)
            || (api.key_in == KeyIn::Header && n.eq_ignore_ascii_case(&api.key_name))
            || value.as_bytes().windows(7).any(|w| w == b"af_prj_");
        if !ours {
            out.append(name.clone(), value.clone());
        }
    }
    let secret = |v: String| -> anyhow::Result<HeaderValue> {
        let mut v = HeaderValue::from_str(&v)?;
        v.set_sensitive(true);
        Ok(v)
    };
    match api.key_in {
        KeyIn::Header => {
            out.insert(HeaderName::from_bytes(api.key_name.as_bytes())?, secret(key.to_owned())?);
        }
        KeyIn::Bearer => {
            out.insert(header::AUTHORIZATION, secret(format!("Bearer {key}"))?);
        }
        KeyIn::Query => {}
    }
    Ok(out)
}

/// The service's headers as the agent gets them: without its cookies and what would speak for
/// AgentFlow's own address, and without any that has the key in it.
fn headers_back(headers: &HeaderMap, mask: &Mask) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        let n = name.as_str();
        let drop = is_hop(n)
            || n.starts_with("access-control-")
            || ["set-cookie", "clear-site-data", "alt-svc", "strict-transport-security", "service-worker-allowed"]
                .contains(&n)
            || mask.finds(value.as_bytes());
        if !drop {
            out.append(name.clone(), value.clone());
        }
    }
    out
}

/// What a body is, in a word, from its content type.
fn kind_of(headers: &HeaderMap) -> String {
    let t = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    let t = t.split(';').next().unwrap_or("").trim().to_lowercase();
    match t.as_str() {
        "application/json" => "JSON".into(),
        "multipart/form-data" | "application/x-www-form-urlencoded" => "a form".into(),
        "text/event-stream" => "a stream".into(),
        _ => match t.split('/').next().unwrap_or("") {
            k @ ("audio" | "text" | "video") => k.into(),
            "image" => "an image".into(),
            _ => activity::clip(&t, 60),
        },
    }
}

/// A call's row in the Log, written when it's over: after the answer's last byte, or when the
/// agent or the service stopped in the middle (it's written when this is dropped).
struct CallLog {
    db: crate::db::Db,
    actor: Actor,
    ip: String,
    started: Instant,
    api: String,
    title: String,
    /// What the Log keeps of it: sizes, never what was sent, the answer or the key.
    call: Value,
    status: Option<u16>,
    got: i64,
    /// The answer's length, when the service said it. The stream isn't read past its last byte then,
    /// and not at all when there's none (HEAD), so its end isn't seen.
    whole: Option<i64>,
    /// Why there's no whole answer.
    broke: Option<String>,
    over: bool,
}

impl CallLog {
    fn entry(&self) -> Entry {
        let (method, path) = (self.call["method"].as_str().unwrap_or(""), self.call["path"].as_str().unwrap_or("/"));
        let how = match (self.status, &self.broke) {
            (Some(401), _) => "401: the key was refused".to_owned(),
            (Some(s), None) => s.to_string(),
            (Some(s), Some(_)) => format!("{s}, cut off"),
            (None, _) => "no answer".to_owned(),
        };
        let mut call = self.call.clone();
        call["answer"] = self.got.into();
        call["error"] = self.broke.clone().into();
        let mut e = Entry::new(
            &self.actor,
            Via::External,
            if matches!(method, "GET" | "HEAD") { Action::Read } else { Action::Run },
            format!("{}: {method} {}, {how}", self.title, extapis::short_path(path)),
        )
        .target(self.api.clone())
        .duration_ms(self.started.elapsed().as_millis() as i64)
        .ip(Some(self.ip.clone()));
        e.status = self.status.map(Into::into);
        e.detail = Some(json!({"external": call}));
        if self.broke.is_some() || self.status.is_none_or(|s| s == 401 || s >= 500) {
            e = e.severity("warn");
        }
        e
    }
}

impl Drop for CallLog {
    fn drop(&mut self) {
        let over = self.over || self.whole.is_some_and(|w| self.got >= w);
        if !over && self.broke.is_none() {
            self.broke = Some("the agent stopped waiting for the answer".into());
        }
        let (db, e) = (self.db.clone(), self.entry());
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move { activity::write(&db, e).await });
        }
    }
}

/// AgentFlow's own refusal: marked as such, so it isn't taken for the service's answer.
fn refusal(r: &Refused) -> Response {
    let status = StatusCode::from_u16(r.status).unwrap_or(StatusCode::FORBIDDEN);
    let mut res = (status, Json(json!({"error": r.why, "from": "agentflow"}))).into_response();
    res.headers_mut().insert("x-agentflow-refused", HeaderValue::from_static("1"));
    res
}

/// `/ext/<name>/<path>`: a project's agent calls a service through AgentFlow.
async fn forward(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ip): Extension<ClientIp>,
    req: Request,
) -> Response {
    let (parts, body) = req.into_parts();
    // As it was sent: a decoded path could mean another one.
    let raw = parts.uri.path().strip_prefix("/ext/").unwrap_or("");
    let (name, path) = match raw.find('/') {
        Some(i) => (raw[..i].to_owned(), raw[i..].to_owned()),
        None => (raw.to_owned(), "/".to_owned()),
    };
    let started = Instant::now();
    let refuse = async |r: Refused| {
        // A loop against a limit says enough with its first rows a minute.
        if state.log_denial(&format!("ext {}", actor.name())) {
            let title = r.title.clone().unwrap_or_else(|| name.clone());
            let mut e = Entry::new(
                &actor,
                Via::External,
                Action::Denied,
                format!("{title}: {} {}, refused", parts.method, extapis::short_path(&path)),
            )
            .status(r.status)
            .ip(Some(ip.0.clone()));
            if r.title.is_some() {
                e = e.target(name.clone());
            }
            let path = activity::clip(&activity::redact(&path), 500);
            e.detail = Some(json!({"external": {
                "title": title, "method": parts.method.as_str(), "path": path,
                "today": r.today, "limit": r.limit, "refused": r.why,
            }}));
            activity::write(&state.db, e).await;
        }
        refusal(&r)
    };
    let Actor::Project { project_id, ref slug, .. } = actor else {
        return refuse(Refused::new(403, "Only a project's agent calls external APIs, with its project's token."))
            .await;
    };
    let Ok(sent) = axum::body::to_bytes(body, MAX_SENT).await else {
        return refuse(Refused::new(413, "A call may send 50 MB at most.")).await;
    };
    let (data, n, p, s) = (state.config.data_dir(), name.clone(), path.clone(), slug.clone());
    let query = parts.uri.query().map(str::to_owned);
    let admitted = state
        .db
        .run_write(async move |c| extapis::admit(c, &data, (project_id, &s), &n, &p, query.as_deref()).await)
        .await;
    let call = match admitted {
        Ok(Ok(a)) => a,
        Ok(Err(r)) => return refuse(r).await,
        Err(e) => {
            tracing::error!("a call to {name}: {e:#}");
            return refuse(Refused::new(500, "Something went wrong in AgentFlow; nothing was sent.")).await;
        }
    };
    let mut log = CallLog {
        db: state.db.clone(),
        actor: actor.clone(),
        ip: ip.0.clone(),
        started,
        api: name.clone(),
        title: call.api.title.clone(),
        call: json!({
            "title": call.api.title,
            "method": parts.method.as_str(),
            "path": activity::clip(&activity::redact(&path), 500),
            "sent": sent.len(),
            "sent_kind": kind_of(&parts.headers),
            "today": call.today,
            "limit": call.api.daily_limit,
        }),
        status: None,
        got: 0,
        whole: None,
        broke: None,
        over: false,
    };
    let headers = match headers_out(&parts.headers, &call.api, &call.key) {
        Ok(h) => h,
        Err(_) => {
            log.broke = Some("its key or header can't be sent; the owner has to set them again".into());
            let why = format!("{}'s key can't be sent; the owner has to set it again in Settings.", call.api.title);
            return refusal(&Refused::new(500, why));
        }
    };
    let mut out = CLIENT.request(parts.method.clone(), call.url).headers(headers);
    if !sent.is_empty() || !matches!(parts.method, Method::GET | Method::HEAD | Method::OPTIONS) {
        out = out.body(sent);
    }
    let res = match out.send().await {
        Ok(r) => r,
        Err(e) => {
            // The error's own text has the address in it, which may have the key.
            let e = e.without_url();
            let why = if e.is_timeout() { "it didn't answer in time" } else { "it can't be reached" };
            tracing::warn!("calling {name}: {:#}", anyhow::Error::from(e));
            log.broke = Some(why.into());
            return refusal(&Refused::new(502, format!("AgentFlow passed the call on to {}, but {why}.", log.title)));
        }
    };
    let status = res.status();
    log.status = Some(status.as_u16());
    log.whole = res.content_length().map(|n| n as i64);
    log.call["answer_kind"] = kind_of(res.headers()).into();
    let (n, key_at) = (name.clone(), call.api.key_at);
    if let Err(e) = state.db.run(async move |c| extapis::note_answer(c, &n, key_at, status.as_u16()).await).await {
        tracing::error!("noting {name}'s answer: {e:#}");
    }
    let mask = Mask::new(&call.key);
    let headers = headers_back(res.headers(), &mask);
    let body = Body::from_stream(futures::stream::unfold(Some(Answer { res, mask, log }), Answer::next));
    let mut back = Response::new(body);
    *back.status_mut() = status;
    *back.headers_mut() = headers;
    back
}

/// A service's answer on its way to the agent, piece by piece.
struct Answer {
    res: reqwest::Response,
    mask: Mask,
    log: CallLog,
}

impl Answer {
    async fn next(answer: Option<Self>) -> Option<(Result<Bytes, std::io::Error>, Option<Self>)> {
        let mut a = answer?;
        loop {
            match a.res.chunk().await {
                Ok(Some(piece)) => {
                    a.log.got += piece.len() as i64;
                    let out = a.mask.piece(&piece);
                    if !out.is_empty() {
                        return Some((Ok(out.into()), Some(a)));
                    }
                }
                Ok(None) => {
                    a.log.over = true;
                    let rest = a.mask.rest();
                    return (!rest.is_empty()).then(|| (Ok(rest.into()), None));
                }
                Err(e) => {
                    tracing::warn!("{}'s answer: {:#}", a.log.api, anyhow::Error::from(e.without_url()));
                    a.log.broke = Some("the service's answer broke off".into());
                    return Some((Err(std::io::Error::other("the service's answer broke off")), None));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// For `flow api`

fn project_of(actor: &Actor) -> Option<(i64, String)> {
    match actor {
        Actor::Project { project_id, slug, .. } => Some((*project_id, slug.clone())),
        _ => None,
    }
}

fn not_an_agent() -> Response {
    json_error(StatusCode::FORBIDDEN, "external APIs are for a project's agent, with its token")
}

async fn mine(State(state): State<AppState>, Extension(actor): Extension<Actor>) -> Response {
    let Some((id, _)) = project_of(&actor) else { return not_an_agent() };
    let url = state.config.public_url.clone();
    match state.db.run(async move |c| extapis::hint(c, id, &url).await).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

#[derive(Deserialize)]
struct AskBody {
    reason: String,
}

async fn ask(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    Json(b): Json<AskBody>,
) -> Response {
    let Some((id, slug)) = project_of(&actor) else { return not_an_agent() };
    match ask_for(&state, id, &name, &b.reason).await {
        Ok(title) => {
            let e = Entry::new(&actor, Via::Api, Action::Write, format!("asked to use {title}")).project(slug);
            activity::write(&state.db, e).await;
            Json(json!({"asked": name, "next": NEXT})).into_response()
        }
        Err(e) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

pub const NEXT: &str = "The owner decides in Settings › External APIs; their answer comes as news (flow wait).";

/// A project's request for a service, and the owner told of a new one. Returns its title.
pub async fn ask_for(state: &AppState, project_id: i64, name: &str, reason: &str) -> anyhow::Result<String> {
    let (n, r) = (name.to_owned(), reason.to_owned());
    let (api, new, project) = state
        .db
        .run_write(async move |c| {
            let (api, new) = extapis::ask(c, project_id, &n, &r).await?;
            Ok((api, new, crate::projects::get_by_id(c, project_id).await?.name))
        })
        .await?;
    if new {
        state.push.spawn(
            crate::push::Kind::Question,
            crate::push::Notification {
                title: format!("{project} asks to use {}", api.title),
                body: reason.trim().to_owned(),
                url: format!("/settings?s=apis&api={}", api.name),
                tag: Some(format!("api-{}-{project_id}", api.name)),
            },
        );
    }
    Ok(api.title)
}

// ---------------------------------------------------------------------------------------------
// Settings › External APIs

/// What the section shows beyond the services: what a form did, the row that's open, and after a
/// refused form what was typed into it.
#[derive(Default)]
pub struct Shown {
    pub notice: Option<(bool, String)>,
    pub open: String,
    pub tz: Tz,
    /// The refused form ("add", or a part of `open`) and its fields, the key left out.
    typed: Option<(String, Vec<(String, String)>)>,
}

impl Shown {
    /// From the page's address, which names a message, never free text.
    pub fn from_query(code: Option<&str>, api: Option<&str>, tz: Tz) -> Self {
        let notice = code.and_then(|c| {
            Some(match c {
                "added" => "Added. Now tick it in the Settings of each project that may use it.",
                "edit" => "Saved.",
                "key" => "Key replaced. Calls use the new one from now on.",
                "rules" => "Saved. Its projects' agents see it the next time they check.",
                "limits" => "Limits saved.",
                "remove" => "Removed, and its key deleted. Projects that used it no longer have it.",
                "allow" => "Allowed. Its agent hears of it.",
                "deny" => "Not allowed. Its agent hears of it.",
                "gone" => "That request was answered already.",
                _ => return None,
            })
        });
        Shown { notice: notice.map(|n| (true, n.to_owned())), open: api.unwrap_or("").to_owned(), tz, typed: None }
    }

    /// A field of the refused form, else `or`.
    fn typed(&self, form: &str, field: &str, or: &str) -> String {
        let t = self.typed.as_ref().filter(|(f, _)| f == form);
        t.and_then(|(_, v)| v.iter().find(|(k, _)| k == field)).map_or_else(|| or.to_owned(), |(_, v)| v.clone())
    }
}

struct AskView {
    project_id: i64,
    project: String,
    reason: String,
}

struct CallView {
    at: String,
    what: String,
    sub: String,
    chip: String,
    tone: &'static str,
}

/// The fields of where a service is and how it takes its key, for the form (add and edit).
struct ConnView {
    title: String,
    base_url: String,
    key_in: String,
    key_name: String,
}

struct ApiView {
    name: String,
    title: String,
    /// What it's for, in a line, or what's wrong.
    line: String,
    base_url: String,
    /// "flow.giosuel.io/ext/elevenlabs/…"
    call: String,
    key_in: KeyIn,
    key_name: String,
    key_added: String,
    refused: bool,
    today: i64,
    projects: Vec<String>,
    asks: Vec<AskView>,
    calls: Vec<CallView>,
    log: String,
    rules: String,
    daily: String,
    paths: String,
    edit: ConnView,
    /// The Edit form or the key's form is open (it was refused).
    edit_open: bool,
    key_open: bool,
    open: bool,
}

#[derive(Template)]
#[template(path = "external_apis_settings.html")]
struct ApisCard {
    apis: Vec<ApiView>,
    notice: Option<(bool, String)>,
    presets: &'static [extapis::Preset],
    /// The add form is open, with what was typed.
    adding: bool,
    add_name: String,
    add_rules: String,
    add: ConnView,
    public_url: String,
}

/// What a description says first: its first sentence, for the list.
fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or("");
    let end = line.find(". ").unwrap_or(line.len());
    activity::clip(line[..end].trim_end_matches('.'), 80)
}

fn call_view(r: &crate::logview::LogRow, project: &str, tz: &Tz) -> CallView {
    let d: Value = r.detail.as_deref().and_then(|d| serde_json::from_str(d).ok()).unwrap_or_default();
    let d = &d["external"];
    let mut sub = vec![project.to_owned()];
    let refused = d["refused"].as_str();
    match refused {
        Some(_) if r.status == Some(429) => sub.push("the day's calls were used up".into()),
        Some(_) => sub.push("not an allowed path".into()),
        None => {
            sub.extend(r.duration_ms.map(super::logdetail::took));
            sub.extend(d["answer"].as_i64().filter(|n| *n > 0).map(crate::notes::size));
            sub.extend(d["error"].as_str().map(str::to_owned));
        }
    }
    let (chip, tone) = match (refused, r.status) {
        (Some(_), _) => ("refused".to_owned(), "warn"),
        (None, Some(s)) => (s.to_string(), super::logdetail::status_tone(s)),
        (None, None) => ("no answer".to_owned(), "warn"),
    };
    CallView {
        at: tz.hm(r.at),
        what: extapis::short_path(d["path"].as_str().unwrap_or("/")),
        sub: sub.join(" · "),
        chip,
        tone,
    }
}

/// How many agents' requests wait, for the section's chip.
pub async fn asking(state: &AppState) -> anyhow::Result<usize> {
    state.db.run(async |c| Ok(extapis::requests(c).await?.len())).await
}

pub async fn card(state: &AppState, shown: Shown) -> anyhow::Result<String> {
    let (list, users, asks, calls, names) = state
        .db
        .run(async |c| {
            let names: Vec<(String, String)> = q!("SELECT slug, name FROM projects")
                .rows(c)
                .await?
                .iter()
                .map(|r| Ok((r.get(0)?, r.get(1)?)))
                .collect::<anyhow::Result<_>>()?;
            let mut list = Vec::new();
            for a in extapis::list(c).await? {
                let last = crate::logview::last_external(c, &a.name, 3).await?;
                list.push((a, last));
            }
            Ok((list, extapis::users(c).await?, extapis::requests(c).await?, extapis::calls_today(c).await?, names))
        })
        .await?;
    let public_url = state.config.public_url.trim_end_matches('/').to_owned();
    let host = public_url.split_once("://").map_or(public_url.as_str(), |(_, h)| h).to_owned();
    let conn = |form: &str, title: &str, base: &str, key_in: &str, key_name: &str| ConnView {
        title: shown.typed(form, "title", title),
        base_url: shown.typed(form, "base_url", base),
        key_in: shown.typed(form, "key_in", key_in),
        key_name: shown.typed(form, "key_name", key_name),
    };
    let project_name =
        |slug: &str| names.iter().find(|(s, _)| s == slug).map_or_else(|| slug.to_owned(), |(_, n)| n.clone());
    let refused_form =
        |name: &str, form: &str| name == shown.open && shown.typed.as_ref().is_some_and(|(f, _)| f == form);
    let apis = list
        .iter()
        .map(|(a, last)| {
            // What was typed belongs to the open row only.
            let typed = |form: &str, field: &str, or: &str| {
                if a.name == shown.open { shown.typed(form, field, or) } else { or.to_owned() }
            };
            let refused = a.refused_at.is_some();
            let edit = if a.name == shown.open {
                conn("edit", &a.title, &a.base_url, a.key_in.as_str(), &a.key_name)
            } else {
                ConnView {
                    title: a.title.clone(),
                    base_url: a.base_url.clone(),
                    key_in: a.key_in.as_str().into(),
                    key_name: a.key_name.clone(),
                }
            };
            let asks: Vec<AskView> = asks
                .iter()
                .filter(|r| r.api == a.name)
                .map(|r| AskView { project_id: r.project_id, project: r.project.clone(), reason: r.reason.clone() })
                .collect();
            ApiView {
                line: if refused { "Key refused: replace it".into() } else { first_line(&a.description) },
                call: format!("{host}/ext/{}/…", a.name),
                key_added: shown.tz.day(a.key_at),
                refused,
                today: calls.iter().filter(|(n, _, _)| *n == a.name).map(|(_, _, n)| n).sum(),
                projects: users.iter().filter(|(n, _)| *n == a.name).map(|(_, p)| p.clone()).collect(),
                calls: last
                    .iter()
                    .map(|r| call_view(r, &project_name(r.project.as_deref().unwrap_or(&r.actor)), &shown.tz))
                    .collect(),
                log: format!("/log?q=cat:external+target:{}&range=30d", a.name),
                rules: typed("rules", "rules", &a.description),
                daily: typed("limits", "daily", &a.daily_limit.map(|n| n.to_string()).unwrap_or_default()),
                paths: typed("limits", "paths", &a.paths.join("\n")),
                edit,
                edit_open: refused_form(&a.name, "edit"),
                key_open: refused_form(&a.name, "key"),
                // One that waits for an answer shows itself.
                open: a.name == shown.open || (shown.open.is_empty() && !asks.is_empty()),
                asks,
                name: a.name.clone(),
                title: a.title.clone(),
                base_url: a.base_url.clone(),
                key_in: a.key_in,
                key_name: a.key_name.clone(),
            }
        })
        .collect::<Vec<_>>();
    let adding = shown.typed.as_ref().is_some_and(|(f, _)| f == "add");
    Ok(ApisCard {
        adding: adding || apis.is_empty(),
        add_name: shown.typed("add", "name", ""),
        add_rules: shown.typed("add", "rules", ""),
        add: conn("add", "", "", "header", ""),
        apis,
        presets: extapis::PRESETS,
        public_url,
        notice: shown.notice,
    }
    .render()?)
}

type Fields = Vec<(String, String)>;

fn field<'a>(f: &'a Fields, name: &str) -> &'a str {
    f.iter().find(|(k, _)| k == name).map_or("", |(_, v)| v.as_str())
}

fn connection(f: &Fields) -> Connection {
    Connection {
        title: field(f, "title").into(),
        base_url: field(f, "base_url").into(),
        key_in: field(f, "key_in").into(),
        key_name: field(f, "key_name").into(),
    }
}

/// A refused form: the section again with why and what was typed (T-194), the key left out.
async fn refused(
    state: &AppState,
    actor: &Actor,
    tz: Tz,
    (form, open): (&str, &str),
    f: Fields,
    why: &anyhow::Error,
) -> AppResult<Response> {
    let typed = f.into_iter().filter(|(k, _)| k != "key").collect();
    let mut text = format!("{why:#}");
    if matches!(form, "add" | "key") {
        text.push_str(" Nothing was saved; put the key in again.");
    }
    let shown = Shown { notice: Some((false, text)), open: open.into(), tz, typed: Some((form.into(), typed)) };
    super::settings::render_apis(state, actor, shown).await
}

async fn add(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ip): Extension<ClientIp>,
    tz: Tz,
    Form(f): Form<Fields>,
) -> AppResult<Response> {
    actor.require_owner()?;
    let name = field(&f, "name").trim().to_owned();
    let mut conn = connection(&f);
    if conn.title.trim().is_empty() {
        let mut c = name.chars();
        conn.title = c.next().map(|x| x.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default();
    }
    let (data, n, key, rules) =
        (state.config.data_dir(), name.clone(), field(&f, "key").to_owned(), field(&f, "rules").to_owned());
    let done = state.db.run_write(async move |c| extapis::add(c, &data, &n, &conn, &key, &rules).await).await;
    if let Err(e) = done {
        return refused(&state, &actor, tz, ("add", ""), f, &e).await;
    }
    let what = format!("external API {name} added");
    activity::write(&state.db, Entry::new(&actor, Via::Page, Action::Write, what).target(name.clone()).ip(Some(ip.0)))
        .await;
    Ok(Redirect::to(&format!("/settings?s=apis&as=added&api={name}")).into_response())
}

/// The forms of a service's row: edit, key, rules, limits, remove, and the answer to a request
/// (allow, deny).
async fn change(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ip): Extension<ClientIp>,
    tz: Tz,
    Path((name, what)): Path<(String, String)>,
    Form(f): Form<Fields>,
) -> AppResult<Response> {
    actor.require_owner()?;
    let n = name.clone();
    state.db.run(async move |c| extapis::get(c, &n).await).await?.ok_or(AppError::NotFound)?;
    let (data, n, w, g, who) = (state.config.data_dir(), name.clone(), what.clone(), f.clone(), actor.name());
    // What the Log says of it; None: an answer to a request that's gone.
    let done = state
        .db
        .run_write(async move |c| {
            let (c, n) = (c, n.as_str());
            Ok(Some(match w.as_str() {
                "edit" => {
                    extapis::edit(c, n, &connection(&g)).await?;
                    (format!("external API {n}: address or how its key is sent changed"), None)
                }
                "key" => {
                    extapis::replace_key(c, &data, n, field(&g, "key")).await?;
                    (format!("external API {n}: key replaced"), None)
                }
                "rules" => {
                    extapis::set_rules(c, n, field(&g, "rules")).await?;
                    (format!("external API {n}: what it's for and its rules"), None)
                }
                "limits" => {
                    extapis::set_limits(c, n, field(&g, "daily"), field(&g, "paths")).await?;
                    (format!("external API {n}: limits changed"), None)
                }
                "remove" => {
                    extapis::remove(c, n).await?;
                    (format!("external API {n} removed"), None)
                }
                "allow" | "deny" => {
                    let id: i64 = field(&g, "project").parse().unwrap_or(0);
                    let yes = w == "allow";
                    if extapis::answer(c, id, n, yes, &who).await?.is_none() {
                        return Ok(None);
                    }
                    let p = crate::projects::get_by_id(c, id).await?;
                    (format!("{} {} use {n}", p.name, if yes { "may" } else { "may not" }), Some(p.slug))
                }
                _ => anyhow::bail!("There's no such form."),
            }))
        })
        .await;
    let code = match done {
        Ok(Some((summary, project))) => {
            let mut e =
                Entry::new(&actor, Via::Page, Action::Write, summary).target(name.clone()).ip(Some(ip.0.clone()));
            e.project = project;
            activity::write(&state.db, e).await;
            what.as_str()
        }
        Ok(None) => "gone",
        Err(e) => return refused(&state, &actor, tz, (&what, &name), f, &e).await,
    };
    let open = if what == "remove" { String::new() } else { format!("&api={name}") };
    Ok(Redirect::to(&format!("/settings?s=apis&as={code}{open}")).into_response())
}
