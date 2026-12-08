//! The consultant in Settings: on and off, its state, how to reach it (see crate::consultant). A
//! watchdog keeps it running while it's on, and reads its conversations for the Log, Usage and
//! Conversations.

use axum::extract::State;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::post;
use axum::{Extension, Router};

use super::{AppResult, AppState, ClientIp};
use crate::activity::{self, Action, Entry, Via};
use crate::auth::Actor;
use crate::consultant;
use crate::q;

pub fn routes() -> Router<AppState> {
    Router::new().route("/settings/consultant/on", post(on)).route("/settings/consultant/off", post(off))
}

/// Does the server run as a user of its own (not the agents')?
fn separate_user(state: &AppState) -> bool {
    !state.config.agents_home.is_empty() && consultant::own_home() != std::path::Path::new(&state.config.agents_home)
}

/// What the Settings section shows.
pub struct View {
    pub on: bool,
    pub running: bool,
    /// Waiting at Claude Code's trust question.
    pub waiting_trust: bool,
    pub link: Option<String>,
    pub attach: String,
    pub error: Option<String>,
    /// Its token's last characters (the Settings page fills it in).
    pub token_hint: Option<String>,
}

pub async fn view(state: &AppState) -> View {
    let folder = consultant::dir(&state.config.data_dir());
    let f2 = folder.clone();
    let (on, link, error) = state
        .db
        .run(async move |c| {
            let error: Option<String> =
                q!("SELECT value FROM settings WHERE name = 'consultant.error'").one(c).await.ok();
            Ok((consultant::is_on(c).await?, consultant::session_link(c, &f2).await?, error.filter(|e| !e.is_empty())))
        })
        .await
        .unwrap_or((false, None, None));
    let running = consultant::running(&state.config.data_dir()).await;
    View {
        on,
        running,
        waiting_trust: running && consultant::waiting_for_trust(&state.config.data_dir()).await,
        link,
        attach: consultant::attach_command(&state.config.data_dir()),
        error,
        token_hint: None,
    }
}

async fn note_error(state: &AppState, e: &str) {
    let e = e.to_owned();
    let _ = state
        .db
        .run(async move |c| {
            q!("INSERT INTO settings (name, value) VALUES ('consultant.error', ?1) ON CONFLICT (name) DO UPDATE SET value = excluded.value", e).exec(c).await?;
            Ok(())
        })
        .await;
}

/// Sets its folder up with a fresh token and starts it.
async fn bring_up(state: &AppState) -> anyhow::Result<()> {
    consultant::login_ok().await?;
    let data = state.config.data_dir();
    let token = state.db.run(async |c| consultant::new_token(c).await).await?;
    let folder = consultant::write_folder(&data, &token, &state.config.public_url, &state.config.flow_bin())?;
    let resume = state.db.run(async |c| consultant::resume_first(c).await).await?;
    // With a user of its own, the server trusts the folder for Claude Code (no question to answer
    // on the first start); sharing the agents' user, the owner answers it once in tmux.
    if separate_user(state) {
        match consultant::trust_folder(&folder) {
            Ok(true) => tracing::info!("trusted the consultant's folder for Claude Code"),
            Ok(false) => {}
            Err(e) => {
                tracing::warn!("couldn't trust the consultant's folder ({e:#}); answer the trust question in tmux")
            }
        }
    }
    let history = consultant::has_history(&consultant::transcripts_root(), &folder);
    consultant::start(&data, &folder, resume.as_deref(), history).await?;
    if resume.is_some() {
        state
            .db
            .run(async |c| {
                q!("DELETE FROM settings WHERE name = 'consultant.resume'").exec(c).await?;
                Ok(())
            })
            .await?;
    }
    note_error(state, "").await;
    Ok(())
}

async fn on(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ip): Extension<ClientIp>,
) -> AppResult<Response> {
    actor.require_owner()?;
    if let Err(e) = consultant::login_ok().await {
        note_error(&state, &format!("{e:#}")).await;
        return Ok(Redirect::to("/settings?s=consultant").into_response());
    }
    state.db.run(async |c| consultant::set_on(c, true).await).await?;
    if !consultant::running(&state.config.data_dir()).await
        && let Err(e) = bring_up(&state).await
    {
        note_error(&state, &format!("{e:#}")).await;
    }
    activity::write(&state.db, Entry::new(&actor, Via::Page, Action::Write, "consultant switched on").ip(Some(ip.0)))
        .await;
    Ok(Redirect::to("/settings?s=consultant").into_response())
}

async fn off(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ip): Extension<ClientIp>,
) -> AppResult<Response> {
    actor.require_owner()?;
    state.db.run(async |c| consultant::set_on(c, false).await).await?;
    let _ = consultant::stop(&state.config.data_dir()).await;
    activity::write(&state.db, Entry::new(&actor, Via::Page, Action::Write, "consultant switched off").ip(Some(ip.0)))
        .await;
    Ok(Redirect::to("/settings?s=consultant").into_response())
}

/// Every minute while it's on: restart it if it's gone (it continues its conversation), and read
/// what's new in its conversations.
pub fn spawn_watchdog(state: AppState) {
    let every = std::time::Duration::from_secs(60);
    crate::background::supervise(state, "consultant watchdog", Some(every), move |state, beat| async move {
        let mut tick = tokio::time::interval(every);
        loop {
            tick.tick().await;
            let on = state.db.run(async |c| consultant::is_on(c).await).await.unwrap_or(false);
            if !on {
                beat.round();
                continue;
            }
            if !consultant::running(&state.config.data_dir()).await {
                tracing::info!("the consultant isn't running; starting it");
                if let Err(e) = bring_up(&state).await {
                    tracing::warn!("the consultant couldn't start: {e:#}");
                    note_error(&state, &format!("{e:#}")).await;
                }
            }
            let (root, folder) = (consultant::transcripts_root(), consultant::dir(&state.config.data_dir()));
            if let Err(e) = state.db.run(async move |c| consultant::ingest(c, &root, &folder).await).await {
                tracing::warn!("the consultant's conversations: {e:#}");
            }
            beat.round();
        }
    });
}
