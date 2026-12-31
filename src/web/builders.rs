//! Builders over HTTP (see `crate::builders`): the WebSocket a builder keeps open, the content
//! store `flow remote` uploads to and builders download from, and the results a builder sends
//! back for `flow remote` to fetch.

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;

use super::{AppState, json_error};
use crate::activity::{self, Action, Entry, Via};
use crate::auth::Actor;
use crate::blobs::Store;
use crate::builders::{Reply, hub};
use crate::q;

/// Uploads of a working tree's missing files: sources, not builds.
const MAX_PACK: usize = 2 * 1024 * 1024 * 1024;

/// Snapshot and result uploads at once, by size: they share this many MB (what each said it would
/// send, or MAX_PACK), so a few large ones don't fill the disk together and small ones don't wait
/// behind one large one (T-178).
const UPLOADS_MB: u32 = 4096;
static UPLOADING: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(UPLOADS_MB as usize));

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/builders/connect", get(connect))
        .route("/api/builders/blobs", post(blobs_out))
        .route(
            "/api/builders/results/{job}/{name}",
            post(result_in)
                .layer(DefaultBodyLimit::max(MAX_PACK))
                .layer(axum::middleware::from_fn(super::answer_refused_uploads)),
        )
        .route("/api/remote/blobs/missing", post(missing))
        .route(
            "/api/remote/blobs",
            post(blobs_in)
                .layer(DefaultBodyLimit::max(MAX_PACK))
                .layer(axum::middleware::from_fn(super::answer_refused_uploads)),
        )
        .route("/api/remote/base", get(base))
        .route("/api/remote/jobs/{id}/results/{name}", get(result_out))
}

pub fn store_dir(state: &AppState) -> std::path::PathBuf {
    state.config.data_dir().join("blobs")
}

fn results_dir(state: &AppState, job: i64) -> std::path::PathBuf {
    crate::results::dir(&state.config.data_dir()).join(job.to_string())
}

/// A result's name: the path asked for, made into one file name.
pub fn result_name(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect::<String>()
        + ".tar.zst"
}

/// A builder's own name, if the caller is one that's registered as a daemon builder.
async fn builder_of(state: &AppState, actor: &Actor) -> Option<String> {
    let Actor::Builder { name, .. } = actor else { return None };
    let n = name.clone();
    let known: bool = state
        .db
        .run(async move |c| {
            q!("SELECT EXISTS (SELECT 1 FROM build_servers WHERE name = ?1 AND kind = 'daemon')", &n).one(c).await
        })
        .await
        .unwrap_or(false);
    known.then(|| name.clone())
}

async fn connect(State(state): State<AppState>, Extension(actor): Extension<Actor>, ws: WebSocketUpgrade) -> Response {
    let Some(name) = builder_of(&state, &actor).await else {
        return json_error(StatusCode::FORBIDDEN, "only a builder's own token connects here");
    };
    ws.on_upgrade(move |socket| serve(state, name, socket))
}

