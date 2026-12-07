//! The bell (see `crate::notifications`): a panel under it (a sheet on the phone). Opening it marks
//! everything read; what was new keeps its dot while it's open.

use askama::Template;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};

use super::pages::render;
use super::{AppResult, AppState};
use crate::auth::Actor;
use crate::util::{ago, now_ms};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/notifications", get(page))
        .route("/notifications/panel", get(panel))
        .route("/notifications/read", post(read))
}

pub struct Row {
    pub title: String,
    pub body: String,
    pub url: String,
    pub icon: &'static str,
    pub tone: &'static str,
    pub meta: String,
    pub unread: bool,
}

fn rows(items: Vec<crate::notifications::Item>) -> Vec<Row> {
    let now = now_ms();
    items
        .into_iter()
        .map(|i| {
            let (icon, tone, what) = match i.kind.as_str() {
                "question" => ("question", "accent", "Question"),
                "build" => ("build", "ok", "Build"),
                "review" => ("merge", "ok", "To review"),
                "urgent" => ("bell", "bad", "Urgent"),
                _ => ("bell", "", "Test"),
            };
            Row {
                meta: format!("{what} · {}", ago(i.at, now)),
                title: i.title,
                body: i.body,
                url: i.url,
                icon,
                tone,
                unread: i.unread,
            }
        })
        .collect()
}

#[derive(Template)]
#[template(path = "notify_panel.html")]
struct Panel {
    fresh: Vec<Row>,
    earlier: Vec<Row>,
    /// When the newest one shown came in: the script marks read up to it.
    upto: i64,
}

/// The panel's content (the script fetches it, then marks what it showed read).
async fn panel(State(state): State<AppState>, Extension(actor): Extension<Actor>) -> AppResult<Response> {
    actor.require_owner()?;
    let person = actor.person().unwrap_or(0);
    let items = state.db.run(async move |c| crate::notifications::list(c, person, 100).await).await?;
    let upto = items.iter().map(|i| i.at).max().unwrap_or(0);
    let (fresh, earlier) = rows(items).into_iter().partition(|r| r.unread);
    render(Panel { fresh, earlier, upto })
}

/// Notifications are the bell's panel only (the owner, 2026-11-18, D-204): a browser going to
/// this address gets the dashboard with the panel open (see `dialogs_over_pages`); anything else
/// is sent there.
async fn page() -> Response {
    Redirect::to("/").into_response()
}

#[derive(serde::Deserialize)]
struct ReadQuery {
    /// The newest the panel showed (`Panel::upto`); without it, all of them.
    upto: Option<i64>,
}

async fn read(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<ReadQuery>,
) -> AppResult<Response> {
    actor.require_owner()?;
    let me = actor.person().unwrap_or(0);
    let until = q.upto.unwrap_or(i64::MAX);
    let n = state.db.run(async move |c| crate::notifications::mark_read(c, me, until).await).await?;
    Ok(Json(serde_json::json!({"read": n})).into_response())
}