async fn serve(state: AppState, name: String, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (conn, replaced) = hub().connect(&name, tx);
    tracing::info!("builder {name} connected");
    if replaced {
        // Two at once: the token is being used somewhere else too.
        tracing::warn!("builder {name} connected while its earlier connection was still open");
        activity::write(
            &state.db,
            Entry::new(
                &Actor::System("builders"),
                Via::Build,
                Action::Denied,
                format!("builder {name} connected a second time while still connected: is its token copied?"),
            ),
        )
        .await;
    }
    activity::write(
        &state.db,
        Entry::new(&Actor::System("builders"), Via::Build, Action::Login, format!("builder {name} connected")),
    )
    .await;
    crate::remote::reload(&state).await;
    let mut ping = tokio::time::interval(std::time::Duration::from_secs(20));
    loop {
        tokio::select! {
            req = rx.recv() => {
                let Some(req) = req else { break };
                let Ok(text) = serde_json::to_string(&req) else { continue };
                if sink.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            msg = stream.next() => match msg {
                Some(Ok(Message::Text(t))) => match serde_json::from_str::<Reply>(&t) {
                    Ok(r) => hub().receive(&name, r),
                    Err(e) => tracing::warn!("builder {name} sent something odd: {e}"),
                },
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            },
            _ = ping.tick() => {
                if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
        }
    }
    hub().disconnect(&name, conn);
    tracing::info!("builder {name} disconnected");
    activity::write(
        &state.db,
        Entry::new(&Actor::System("builders"), Via::Build, Action::Login, format!("builder {name} disconnected")),
    )
    .await;
}

#[derive(Deserialize)]
struct Shas {
    shas: Vec<String>,
}

/// A builder downloads what it lacks: one pack.
async fn blobs_out(State(state): State<AppState>, Extension(actor): Extension<Actor>, Json(b): Json<Shas>) -> Response {
    if builder_of(&state, &actor).await.is_none() {
        return json_error(StatusCode::FORBIDDEN, "for builders");
    }
    if b.shas.len() > 200_000 {
        return json_error(StatusCode::BAD_REQUEST, "too many at once");
    }
    let dir = store_dir(&state);
    let packed = tokio::task::spawn_blocking(move || -> anyhow::Result<tempfile::NamedTempFile> {
        std::fs::create_dir_all(&dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        Store::new(&dir).pack(&b.shas, tmp.as_file_mut())?;
        Ok(tmp)
    })
    .await;
    match packed {
        Ok(Ok(tmp)) => match tokio::fs::File::open(tmp.path()).await {
            Ok(f) => {
                // The file goes away once it's sent: the open handle keeps it readable.
                drop(tmp);
                let body = Body::from_stream(tokio_util::io::ReaderStream::new(f));
                ([(header::CONTENT_TYPE, "application/zstd")], body).into_response()
            }
            Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")),
        },
        Ok(Err(e)) => json_error(StatusCode::NOT_FOUND, format!("{e:#}")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")),
    }
}

/// `flow remote` asks which of its files the server lacks.
async fn missing(State(state): State<AppState>, Extension(actor): Extension<Actor>, Json(b): Json<Shas>) -> Response {
    if !matches!(actor, Actor::Project { .. }) {
        return json_error(StatusCode::FORBIDDEN, "for projects' agents");
    }
    if b.shas.len() > 200_000 {
        return json_error(StatusCode::BAD_REQUEST, "too many at once");
    }
    let dir = store_dir(&state);
    let missing = Store::new(&dir).missing(b.shas.iter().map(String::as_str));
    Json(json!({"missing": missing})).into_response()
}

/// `flow remote` uploads them: every blob is checked against its hash. Within the free-space
/// floor, as builds, notes and screenshots (T-178).
async fn blobs_in(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !matches!(actor, Actor::Project { .. }) {
        return json_error(StatusCode::FORBIDDEN, "for projects' agents");
    }
    let dir = store_dir(&state);
    let (tmp, _room) = match take_in(&state, &dir, &headers, body).await {
        Ok(t) => t,
        Err(res) => return *res,
    };
    let floor = state.config.build_free_gb << 30;
    let got =
        tokio::task::spawn_blocking(move || Store::new(&dir).unpack_keeping(std::fs::File::open(tmp.path())?, floor))
            .await;
    match got {
        Ok(Ok(n)) => Json(json!({"stored": n})).into_response(),
        Ok(Err(e)) => refused(e),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")),
    }
}

/// An upload refused: 507 when the disk is nearly full, else the upload's own fault.
fn refused(e: anyhow::Error) -> Response {
    if e.downcast_ref::<crate::blobs::DiskFull>().is_some() {
        json_error(StatusCode::INSUFFICIENT_STORAGE, e.to_string())
    } else {
        json_error(StatusCode::BAD_REQUEST, format!("{e:#}"))
    }
}

/// An upload into a temporary file in `dir`, once it has its turn (UPLOADS_MB; a turn held while
/// the upload is used).
async fn take_in(
    state: &AppState,
    dir: &std::path::Path,
    headers: &HeaderMap,
    body: Body,
) -> Result<(tempfile::NamedTempFile, tokio::sync::SemaphorePermit<'static>), Box<Response>> {
    let limit = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(MAX_PACK as u64)
        .min(MAX_PACK as u64);
    let mb = ((limit >> 20) as u32).clamp(1, UPLOADS_MB);
    let turn = tokio::time::timeout(std::time::Duration::from_secs(600), UPLOADING.acquire_many(mb)).await;
    let Ok(Ok(turn)) = turn else {
        return Err(Box::new(json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the server is busy with other uploads; try again soon",
        )));
    };
    match spool(body, dir, limit, state.config.build_free_gb << 30).await {
        Ok(tmp) => Ok((tmp, turn)),
        Err(e) => Err(Box::new(refused(e))),
    }
}

/// Writes a request body to a temporary file in `dir`: at most `limit` bytes, leaving `floor`
/// bytes free (for the whole before it starts, and as it comes in). A minute without data, or half
/// an hour in all, ends it, as for builds: it holds its turn meanwhile.
async fn spool(body: Body, dir: &std::path::Path, limit: u64, floor: u64) -> anyhow::Result<tempfile::NamedTempFile> {
    use tokio::io::AsyncWriteExt;
    tokio::fs::create_dir_all(dir).await?;
    if crate::blobs::free_bytes(dir) < floor.saturating_add(limit) {
        return Err(crate::blobs::DiskFull.into());
    }
    let tmp = tempfile::NamedTempFile::new_in(dir)?;
    let mut f = tokio::fs::File::create(tmp.path()).await?;
    let mut stream = body.into_data_stream();
    let (mut size, mut checked) = (0u64, 0u64);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30 * 60);
    loop {
        let next = tokio::time::timeout(std::time::Duration::from_secs(60), stream.next());
        let chunk = match tokio::time::timeout_at(deadline, next).await {
            Err(_) => anyhow::bail!("the upload took longer than 30 minutes"),
            Ok(Err(_)) => anyhow::bail!("the upload stalled for a minute"),
            Ok(Ok(None)) => break,
            Ok(Ok(Some(chunk))) => chunk.map_err(|e| anyhow::anyhow!("upload broke off: {e}"))?,
        };
        size += chunk.len() as u64;
        if size > limit {
            anyhow::bail!("larger than {} MB (or than it said)", limit >> 20);
        }
        // Other uploads fill the disk too.
        if size - checked > 64 << 20 {
            checked = size;
            if crate::blobs::free_bytes(dir) < floor {
                return Err(crate::blobs::DiskFull.into());
            }
        }
        f.write_all(&chunk).await?;
    }
    f.flush().await?;
    Ok(tmp)
}

#[derive(Deserialize)]
struct BaseQuery {
    /// The builder; the project's own if left out.
    #[serde(default)]
    server: Option<String>,
}

/// The newest commit a builder has of this project, so flow's git bundle carries only what's new;
/// and what kind of builder it is and whether it's online, so flow uploads a snapshot only when a
/// connected builder will use it.
async fn base(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<BaseQuery>,
) -> Response {
    let Actor::Project { project_id, .. } = actor else {
        return json_error(StatusCode::FORBIDDEN, "for projects' agents");
    };
    let wanted = q.server.clone();
    let found = state
        .db
        .run(async move |c| {
            let Some(server) = wanted.or(crate::remote::project_server(c, project_id).await?) else { return Ok(None) };
            let sha = q!("SELECT commit_sha FROM remote_jobs WHERE project_id = ?1 AND server = ?2 AND commit_sha != '' ORDER BY id DESC LIMIT 1", project_id, server).one::<String>(c).await
                .ok();
            Ok(Some((server, sha)))
        })
        .await;
    match found {
        Ok(None) => Json(json!({"commit": "", "server": null})).into_response(),
        Ok(Some((server, sha))) => {
            let known = crate::remote::servers(&state).into_iter().any(|b| b.name == server);
            let kind = known.then_some("daemon");
            let online = known && hub().is_online(&server);
            Json(json!({"commit": sha.unwrap_or_default(), "server": server, "kind": kind, "online": online}))
                .into_response()
        }
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

/// A builder sends back what a finished job was asked to bring back.
async fn result_in(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path((job, name)): Path<(i64, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(builder) = builder_of(&state, &actor).await else {
        return json_error(StatusCode::FORBIDDEN, "for builders");
    };
    let mine = state
        .db
        .run(async move |c| crate::remote::get(c, job).await)
        .await
        .ok()
        .flatten()
        .is_some_and(|j| j.server == builder);
    if !mine || !name.ends_with(".tar.zst") || name.contains('/') || name.starts_with('.') {
        return json_error(StatusCode::FORBIDDEN, "not this builder's job");
    }
    let dir = results_dir(&state, job);
    let (tmp, _room) = match take_in(&state, &dir, &headers, body).await {
        Ok(t) => t,
        Err(res) => return *res,
    };
    match tmp.persist(dir.join(&name)) {
        Ok(_) => {
            crate::results::arrived(&dir.join(&name));
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{}", e.error)),
    }
}

/// `flow remote` fetches a job's result.
async fn result_out(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path((id, name)): Path<(i64, String)>,
) -> Response {
    let Actor::Project { project_id, .. } = actor else {
        return json_error(StatusCode::FORBIDDEN, "for projects' agents");
    };
    let Some(job) = state.db.run(async move |c| crate::remote::get(c, id).await).await.ok().flatten() else {
        return json_error(StatusCode::NOT_FOUND, "no such result");
    };
    // Another project's job is refused as that, like its output and stopping it.
    if job.project_id != project_id {
        return json_error(StatusCode::FORBIDDEN, "not your job");
    }
    if name.contains('/') || name.starts_with('.') || !name.ends_with(".tar.zst") {
        return json_error(StatusCode::NOT_FOUND, "no such result");
    }
    let path = results_dir(&state, id).join(&name);
    match tokio::fs::File::open(&path).await {
        Ok(f) => {
            // Read to its end, it's marked as sent. A download that breaks off isn't: the body is
            // dropped there, or at a read error, and never gets to the end.
            let end = futures::stream::once(async move { crate::results::sent(&path) })
                .filter_map(|()| std::future::ready(None));
            let whole = tokio_util::io::ReaderStream::new(f).chain(end);
            ([(header::CONTENT_TYPE, "application/zstd")], Body::from_stream(whole)).into_response()
        }
        Err(_) if job.artifacts.contains(&name) => json_error(
            StatusCode::GONE,
            "these files are gone: they're kept for an hour once fetched, for a day otherwise; run the job again",
        ),
        Err(_) => json_error(StatusCode::NOT_FOUND, "no such result"),
    }
}

pub fn admin_routes() -> Router<AppState> {
    Router::new()
        .route("/api/builders", get(list))
        .route("/api/builders/self", axum::routing::delete(remove_self))
        .route("/api/builders/edit/{name}", axum::routing::patch(edit))
        .route("/api/builders/status/{name}", get(status))
        .route("/api/builders/pause/{name}", axum::routing::post(pause))
}

/// `flow builder status`: a builder's machine and its jobs, every two seconds.
async fn status(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    if !matches!(actor, Actor::Device { .. } | Actor::Owner { .. }) {
        return json_error(StatusCode::FORBIDDEN, "for your machines");
    }
    let Some(b) = crate::remote::servers(&state).into_iter().find(|s| s.name.eq_ignore_ascii_case(&name)) else {
        return json_error(StatusCode::NOT_FOUND, format!("no builder called {name}"));
    };
    let (probe, paused) = {
        let live = state.remote.lock().unwrap_or_else(|e| e.into_inner());
        let l = live.servers.get(&b.name);
        (l.map(|l| l.probe.clone()).unwrap_or_default(), l.is_some_and(|l| l.paused))
    };
    let n = b.name.clone();
    let jobs = state.db.run(async move |c| crate::remote::recent(c, Some(&n), 30).await).await.unwrap_or_default();
    let hello = hub().hello(&b.name);
    let now = crate::util::now_ms();
    Json(json!({
        "name": b.name,
        "online": hub().is_online(&b.name),
        "paused": paused,
        "version": hello.as_ref().map(|h| h.0.clone()),
        "slots": b.slots,
        "probe": {
            "at": probe.at, "model": probe.model.trim(), "threads": probe.threads, "busy": probe.busy, "builds": probe.builds,
            "mem_total_gb": probe.mem_total_gb, "mem_free_gb": probe.mem_free_gb, "mem_builds_gb": probe.mem_builds_gb,
            "gpu_name": probe.gpu_name, "gpu_util": probe.gpu_util,
            "disk_free_gb": probe.disk_free_gb, "disk_total_gb": probe.disk_total_gb,
        },
        "jobs": jobs.iter().map(|j| json!({
            "id": j.id, "project": j.project, "command": j.command_line(), "state": j.state, "reason": j.reason,
            "exit_code": j.exit_code, "threads": j.threads, "slot": j.slot, "lines": j.lines, "warnings": j.warnings, "errors": j.errors,
            "seconds": j.started_at.map(|s| (j.finished_at.unwrap_or(now) - s) / 1000),
            "commit": j.commit_sha.chars().take(7).collect::<String>(),
        })).collect::<Vec<_>>(),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct PauseBody {
    paused: bool,
}

/// `p` in `flow builder status`: pause or resume the builds there, as the Machine page's button.
async fn pause(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    Json(b): Json<PauseBody>,
) -> Response {
    if !matches!(actor, Actor::Device { .. } | Actor::Owner { .. }) {
        return json_error(StatusCode::FORBIDDEN, "for your machines");
    }
    let Some(server) = crate::remote::servers(&state).into_iter().find(|s| s.name.eq_ignore_ascii_case(&name)) else {
        return json_error(StatusCode::NOT_FOUND, format!("no builder called {name}"));
    };
    if let Err(e) = crate::remote::set_paused(&state, &server.name, b.paused).await {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"));
    }
    let what = if b.paused {
        format!("paused builds on {}", server.name)
    } else {
        format!("resumed builds on {}", server.name)
    };
    activity::write(&state.db, Entry::new(&actor, Via::Cli, Action::Run, what)).await;
    Json(json!({"paused": b.paused})).into_response()
}

/// `flow builder list`: every builder, online or not, with its limits.
async fn list(State(state): State<AppState>, Extension(actor): Extension<Actor>) -> Response {
    if !matches!(actor, Actor::Device { .. } | Actor::Owner { .. }) {
        return json_error(StatusCode::FORBIDDEN, "for your machines");
    }
    let servers = crate::remote::servers(&state);
    let jobs = state
        .db
        .run(async |c| {
            let v = q!("SELECT server, count(*) FROM remote_jobs WHERE state IN ('queued', 'running', 'paused') GROUP BY server").rows(c).await.map(|v| v.into_iter().map(|r| -> anyhow::Result<_> { let r = &r; Ok((r.get::<String>(0)?, r.get::<i64>(1)?)) }))?.collect::<Result<std::collections::HashMap<_, _>, _>>()?;
            Ok(v)
        })
        .await
        .unwrap_or_default();
    let rows: Vec<serde_json::Value> = servers
        .iter()
        .map(|b| {
            let online = hub().is_online(&b.name);
            let hello = hub().hello(&b.name);
            json!({
                "name": b.name, "kind": "daemon", "online": online,
                "version": hello.as_ref().map(|h| h.0.clone()), "threads": hello.as_ref().map(|h| h.1), "memory_gb": hello.as_ref().map(|h| h.2),
                "min_threads": b.min_threads, "min_memory_gb": b.min_memory_gb, "reserve_memory_gb": b.reserve_memory_gb, "keep_days": b.keep_days, "slots": b.slots,
                "jobs": jobs.get(&b.name).copied().unwrap_or(0),
            })
        })
        .collect();
    Json(json!({"builders": rows})).into_response()
}

#[derive(Deserialize)]
struct Edit {
    name: Option<String>,
    min_threads: Option<f64>,
    min_memory_gb: Option<f64>,
    reserve_memory_gb: Option<f64>,
    keep_days: Option<i64>,
    slots: Option<i64>,
}

/// `flow builder edit`: its name and limits, from a connected machine (the owner, 2026-11-13).
async fn edit(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    Json(e): Json<Edit>,
) -> Response {
    if !matches!(actor, Actor::Device { .. } | Actor::Owner { .. }) {
        return json_error(StatusCode::FORBIDDEN, "for your machines");
    }
    let Some(mut b) = crate::remote::servers(&state).into_iter().find(|s| s.name == name) else {
        return json_error(StatusCode::NOT_FOUND, format!("no builder called {name}"));
    };
    if let Some(v) = e.min_threads {
        b.min_threads = v;
    }
    if let Some(v) = e.min_memory_gb {
        b.min_memory_gb = v;
    }
    if let Some(v) = e.reserve_memory_gb {
        b.reserve_memory_gb = v;
    }
    if let Some(v) = e.keep_days {
        b.keep_days = v;
    }
    if let Some(v) = e.slots {
        b.slots = v;
    }
    let (n, b2) = (name.clone(), b.clone());
    if let Err(err) = state.db.run(async move |c| crate::remote::set_limits(c, &n, &b2).await).await {
        return json_error(StatusCode::BAD_REQUEST, format!("{err:#}"));
    }
    let mut now_called = name.clone();
    if let Some(new) = e.name.filter(|n| n != &name) {
        let (old, n2) = (name.clone(), new.clone());
        if let Err(err) = state.db.run(async move |c| crate::remote::rename_server(c, &old, &n2).await).await {
            return json_error(StatusCode::BAD_REQUEST, format!("{err:#}"));
        }
        hub().drop_builder(&name);
        now_called = new;
    }
    crate::remote::reload(&state).await;
    activity::write(
        &state.db,
        Entry::new(&actor, Via::Api, Action::Write, format!("builder {name} edited (now {now_called})")),
    )
    .await;
    Json(json!({"name": now_called})).into_response()
}

/// `flow builder remove` on the builder itself: it leaves, and its token stops working.
async fn remove_self(State(state): State<AppState>, Extension(actor): Extension<Actor>) -> Response {
    let Some(name) = builder_of(&state, &actor).await else {
        return json_error(StatusCode::FORBIDDEN, "a builder removes itself with its own token");
    };
    let n = name.clone();
    if let Err(e) = state.db.run(async move |c| crate::remote::remove_server(c, &n).await).await {
        return json_error(StatusCode::CONFLICT, format!("{e:#}"));
    }
    hub().drop_builder(&name);
    crate::remote::reload(&state).await;
    activity::write(&state.db, Entry::new(&actor, Via::Api, Action::Write, format!("builder {name} removed itself")))
        .await;
    Json(json!({"removed": name})).into_response()
}
