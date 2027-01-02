//! The Projects list, a project's page (overview, tasks, decisions, questions) and a record's page.

use std::collections::HashMap;

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Form, Router};
use serde::Deserialize;
use serde_json::Value;

use super::pages::{Nav, nav, render};
use super::{AppError, AppResult, AppState, ClientIp};
use crate::activity::{self, Action, Entry, Via};
use crate::auth::Actor;
use crate::markdown;
use crate::projects::{self, Milestone, Project};
use crate::q;
use crate::records::{self, Kind, Record};
use crate::sql::Conn;
use crate::tz::Tz;
use crate::util::{ago, now_ms};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/projects", get(list))
        .route("/p/{slug}", get(project))
        .route("/p/{slug}/plan", get(plan))
        .route("/p/{slug}/plan/{ms}", get(plan_of))
        .route("/p/{slug}/{id}", get(record))
        .route("/p/{slug}/{id}/answer", post(answer))
        .route("/p/{slug}/status", post(set_status))
        .route("/p/{slug}/setup-code", post(setup_code))
        .route("/p/{slug}/settings", get(settings_page).post(save_settings))
}

/// The Settings tab's form: every detail an agent can set with update_project, the owner here (the
/// owner, 2026-11-11: "a settings tab for projects where the user can archive it or rename it in
/// agent flow, or add / edit other metadata"). Lists are one per line; the stack is comma-separated.
#[derive(Deserialize, Default)]
struct SettingsForm {
    name: String,
    description: String,
    repo: String,
    checkout: String,
    machine: String,
    model: String,
    effort: String,
    ports: String,
    build_product: String,
    #[serde(default)]
    merge_method: String,
    /// The builders its agent may use (D-327), each a checkbox named `builders`.
    #[serde(default)]
    builders: Vec<String>,
    /// Where a job without `--server` goes; the first checked one if it isn't checked.
    #[serde(default)]
    default_builder: String,
    /// The external APIs its agent may call (D-339), each a checkbox named `apis`.
    #[serde(default)]
    apis: Vec<String>,
}

impl SettingsForm {
    /// From the form's pairs: `builders` comes once per checked builder, which a struct can't take.
    fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        let mut f = Self::default();
        for (k, v) in pairs {
            match k.as_str() {
                "name" => f.name = v,
                "description" => f.description = v,
                "repo" => f.repo = v,
                "checkout" => f.checkout = v,
                "machine" => f.machine = v,
                "model" => f.model = v,
                "effort" => f.effort = v,
                "ports" => f.ports = v,
                "build_product" => f.build_product = v,
                "merge_method" => f.merge_method = v,
                "builders" => f.builders.push(v),
                "default_builder" => f.default_builder = v,
                "apis" => f.apis.push(v),
                _ => {}
            }
        }
        f
    }
}

async fn save_settings(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ip): Extension<ClientIp>,
    Path(slug): Path<String>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    actor.require_owner()?;
    let f = SettingsForm::from_pairs(pairs);
    if f.name.trim().is_empty() {
        return settings_refused(&state, &actor, &slug, f, "name").await;
    }
    if !f.repo.trim().is_empty() && crate::github::check_repo(f.repo.trim()).is_err() {
        return settings_refused(&state, &actor, &slug, f, "repo").await;
    }
    let lines = |s: &str| s.lines().map(str::to_owned).collect::<Vec<_>>();
    let patch = projects::ProjectPatch {
        name: Some(f.name.clone()),
        description: Some(f.description.clone()),
        repo: Some(f.repo.clone()),
        checkout: Some(f.checkout.clone()),
        machine: Some(f.machine.clone()),
        model: Some(f.model.clone()),
        effort: Some(f.effort.clone()),
        ports: Some(lines(&f.ports)),
        build_product: Some(f.build_product.clone()),
        merge_method: if f.merge_method.is_empty() { None } else { Some(f.merge_method.clone()) },
        ..Default::default()
    };
    let (s, who) = (slug.clone(), actor.name());
    let (builders, default, mut apis) = (f.builders.clone(), f.default_builder.clone(), f.apis.clone());
    let result = state
        .db
        .run(async move |c| {
            // All or nothing (NEW-3, 03-6): a check that refuses leaves every field as it was.
            let mut tx = crate::sql::tx(c).await?;
            let p = projects::require(&mut tx, &s).await?;
            let known = crate::remote::load_servers(&mut tx).await?;
            if builders.iter().any(|b| !known.iter().any(|k| &k.name == b)) {
                return Ok(Err("server"));
            }
            let before = crate::remote::project_builders(&mut tx, p.id).await?;
            let default =
                if builders.contains(&default) { default } else { builders.first().cloned().unwrap_or_default() };
            let mut sorted = builders.clone();
            sorted.sort();
            sorted.dedup();
            let mut had: Vec<String> = before.iter().map(|b| b.name.clone()).collect();
            had.sort();
            let new_default = before.first().map(|b| b.name.as_str()).unwrap_or("") != default;
            let new_server = had != sorted || new_default;
            let mut changed = match projects::update(&mut tx, p.id, &patch, &who).await {
                Ok(changed) => changed,
                Err(e) if format!("{e:#}").contains("build") || format!("{e:#}").contains("product") => {
                    return Ok(Err("product"));
                }
                Err(e) => return Err(e),
            };
            if new_server {
                crate::remote::set_project_builders(&mut tx, p.id, &sorted, &default).await?;
                changed.push("build servers");
            }
            let known = crate::extapis::list(&mut tx).await?;
            if apis.iter().any(|a| !known.iter().any(|k| &k.name == a)) {
                return Ok(Err("api"));
            }
            apis.sort();
            apis.dedup();
            let had: Vec<String> =
                crate::extapis::of_project(&mut tx, p.id).await?.into_iter().map(|a| a.name).collect();
            if had != apis {
                crate::extapis::set_for_project(&mut tx, p.id, &apis).await?;
                changed.push("external APIs");
                // Its agent finds out by itself.
                let now = if apis.is_empty() { "none".to_owned() } else { apis.join(", ") };
                let what = format!("External APIs you may use now: {now} (hello's external_apis says how)");
                records::event(&mut tx, Some(p.id), None, "api.changed", &what, &who).await?;
            }
            tx.commit().await?;
            Ok(Ok(changed))
        })
        .await;
    match result {
        Ok(Ok(changed)) => {
            if !changed.is_empty() {
                let what = format!("project settings changed: {}", changed.join(", "));
                let e = Entry::new(&actor, Via::Page, Action::Write, what).project(slug.clone()).ip(Some(ip.0));
                activity::write(&state.db, e).await;
            }
            Ok(Redirect::to(&format!("/p/{slug}/settings?settings=saved")).into_response())
        }
        Ok(Err(code)) => settings_refused(&state, &actor, &slug, f, code).await,
        Err(e) => {
            tracing::warn!("saving {slug}'s settings: {e:#}");
            settings_refused(&state, &actor, &slug, f, "failed").await
        }
    }
}

/// A save that was refused: the settings page again with what was typed and why, never the stored
/// values in its place (T-194). The form is marked unsaved, so closing it asks first.
async fn settings_refused(
    state: &AppState,
    actor: &Actor,
    slug: &str,
    f: SettingsForm,
    code: &str,
) -> AppResult<Response> {
    let s = slug.to_owned();
    let (p, servers, apis) = state
        .db
        .run(async move |c| {
            let p = projects::require(c, &s).await?;
            let servers = builder_picks(c, &[]).await?;
            let apis = api_picks(c, p.id, None).await?;
            Ok((p, servers, apis))
        })
        .await?;
    let builders = servers.into_iter().map(|b| BuilderPick { on: f.builders.contains(&b.name), ..b }).collect();
    let apis = apis.into_iter().map(|a| ApiPick { on: f.apis.contains(&a.name), ..a }).collect();
    let edit = EditView {
        apis,
        default_builder: f.default_builder.clone(),
        builders,
        models: super::new_project::choices(super::new_project::MODELS, &f.model),
        efforts: super::new_project::choices(super::new_project::EFFORTS, &f.effort),
        name: f.name,
        description: f.description,
        repo: f.repo,
        checkout: f.checkout,
        machine: f.machine,
        model: f.model,
        effort: f.effort,
        ports: f.ports,
        build_product: f.build_product,
    };
    let notice = settings_notice(Some(code)).map(|(t, _)| t);
    render(SettingsPage {
        nav: nav(state, actor, "/projects").await.in_project(state, &p.slug, "settings").await,
        slug: p.slug,
        name: p.name,
        status: p.status,
        edit,
        notice,
        notice_bad: true,
        unsaved: true,
    })
}

#[derive(Deserialize)]
struct StatusForm {
    status: String,
}

/// Archive a project, or bring it back (the owner, 2026-11-11: "how do I delete (or rather
/// archive) projects?"). Nothing is deleted: an archived project leaves the Dashboard, the
/// waiting count and the project list, and its page and records stay.
async fn set_status(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ip): Extension<ClientIp>,
    Path(slug): Path<String>,
    Form(f): Form<StatusForm>,
) -> AppResult<Response> {
    actor.require_owner()?;
    if !matches!(f.status.as_str(), "active" | "archived") {
        return Err(AppError::BadRequest("status is active or archived".into()));
    }
    let (s, st, who) = (slug.clone(), f.status.clone(), actor.name());
    let name = state
        .db
        .run(async move |c| {
            let p = projects::require(c, &s).await?;
            projects::update(c, p.id, &projects::ProjectPatch { status: Some(st), ..Default::default() }, &who).await?;
            Ok(p.name)
        })
        .await?;
    let what = if f.status == "archived" { "archived" } else { "restored" };
    let e = Entry::new(&actor, Via::Page, Action::Write, format!("project {name} {what}"))
        .project(slug.clone())
        .ip(Some(ip.0));
    activity::write(&state.db, e).await;
    Ok(Redirect::to(&format!("/p/{slug}")).into_response())
}

/// Project settings as a dialog over the project page (the owner, 2026-11-18, D-205): the details
/// form and archiving. Opened directly, it's the project page with the dialog over it.
#[derive(Template)]
#[template(path = "project_settings.html")]
struct SettingsPage {
    nav: Nav,
    slug: String,
    name: String,
    status: String,
    edit: EditView,
    notice: Option<String>,
    notice_bad: bool,
    /// The form holds what a refused save gave back: closing asks before it's dropped.
    unsaved: bool,
}

#[derive(Deserialize, Default)]
struct SettingsQuery {
    settings: Option<String>,
}

async fn settings_page(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(slug): Path<String>,
    Query(q): Query<SettingsQuery>,
) -> AppResult<Response> {
    actor.require_owner()?;
    let (p, edit) = state
        .db
        .run(async move |c| {
            let p = projects::require(c, &slug).await?;
            let edit = edit_view(c, &p).await?;
            Ok((p, edit))
        })
        .await?;
    let (notice, notice_bad) = settings_notice(q.settings.as_deref()).map_or((None, false), |(t, bad)| (Some(t), bad));
    render(SettingsPage {
        nav: nav(&state, &actor, "/projects").await.in_project(&state, &p.slug, "settings").await,
        slug: p.slug,
        name: p.name,
        status: p.status,
        edit,
        notice,
        notice_bad,
        unsaved: false,
    })
}

/// Every builder, as a row of a project's Settings, those in `on` checked.
async fn builder_picks(c: &mut Conn, on: &[String]) -> anyhow::Result<Vec<BuilderPick>> {
    let hub = crate::builders::hub();
    let os: std::collections::HashMap<String, String> = q!("SELECT name, os FROM build_servers")
        .rows(c)
        .await?
        .iter()
        .map(|r| Ok((r.get(0)?, crate::remote::os_label(&r.get::<String>(1)?))))
        .collect::<anyhow::Result<_>>()?;
    Ok(crate::remote::load_servers(c)
        .await?
        .into_iter()
        .map(|b| {
            let online = hub.is_online(&b.name);
            let os = os.get(&b.name).cloned().unwrap_or_default();
            let state = if os.is_empty() {
                (if online { "online" } else { "offline" }).to_owned()
            } else {
                format!("{} · {os}", if online { "online" } else { "offline" })
            };
            BuilderPick { on: on.contains(&b.name), online, state, description: b.description, name: b.name }
        })
        .collect())
}

/// Every external API, as a row of a project's Settings, those its agent may use checked (those in
/// `on`, when given).
async fn api_picks(c: &mut Conn, project_id: i64, on: Option<&[String]>) -> anyhow::Result<Vec<ApiPick>> {
    let calls = crate::extapis::calls_today(c).await?;
    Ok(crate::extapis::list(c)
        .await?
        .into_iter()
        .map(|a| {
            let on = on.is_some_and(|l| l.contains(&a.name));
            let today = calls.iter().find(|(n, p, _)| *n == a.name && *p == project_id).map_or(0, |(_, _, n)| *n);
            let ready = a.refused_at.is_none();
            let state = match (ready, today) {
                (false, _) => "key refused".to_owned(),
                (true, 0) => "ready".to_owned(),
                (true, 1) => "1 call today".to_owned(),
                (true, n) => format!("{n} calls today"),
            };
            ApiPick { on, ready, state, title: a.title, description: a.description, name: a.name }
        })
        .collect())
}

async fn edit_view(c: &mut Conn, p: &Project) -> anyhow::Result<EditView> {
    let mine = crate::remote::project_builders(c, p.id).await?;
    let on: Vec<String> = mine.iter().map(|b| b.name.clone()).collect();
    let apis: Vec<String> = crate::extapis::of_project(c, p.id).await?.into_iter().map(|a| a.name).collect();
    Ok(EditView {
        apis: api_picks(c, p.id, Some(&apis)).await?,
        default_builder: on.first().cloned().unwrap_or_default(),
        builders: builder_picks(c, &on).await?,
        name: p.name.clone(),
        description: p.description.clone(),
        repo: p.repo.clone(),
        checkout: p.checkout.clone(),
        machine: p.machine.clone(),
        model: p.model.clone(),
        effort: p.effort.clone(),
        models: super::new_project::choices(super::new_project::MODELS, &p.model),
        efforts: super::new_project::choices(super::new_project::EFFORTS, &p.effort),
        ports: p.ports.join("\n"),
        build_product: p.build_product.clone(),
    })
}

/// How a settings save went: only fixed messages come from the address. (text, bad)
fn settings_notice(code: Option<&str>) -> Option<(String, bool)> {
    Some(match code? {
        "saved" => ("Saved. The project's agent sees the change the next time it checks.".into(), false),
        "name" => ("The name can't be empty. Nothing was saved.".into(), true),
        "repo" => ("The repository is owner/name, e.g. giosuel/vinculum. Nothing was saved.".into(), true),
        "server" => ("That build server isn't there any more. Nothing was saved.".into(), true),
        "api" => ("That external API isn't there any more. Nothing was saved.".into(), true),
        "product" => (
            "That build product isn't free or isn't a valid name (lowercase letters, digits and dashes). Nothing was saved.".into(),
            true,
        ),
        _ => ("That didn't work; nothing was saved. See the log.".into(), true),
    })
}

/// Sets the project's agent up in its folder, or brings that up to date (the owner, 2026-11-12:
/// "sets up all the agent stuff as well so we don't need the copy paste commands").
#[derive(Template)]
#[template(path = "setup_code.html")]
pub(super) struct SetupCodePage {
    pub(super) nav: Nav,
    pub(super) slug: String,
    pub(super) name: String,
    pub(super) code: String,
    pub(super) public_url: String,
    pub(super) minutes: i64,
}

/// "Set up on another machine" (the owner, 2026-11-13): a setup code for `flow project setup` on
/// that machine, shown once, valid 15 minutes.
async fn setup_code(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ip): Extension<ClientIp>,
    Path(slug): Path<String>,
) -> AppResult<Response> {
    actor.require_owner()?;
    let s = slug.clone();
    let me = actor.clone();
    let (p, code) = state
        .db
        .run(async move |c| {
            let p = projects::require(c, &s).await?;
            let code = crate::onboard::new_setup_code(c, p.id, &me).await?;
            Ok((p, code))
        })
        .await?;
    let e = Entry::new(&actor, Via::Page, Action::Write, "setup code made (Set up on another machine)")
        .project(slug.clone())
        .ip(Some(ip.0));
    activity::write(&state.db, e).await;
    render(SetupCodePage {
        nav: nav(&state, &actor, "/projects").await.in_project(&state, &p.slug, "overview").await,
        slug: p.slug,
        name: p.name,
        code,
        public_url: state.config.public_url.trim_end_matches('/').to_owned(),
        minutes: crate::onboard::SETUP_CODE_MINUTES,
    })
}

#[derive(Deserialize, Default)]
struct ListQuery {
    archived: Option<u8>,
}

// ---------------------------------------------------------------------------------------------
// Shared view pieces

/// One line in a list of records.
pub struct RecordRow {
    pub id: String,
    pub short: String,
    pub url: String,
    pub title: String,
    pub state: String,
    pub sub: String,
}

impl RecordRow {
    pub fn new(r: &Record, sub: String) -> Self {
        Self {
            id: r.ref_id.clone(),
            short: r.short_id(),
            url: r.url(),
            title: r.title.clone(),
            state: r.state.clone(),
            sub,
        }
    }
}

/// "M8 · Text and documents": the active milestone, or the next planned one.
fn current_milestone(ms: &[Milestone]) -> Option<&Milestone> {
    let top = || ms.iter().filter(|m| m.parent_id.is_none());
    top().find(|m| m.state == "active").or_else(|| top().find(|m| m.state == "planned"))
}

/// What waits on the owner per project, as the nav's count has it: open questions and builds to try.
async fn waiting_counts(c: &mut Conn) -> anyhow::Result<HashMap<i64, (i64, i64)>> {
    let rows = q!(format!(
        "SELECT project_id,
                count(CASE WHEN kind = 'question' AND state = 'open' THEN 1 END),
                count(CASE WHEN kind = 'build' AND state = 'published' AND {} THEN 1 END)
         FROM records WHERE kind IN ('question', 'build') GROUP BY project_id",
        crate::sql::Dialect::of(c).json_true("data", "ready_for_feedback")
    ))
    .rows(c)
    .await
    .map(|v| {
        v.into_iter().map(|r| -> anyhow::Result<_> {
            let r = &r;
            Ok((r.get(0)?, (r.get(1)?, r.get(2)?)))
        })
    })?;
    rows.collect::<Result<_, _>>()
}

fn plural(n: i64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

// ---------------------------------------------------------------------------------------------
// Projects list

/// One project on the Projects page: a full-width row (the owner, 2026-11-11, chose this over
/// cards: "lets go with projects: A").
struct ProjectCard {
    slug: String,
    name: String,
    description: String,
    online: bool,
    agent_state: &'static str,
    /// Its agent has never connected: listed small, under Not started.
    not_started: bool,
    facts: String,
    /// Top-level milestones around the current one: (name, "d" done, "n" now, "" planned).
    ms_chips: Vec<(String, &'static str)>,
    milestone: Option<(String, String)>,
    /// "step S2 · 2 of 8 tasks done", and the share done.
    progress: String,
    percent: u32,
    /// What waits on the owner: (chip class, text).
    waits: Vec<(&'static str, String)>,
    /// The project's latest event: "asked Q-1 · 13 h ago".
    last: String,
    /// New tokens per day for 7 days: (bar height %, tip), and the week's total.
    tokens: Vec<(u32, String)>,
    tokens_week: String,
    status: String,
}

#[derive(Template)]
#[template(path = "projects.html")]
struct ProjectsPage {
    nav: Nav,
    cards: Vec<ProjectCard>,
    /// Showing the archived projects instead of the others.
    archived: bool,
    archived_count: usize,
    /// Some project's agent never connected (they're listed small, under Not started).
    any_not_started: bool,
}

async fn list(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<ListQuery>,
    tz: Tz,
) -> AppResult<Response> {
    let now = now_ms();
    let archived = q.archived == Some(1);
    let week_days = tz.days(now, 7);
    let day_names: Vec<String> =
        week_days.iter().take(7).map(|&t| tz.full(t).get(..10).unwrap_or("").to_owned()).collect();
    let cards: Vec<ProjectCard> = state
        .db
        .run(async move |c| {
            let counts = waiting_counts(c).await?;
            let mut cards = Vec::new();
            for p in projects::list(c).await? {
                let ms = projects::milestones(c, p.id).await?;
                let online = p.agent.online(now);
                let facts: Vec<String> = Vec::new();
                // The milestones around the current one, and how far it is.
                let top: Vec<&Milestone> = ms.iter().filter(|m| m.parent_id.is_none()).collect();
                let cur = current_milestone(&ms);
                let cur_i = cur.and_then(|m| top.iter().position(|t| t.id == m.id)).unwrap_or(top.len());
                let from = cur_i.saturating_sub(3);
                let ms_chips = top
                    .iter()
                    .enumerate()
                    .skip(from)
                    .take(6)
                    .map(|(i, m)| {
                        (
                            m.name.clone(),
                            if i < cur_i || m.state == "closed" {
                                "d"
                            } else if i == cur_i {
                                "n"
                            } else {
                                ""
                            },
                        )
                    })
                    .collect();
                let (progress, percent) = match cur {
                    Some(m) => {
                        let ids: Vec<i64> = std::iter::once(m.id)
                            .chain(ms.iter().filter(|s| s.parent_id == Some(m.id)).map(|s| s.id))
                            .collect();
                        let tasks = records::query(
                            c,
                            &records::Query {
                                project_id: Some(p.id),
                                kinds: vec![Kind::Task],
                                milestone_ids: ids,
                                limit: 0,
                                ..Default::default()
                            },
                        )
                        .await?;
                        let done = tasks.iter().filter(|t| t.state == "done").count();
                        let step = ms.iter().find(|s| s.parent_id == Some(m.id) && s.state == "active");
                        let line = match (step, tasks.len()) {
                            (_, 0) => "no tasks yet".to_owned(),
                            (Some(s), n) => format!("step {} · {done} of {n} tasks done", s.name),
                            (None, n) => format!("{done} of {n} tasks done"),
                        };
                        (line, if tasks.is_empty() { 0 } else { (done * 100 / tasks.len()) as u32 })
                    }
                    None => (String::new(), 0),
                };
                let (questions, _) = counts.get(&p.id).copied().unwrap_or((0, 0));
                let mut waits = Vec::new();
                if questions > 0 {
                    waits.push((super::tone::tone("open"), plural(questions, "question", "questions")));
                }
                let merges = crate::prs::merge_order(c, p.id)
                    .await?
                    .iter()
                    .filter(|o| o.after.is_none() && crate::prs::ready_in_order(o).is_ok())
                    .count() as i64;
                if merges > 0 {
                    waits.push((super::tone::tone("ready"), format!("{merges} to merge")));
                }
                let to_test = crate::totest::open_count(c, p.id).await?;
                if to_test > 0 {
                    waits.push((super::tone::tone("to test"), format!("{to_test} to test")));
                }
                let last = records::last_own_event(c, p.id)
                    .await?
                    .map(|e| format!("{} · {}", e.summary, crate::util::ago(e.at, now)))
                    .unwrap_or_default();
                let week = crate::usage::project_days(c, p.id, &week_days).await?;
                let max = week.iter().copied().max().unwrap_or(0).max(1);
                let tokens = week
                    .iter()
                    .enumerate()
                    .map(|(i, &n)| {
                        (
                            ((n * 100) / max) as u32,
                            format!("{}: {}", day_names.get(i).cloned().unwrap_or_default(), crate::usage::short(n)),
                        )
                    })
                    .collect();
                let tokens_week = crate::usage::short(week.iter().sum());
                cards.push(ProjectCard {
                    online,
                    agent_state: if online {
                        "online"
                    } else if p.agent.seen_at.is_some() {
                        "idle"
                    } else {
                        "no agent yet"
                    },
                    not_started: p.agent.seen_at.is_none(),
                    ms_chips,
                    milestone: cur.map(|m| (m.name.clone(), m.title.clone())),
                    progress,
                    percent,
                    waits,
                    last,
                    tokens,
                    tokens_week,
                    facts: facts.join(" · "),
                    status: p.status.clone(),
                    slug: p.slug,
                    name: p.name,
                    description: p.description,
                });
            }
            Ok(cards)
        })
        .await?;
    let archived_count = cards.iter().filter(|c| c.status == "archived").count();
    let cards: Vec<ProjectCard> = cards.into_iter().filter(|c| (c.status == "archived") == archived).collect();
    let any_not_started = cards.iter().any(|c| c.not_started);
    let page_nav = nav(&state, &actor, "/projects").await;
    render(ProjectsPage {
        nav: if archived { page_nav.back_to("/projects", "Projects") } else { page_nav },
        cards,
        archived,
        archived_count,
        any_not_started,
    })
}

fn model_line(p: &Project) -> String {
    match (p.model.as_str(), p.effort.as_str()) {
        ("", "") => String::new(),
        (m, "") => m.into(),
        ("", e) => format!("effort {e}"),
        (m, e) => format!("{m} · effort {e}"),
    }
}

// ---------------------------------------------------------------------------------------------
// A project's page

struct MetaRow {
    label: &'static str,
    value: String,
}

/// An open question on the overview: only the question, the whole card a link that opens it as a
/// dialog on the Questions tab (the owner, 2026-12-13, D-322: "lets remove the "answer" button and
/// jjust make the whole card clickable"; before, it was answered on the card, D-198).
struct QCard {
    short: String,
    /// The Questions tab with this question open (`#dq-…` finds its card there without scripts).
    open: String,
    /// Its milestone, or "project".
    scope: String,
    asked: String,
    blocks: Vec<(String, String)>,
    title: String,
    /// How many options it has (0: answered in the owner's own words).
    options: usize,
}

/// The milestone under way, large at the top of the overview's list.
struct MsItem {
    name: String,
    title: String,
    href: String,
    /// done, now (under way), up (planned) or empty (planned, no tasks yet).
    kind: &'static str,
    /// "25 of 31 tasks · 3 of 5 steps · step D", "no tasks yet".
    counts: String,
    pct: usize,
    /// The release it ends with, or its state.
    tag: String,
    /// On Plan: the milestone the board shows.
    picked: bool,
    /// Shown open, with its step: on the overview the ones under way; never on Plan.
    open: bool,
    /// "Step D · Screens in …".
    step: String,
    /// "since 6 Nov · estimated 279 h · 17 h of agent time".
    sub: String,
}

struct TaskCard {
    short: String,
    url: String,
    title: String,
    step: String,
    sub: String,
    /// Blocked: it waits in To do or In review with a blocked chip (D-307), naming what blocks
    /// it (the questions and tasks linked, else the agent's note).
    blocked: bool,
    blocked_by: Vec<(String, String)>,
    blocked_note: String,
}

struct Column {
    title: &'static str,
    /// Its count (all its tasks, also those folded).
    count: usize,
    tasks: Vec<TaskCard>,
    /// Done: older cards behind "Show all".
    more: Vec<TaskCard>,
}

struct Board {
    title: String,
    /// The milestone's totals.
    summary: String,
    /// A line under the heading: for the tasks without a milestone.
    note: String,
    /// The step rail (the owner, 2026-11-18, D-219): every step; none for a milestone without.
    /// Last, "Not in a step" when tasks sit on the milestone itself.
    rail: Vec<RailStep>,
    /// How many steps the milestone has.
    steps: usize,
    /// The rail's header: "22 done · 1 under way · 1 planned", as the Milestones card says it.
    steps_counts: String,
    /// Parked tasks, folded under the board (D-307: the board has no column for them).
    parked: Vec<TaskCard>,
    /// A milestone with no steps and no tasks: "Nothing on the board yet" instead of columns.
    empty: bool,
    columns: Vec<Column>,
    /// The column shown first on the phone.
    first_col: usize,
}

struct RailStep {
    name: String,
    title: String,
    /// done, now or next.
    class: &'static str,
    /// "4 of 10", "no tasks".
    count: String,
    /// The board for this step; for the picked one, the step's own page (D-308: the step line
    /// above the board that linked to it is gone).
    href: String,
    on: bool,
    /// `href` opens the step's page instead of picking it.
    opens: bool,
}

/// How a task's source reads on the page.
pub(super) fn source_label(source: &str) -> &'static str {
    match source {
        "owner_feedback" => "your feedback",
        "found" => "found while building",
        "review" => "review",
        "bug" => "bug",
        _ => "planned",
    }
}

/// One PR or issue on someone else's repository, or a draft of one, on the project's overview.
pub struct ExtRow {
    icon: &'static str,
    title: String,
    sub: String,
    url: String,
    /// A chip: (class, text), e.g. ("warn", "1 new review").
    chip: Option<(&'static str, String)>,
    /// A button for a draft waiting for the owner.
    review: bool,
}

/// The overview's "External PRs / issues": drafts first, then those still open, then the rest
/// (merged, closed, dropped) folded away. The owner, 2026-11-11: "below project agent and above
/// open questions".
async fn external_rows(c: &mut Conn, all: &[Record], now: i64) -> anyhow::Result<(Vec<ExtRow>, Vec<ExtRow>)> {
    let week_ago = now - 7 * 24 * 3600 * 1000;
    let mut open: Vec<(u8, i64, ExtRow)> = Vec::new();
    let mut done = Vec::new();
    for r in all.iter().filter(|r| r.kind == Kind::Contribution) {
        let number = r.data.get("number").and_then(Value::as_i64);
        let short = |r: &Record| match number {
            Some(n) => format!("{} #{n}", r.str("repo")),
            None => r.str("repo").to_owned(),
        };
        // The PR's or issue's own title, without "repo#n: ".
        let own_title =
            r.title.split_once(": ").filter(|_| number.is_some()).map_or(r.title.as_str(), |(_, t)| t).to_owned();
        if let Some(p) = crate::outgoing::pending(r) {
            let what = match p.kind {
                crate::outgoing::DraftType::Pr => format!("New PR to {}", r.str("repo")),
                crate::outgoing::DraftType::Issue => format!("New issue for {}", r.str("repo")),
                crate::outgoing::DraftType::Comment => format!("Comment on {}", short(r)),
                crate::outgoing::DraftType::Commits => format!("New commits for {}", short(r)),
            };
            let (rank, chip, review) = match p.state {
                "shown" => (0, None, true),
                "sending" => (0, Some((super::tone::tone("running"), "sending".to_owned())), false),
                _ => (1, Some((super::tone::tone("waiting"), "changes asked".to_owned())), false),
            };
            let sub = if p.kind.is_new() { format!("Draft · {}", p.title) } else { format!("Draft · {own_title}") };
            open.push((rank, -r.updated_at, ExtRow { icon: "draft", title: what, sub, url: r.url(), chip, review }));
            continue;
        }
        let icon = if r.str("type") == "issue" { "issue" } else { "pr" };
        let row = |chip| ExtRow { icon, title: short(r), sub: own_title.clone(), url: r.url(), chip, review: false };
        match r.state.as_str() {
            "sent" => {
                let latest: Option<String> = q!(
                    "SELECT summary FROM events WHERE record_id = ?1 AND kind = 'contribution.updated' AND at > ?2
                         ORDER BY seq DESC LIMIT 1",
                    r.id,
                    week_ago
                )
                .opt_one(c)
                .await?;
                // "repo#4: Title: 1 new review (url)" → "1 new review"
                let chip = latest
                    .as_deref()
                    .and_then(|s| s.rsplit_once(" (").map(|(a, _)| a))
                    .and_then(|s| s.rsplit_once(": ").map(|(_, n)| n.to_owned()))
                    .map(|n| ("warn", n));
                open.push((2, -r.updated_at, row(chip)));
            }
            "merged" => done.push(row(Some((super::tone::tone("merged"), "merged".into())))),
            "closed" => done.push(row(Some((super::tone::tone("cancelled"), "closed".into())))),
            "dropped" => done.push(ExtRow {
                icon: "draft",
                title: format!("Draft for {}", r.str("repo")),
                sub: r.title.clone(),
                url: r.url(),
                chip: Some((super::tone::tone("cancelled"), "dropped".into())),
                review: false,
            }),
            _ => {}
        }
    }
    open.sort_by_key(|(rank, t, _)| (*rank, *t));
    Ok((open.into_iter().map(|(_, _, r)| r).collect(), done))
}

struct AgentCard {
    model: String,
    working_on: String,
    seen: String,
    online: bool,
    /// New tokens over the last 7 days, and a bar per day (height in %, its title), oldest first.
    tokens_week: String,
    strip: Vec<(u32, String)>,
}

/// A builder as a row of a project's Settings.
pub struct BuilderPick {
    name: String,
    /// Its agent may use it.
    on: bool,
    online: bool,
    /// "online · macOS".
    state: String,
    /// What it's for, in the owner's words.
    description: String,
}

/// An external API as a row of a project's Settings.
pub struct ApiPick {
    name: String,
    title: String,
    /// Its agent may call it.
    on: bool,
    /// The service takes its key.
    ready: bool,
    /// "3 calls today".
    state: String,
    /// What it's for and the owner's rules.
    description: String,
}

pub struct EditView {
    /// Every external API, those its agent may call checked (D-339).
    apis: Vec<ApiPick>,
    /// Every builder, those its agent may use checked (D-327), and where a job without
    /// `--server` goes.
    builders: Vec<BuilderPick>,
    default_builder: String,
    name: String,
    description: String,
    repo: String,
    checkout: String,
    machine: String,
    model: String,
    effort: String,
    models: Vec<String>,
    efforts: Vec<String>,
    ports: String,
    build_product: String,
}

pub struct ShotCard {
    url: String,
    image: String,
    title: String,
    category: String,
    when: String,
    /// A mockup's state, and whether it links to its design.
    mstate: String,
    design: bool,
}

pub struct ShotView {
    image: String,
    category: String,
    line: String,
    mstate: String,
    design_url: String,
    /// Where the owner's state buttons post.
    state_action: String,
}

pub struct Connect {
    /// Where it's set up, if it is.
    folder: String,
}

#[derive(Template)]
#[template(path = "project.html")]
struct ProjectPage {
    /// The path at the top left: Projects / the project / the tab / the milestone / the step.
    path: Vec<super::pages::PathPart>,
    /// How many things are open to try (the Builds tab's count).
    to_test_open: i64,
    /// The project document's revision and age, for the overview's link to it ("rev 14 · yesterday").
    doc_line: String,
    /// The Notes tab.
    notes: Option<super::notes::NotesView>,
    /// External PRs and issues: open ones and drafts, and the finished ones.
    external: Vec<ExtRow>,
    external_done: Vec<ExtRow>,
    /// The agent's Claude Code session on claude.ai, from its transcripts (remote control).
    session_url: Option<String>,
    nav: Nav,
    /// How to connect its agent, again (the owner, 2026-11-11: "make it so I can still get the
    /// mcp / setup commands for existing projects").
    connect: Option<Connect>,
    slug: String,
    name: String,
    repo: String,
    status: String,
    headline: String,
    tab: String,
    about: Vec<MetaRow>,
    /// The milestone list (D-226): the done ones (folded on the overview and the phone), then
    /// those under way and the planned ones, in their order.
    ms_done: Vec<MsItem>,
    ms_list: Vec<MsItem>,
    /// "Without a milestone": how many tasks, and whether the board shows them (D-218).
    loose_count: usize,
    loose_selected: bool,
    ms_counts: String,
    qcards: Vec<QCard>,
    /// The build server its `flow remote` uses, for the side card.
    server: String,
    board: Option<Board>,
    agent: AgentCard,
    open_questions: Vec<RecordRow>,
    /// The overview's latest decisions in force.
    decisions: Vec<RecordRow>,
    /// The Decisions tab: open questions, filters and the timeline.
    dview: Option<super::decisions::DecisionsView>,
    /// The Builds tab: the newest build, what to try, the earlier builds.
    bview: Option<super::buildstab::BuildsView>,
    /// The Settings tab's form, filled with the project's details.
    /// The Screenshots tab: the shown ones (newest first), all of them, and the category filter.
    shots: Vec<ShotCard>,
    shots_all: usize,
    shot_cats: Vec<(String, String, usize, bool)>,
    /// The Pull requests tab: the open PRs in merge order, drafts last (merged on GitHub, D-294).
    prs: Vec<super::buttons::PrLine>,
    prs_total: usize,
    prs_drafts: usize,
    /// Those with a place in the merge order: what "merge them from the top" is said of.
    prs_ready: usize,
    /// PRs of the repository that aren't followed, as the poller last found (T-157): each line
    /// says which and why.
    prs_unfollowed: Vec<String>,
    tabs: &'static [(&'static str, &'static str)],
    releases: Vec<super::buttons::ReleaseRow>,
    /// The repository's tags beside them: releases, and the tags that mark milestones (D-319).
    tags: super::buttons::TagLists,
    notice: Option<String>,
    notice_bad: bool,
    /// Where a pressed button returns to.
    next: String,
}

/// The project page's path: Projects / the project, then the tab, and on Plan the milestone and
/// the step (D-222).
fn project_path(page: &ProjectPage, tab: &str) -> Vec<super::pages::PathPart> {
    use super::pages::PathPart;
    let mut path = vec![PathPart::link("Projects", "/projects")];
    if tab == "overview" {
        path.push(PathPart::here(page.name.clone()));
        return path;
    }
    path.push(PathPart::link(page.name.clone(), format!("/p/{}", page.slug)));
    let label = TABS.iter().find(|(k, _)| *k == tab).map(|(_, l)| *l).unwrap_or("");
    // On Plan the milestone and the step are picks on the same page, so the path ends at the tab
    // (the owner, 2026-11-19: "these all do the same, lets leave it at "plan"").
    path.push(PathPart::here(label));
    path
}

/// The Plan tab (the owner, 2026-11-18, D-219): the milestone under way, or the one named.
async fn plan(
    state: State<AppState>,
    actor: Extension<Actor>,
    slug: Path<String>,
    Query(mut q): Query<TabQuery>,
    tz: Tz,
    headers: HeaderMap,
) -> AppResult<Response> {
    q.tab = Some("plan".into());
    project(state, actor, slug, Query(q), tz, headers).await
}

async fn plan_of(
    state: State<AppState>,
    actor: Extension<Actor>,
    Path((slug, ms)): Path<(String, String)>,
    Query(mut q): Query<TabQuery>,
    tz: Tz,
    headers: HeaderMap,
) -> AppResult<Response> {
    q.tab = Some("plan".into());
    q.ms = Some(ms);
    project(state, actor, Path(slug), Query(q), tz, headers).await
}

#[derive(Deserialize)]
struct TabQuery {
    tab: Option<String>,
    /// After a button: its id and whether it worked.
    ran: Option<i64>,
    ok: Option<u8>,
    /// The Screenshots tab's category filter.
    cat: Option<String>,
    /// The Settings tab's outcome: saved, or why not.
    settings: Option<String>,
    /// After a verdict on something to try: "TT-5.works".
    tried: Option<String>,
    /// The Builds tab's search and filters (see `super::buildstab::Filter`), and every earlier build.
    tq: Option<String>,
    tcat: Option<String>,
    tfrom: Option<String>,
    tstate: Option<String>,
    /// The milestone whose board the overview shows (its name); the current one if left out.
    ms: Option<String>,
    /// A step of that milestone the board shows alone (its name); the whole milestone if left out.
    step: Option<String>,
    /// The Notes tab's search and filters (see `super::notes::Filter`).
    nq: Option<String>,
    ncat: Option<String>,
    nkind: Option<String>,
    nstate: Option<String>,
    nrange: Option<String>,
    /// The Decisions tab's search and filters (see `super::decisions::Filter`).
    dq: Option<String>,
    dscope: Option<String>,
    dstate: Option<String>,
    drange: Option<String>,
    dpage: Option<String>,
    /// After answering a question on the overview: its id.
    answered: Option<String>,
    /// After dropping a release (its trash button): its tag.
    dropped: Option<String>,
}

/// The line shown after pressing a button, from the redirect's query.
fn press_notice(q: &TabQuery) -> (Option<String>, bool) {
    if let Some(a) =
        q.answered.as_deref().filter(|a| a.len() <= 40 && a.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    {
        return (
            Some(format!("Answered {a}: the agent gets your answer word for word, and it's a decision now.")),
            false,
        );
    }
    if let Some(tag) = q.dropped.as_deref().filter(|t| {
        !t.is_empty() && t.len() <= 80 && t.chars().all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c))
    }) {
        return (Some(format!("Dropped {tag}: it won't be tagged. The agent has been told.")), false);
    }
    if let Some(n) = q.tried.as_deref().and_then(super::totest::tried_notice) {
        return (Some(n), false);
    }
    match (q.ran, q.ok) {
        (Some(_), Some(ok)) => (Some(pressed(ok == 1).into()), ok != 1),
        _ => (None, false),
    }
}

/// What a button's press did, from the redirect's `ran` and `ok` (buttons::run_one).
fn pressed(ok: bool) -> &'static str {
    if ok {
        "Done. The agent has been told."
    } else {
        "The command failed; its output is under the button. The agent has been told."
    }
}

/// The project page's tabs, in order. Questions and Decisions are one tab, called Questions (the
/// owner, 2026-11-23, Q-6; 2026-11-24, D-250).
/// `?ms=none`: the board of the tasks without a milestone.
const LOOSE: &str = "none";

/// A milestone's board in Plan, and a step on it. The names go in encoded: they may hold any
/// character but `/`, and a `#`, `?`, `%` or space taken as is opened the wrong board or none (03-7).
pub(super) fn plan_href(slug: &str, ms: &str, step: Option<&str>) -> String {
    let enc = |s: &str| -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect()
    };
    match step {
        Some(step) => format!("/p/{slug}/plan/{}?step={}", enc(ms), enc(step)),
        None => format!("/p/{slug}/plan/{}", enc(ms)),
    }
}

pub(super) const TABS: &[(&str, &str)] = &[
    ("overview", "Overview"),
    ("plan", "Plan"),
    ("questions", "Questions"),
    // The tab keeps its key, so ?tab=prs links still open it (D-318).
    ("prs", "Releases"),
    ("builds", "Builds"),
    ("screenshots", "Screenshots"),
    ("notes", "Notes"),
    ("settings", "Settings"),
];

async fn project(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(slug): Path<String>,
    Query(q): Query<TabQuery>,
    tz: Tz,
    headers: HeaderMap,
) -> AppResult<Response> {
    let (notice, notice_bad) = press_notice(&q);
    if q.tab.as_deref() == Some("settings") {
        let code = q.settings.as_deref().map(|c| format!("?settings={}", super::log::enc(c))).unwrap_or_default();
        return Ok(Redirect::to(&format!("/p/{slug}/settings{code}")).into_response());
    }
    // To test went into Builds (the owner, 2026-11-23, Q-6): its links open Builds.
    if q.tab.as_deref() == Some("to-test") {
        return Ok(Redirect::to(&format!("/p/{slug}?tab=builds")).into_response());
    }
    // Decisions is part of the Questions tab (the owner, 2026-11-24, D-250): its links open it.
    if q.tab.as_deref() == Some("decisions") {
        return Ok(Redirect::to(&format!("/p/{slug}?tab=questions")).into_response());
    }
    // The Tasks tab went (the owner, 2026-11-18, D-218): its links open Plan.
    if q.tab.as_deref() == Some("tasks") {
        return Ok(Redirect::to(&format!("/p/{slug}/plan")).into_response());
    }
    // The overview's board moved to Plan (D-219): old milestone links open it there.
    if q.tab.is_none() && q.ms.is_some() {
        return Ok(
            Redirect::to(&plan_href(&slug, q.ms.as_deref().unwrap_or_default(), q.step.as_deref())).into_response()
        );
    }
    let tab = q.tab.filter(|t| TABS.iter().any(|(k, _)| k == t)).unwrap_or_else(|| "overview".into());
    let now = now_ms();
    let chosen = q.ms.clone();
    let chosen_step = q.step.clone();
    let t = tab.clone();
    let tz_d = tz.clone();
    let tz_b = tz.clone();
    let page = state
        .db
        .run(async move |c| {
            let Some(p) = projects::get(c, &slug).await? else { return Ok(None) };
            let ms = projects::milestones(c, p.id).await?;
            let all =
                records::query(c, &records::Query { project_id: Some(p.id), limit: 0, ..Default::default() }).await?;
            let checkout = (p.checkout.trim().to_owned(), p.machine.trim().to_owned());
            Ok(Some((
                build_project_page(c, p, ms, all, &t, (chosen.as_deref(), chosen_step.as_deref()), now, &tz).await?,
                checkout,
            )))
        })
        .await?
        .ok_or(AppError::NotFound)?;
    let (mut page, (checkout, _)) = page;
    if tab == "screenshots" {
        let mut cats: Vec<(String, usize)> = Vec::new();
        for s in &page.shots {
            match cats.iter_mut().find(|c| c.0 == s.category) {
                Some(c) => c.1 += 1,
                None => cats.push((s.category.clone(), 1)),
            }
        }
        cats.sort();
        let pick = q.cat.clone().filter(|c| cats.iter().any(|x| &x.0 == c));
        let base = format!("/p/{}?tab=screenshots", page.slug);
        let mut pills = vec![("All".to_owned(), base.clone(), page.shots.len(), pick.is_none())];
        for (c, n) in cats {
            let href = format!("{base}&cat={}", super::log::enc(&c));
            let on = pick.as_deref() == Some(c.as_str());
            pills.push((c, href, n, on));
        }
        if let Some(c) = &pick {
            page.shots.retain(|s| &s.category == c);
        }
        page.shot_cats = pills;
    }
    if tab == "overview" && actor.is_owner() {
        page.connect = Some(Connect { folder: checkout.clone() });
    }
    if tab == "notes" {
        let slug = page.slug.clone();
        let filter = super::notes::Filter::new(
            q.nq.as_deref(),
            q.ncat.as_deref(),
            q.nkind.as_deref(),
            q.nstate.as_deref(),
            q.nrange.as_deref(),
        );
        page.notes = Some(
            state
                .db
                .run(async move |c| {
                    let p = projects::require(c, &slug).await?;
                    super::notes::view(c, &slug, p.id, &filter, now).await
                })
                .await?,
        );
    }
    if tab == "builds" {
        let slug = page.slug.clone();
        let filter =
            super::buildstab::Filter::new(q.tq.as_deref(), q.tcat.as_deref(), q.tfrom.as_deref(), q.tstate.as_deref());
        let ua = headers.get(axum::http::header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("");
        let windows_first = ua.contains("Windows");
        let is_owner = actor.is_owner();
        let tz3 = tz_b;
        page.bview = Some(
            state
                .db
                .run(async move |c| {
                    let p = projects::require(c, &slug).await?;
                    super::buildstab::view(c, &slug, p.id, &filter, is_owner, windows_first, now, &tz3).await
                })
                .await?,
        );
    }
    if tab == "questions" {
        let slug = page.slug.clone();
        let filter = super::decisions::Filter::new(
            q.dq.as_deref(),
            q.dscope.as_deref(),
            q.dstate.as_deref(),
            q.drange.as_deref(),
            q.dpage.as_deref(),
        );
        let tz2 = tz_d;
        let me = actor.person();
        page.dview = Some(
            state
                .db
                .run(async move |c| {
                    let p = projects::require(c, &slug).await?;
                    super::decisions::view(c, &slug, p.id, &filter, now, &tz2, me).await
                })
                .await?,
        );
    }
    if tab == "prs" {
        page.prs_total = page.prs.len();
        page.prs_drafts = page.prs.iter().filter(|p| p.draft).count();
        page.prs_ready = page.prs.iter().filter(|p| p.position > 0).count();
        page.prs_unfollowed = crate::poller::unfollowed(&state, &page.slug);
    }
    let next = if tab == "overview" { format!("/p/{}", page.slug) } else { format!("/p/{}?tab={tab}", page.slug) };
    let path = project_path(&page, &tab);
    let page = ProjectPage {
        nav: nav(&state, &actor, "/projects").await.in_project(&state, &page.slug, &tab).await.up(&path),
        path,
        tab,
        notice,
        notice_bad,
        next,
        ..page
    };
    render(page)
}

#[allow(clippy::too_many_arguments)]
async fn build_project_page(
    c: &mut Conn,
    p: Project,
    ms: Vec<Milestone>,
    all: Vec<Record>,
    tab: &str,
    (chosen, chosen_step): (Option<&str>, Option<&str>),
    now: i64,
    tz: &Tz,
) -> anyhow::Result<ProjectPage> {
    let week_days = tz.days(now, 7);
    let week = crate::usage::project_days(c, p.id, &week_days).await?;
    let online = p.agent.online(now);
    let headline = {
        let mut parts = Vec::new();
        parts.push(match (p.agent.session.as_str(), p.agent.seen_at) {
            ("", None) => "no agent has connected yet".into(),
            (s, Some(t)) => format!(
                "agent: {} session, {}",
                if s.is_empty() { "its" } else { s },
                if online { "online now".into() } else { format!("last seen {}", ago(t, now)) }
            ),
            (s, None) => format!("agent: {s}"),
        });
        parts.join(" · ")
    };

    let mut about = Vec::new();
    let mut meta = |label: &'static str, value: String| {
        if !value.is_empty() {
            about.push(MetaRow { label, value });
        }
    };
    meta("About", p.description.clone());
    meta("AI model", model_line(&p));
    meta(
        "Machine",
        match (p.checkout.trim(), p.machine.trim()) {
            ("", m) => m.to_owned(),
            (c, "") => c.to_owned(),
            (c, m) => format!("{c} on {m}"),
        },
    );
    meta("Ports", p.ports.join(", "));

    // The board shows the chosen milestone (a top-level one), else the current one; or, with
    // ?ms=none, the tasks without a milestone (the owner, 2026-11-18, D-218).
    let loose_chosen = chosen.is_some_and(|n| n.eq_ignore_ascii_case(LOOSE));
    let current = if loose_chosen {
        None
    } else {
        chosen
            .and_then(|name| ms.iter().find(|m| m.parent_id.is_none() && m.name.eq_ignore_ascii_case(name)))
            .or_else(|| current_milestone(&ms))
            .cloned()
    };
    // Open questions that block a task, for "blocked by Q-31" on its card.
    let mut blockers: HashMap<i64, Vec<(String, String)>> = HashMap::new();
    {
        let rows = q!("SELECT l.to_id, r.kind, r.number, p.slug FROM links l JOIN records r ON r.id = l.from_id JOIN projects p ON p.id = r.project_id
             JOIN records t ON t.id = l.to_id
             WHERE l.relation = 'blocks' AND r.state IN ('open', 'todo', 'doing', 'blocked') AND t.project_id = ?1", p.id).rows(c).await.map(|v| v.into_iter().map(|r| -> anyhow::Result<_> { let r = &r; Ok((r.get::<i64>(0)?, r.get::<String>(1)?, r.get::<i64>(2)?, r.get::<String>(3)?)) }))?;
        for row in rows {
            let (to, kind, n, slug) = row?;
            if let Ok(k) = Kind::parse(&kind) {
                let short = format!("{}-{n}", k.prefix());
                blockers.entry(to).or_default().push((format!("/p/{slug}/{short}"), short));
            }
        }
    }
    let step_name = |id: Option<i64>| -> String {
        id.and_then(|id| ms.iter().find(|m| m.id == id))
            .filter(|m| m.parent_id.is_some())
            .map(|m| m.name.clone())
            .unwrap_or_default()
    };
    let task_card = |r: &Record| TaskCard {
        short: r.short_id(),
        url: r.url(),
        title: r.title.clone(),
        step: step_name(r.milestone_id),
        sub: match r.state.as_str() {
            "doing" => r
                .data
                .get("started_at")
                .and_then(Value::as_i64)
                .map(|t| format!("started {}", ago(t, now)))
                .unwrap_or_default(),
            "parked" => match r.str("resurface_when") {
                "" => "parked".into(),
                w => format!("comes back {w}"),
            },
            _ => String::new(),
        },
        blocked: r.state == "blocked",
        blocked_by: blockers.get(&r.id).cloned().unwrap_or_default(),
        blocked_note: r.str("blocked_note").to_owned(),
    };
    let tasks: Vec<&Record> = all.iter().filter(|r| r.kind == Kind::Task).collect();

    // The milestones (the owner, 2026-11-19, D-226): one list in their own order on the overview
    // and on Plan: the done ones first, then those under way, then the planned ones. On the
    // overview the ones under way are open; on Plan the picked one is, lit in its place.
    let plan = tab == "plan";
    let ms_href = |name: &str| plan_href(&p.slug, name, None);
    let top: Vec<&Milestone> = ms.iter().filter(|m| m.parent_id.is_none() && m.archived_at.is_none()).collect();
    let item = async |c: &mut Conn, m: &Milestone| -> anyhow::Result<MsItem> {
        let ids = projects::with_steps(&ms, m.id);
        let mine: Vec<&Record> =
            tasks.iter().copied().filter(|t| t.milestone_id.is_some_and(|x| ids.contains(&x))).collect();
        let counted: Vec<&Record> =
            mine.iter().copied().filter(|t| !matches!(t.state.as_str(), "skipped" | "archived")).collect();
        let done = counted.iter().filter(|t| t.state == "done").count();
        let steps: Vec<&Milestone> =
            ms.iter().filter(|s| s.parent_id == Some(m.id) && s.archived_at.is_none()).collect();
        let steps_done = steps.iter().filter(|s| s.state == "closed").count();
        let step_now =
            steps.iter().find(|s| s.state == "active").or_else(|| steps.iter().find(|s| s.state != "closed")).copied();
        let kind = match m.state.as_str() {
            "closed" => "done",
            "active" => "now",
            _ if counted.is_empty() && steps.is_empty() => "empty",
            _ => "up",
        };
        let plural_steps = |n: usize| if n == 1 { "1 step".to_owned() } else { format!("{n} steps") };
        let counts = match kind {
            "done" => {
                let mut c = plural(counted.len() as i64, "task", "tasks");
                if let Some(t) = m.closed_at {
                    c.push_str(&format!(" · {}", tz.day(t)));
                }
                c
            }
            "now" => {
                let mut c = format!("{done} of {} tasks", counted.len());
                if !steps.is_empty() {
                    c.push_str(&format!(" · {steps_done} of {} steps", steps.len()));
                }
                if let Some(s) = step_now {
                    c.push_str(&format!(" · step {}", s.name));
                }
                c
            }
            "empty" => "no tasks yet".into(),
            _ => {
                let mut c = plural(counted.len() as i64, "task", "tasks");
                if !steps.is_empty() {
                    c.push_str(&format!(" · {}", plural_steps(steps.len())));
                }
                c
            }
        };
        let picked = plan && current.as_ref().is_some_and(|c| c.id == m.id);
        // On the overview the ones under way show their step; on Plan the list stays plain, the
        // picked row only marked (the owner, 2026-12-07: "a regular list whose entries are not
        // expanding when selected").
        let open = !plan && kind == "now";
        // What an open row says: the step under way, then since when, the totals, the release.
        let (step, sub) = if open {
            let step = step_now.map(|s| format!("Step {} · {}", s.name, s.title)).unwrap_or_default();
            let mut sub = Vec::new();
            if let Some(t) = m.started_at {
                sub.push(format!("since {}", tz.day(t)));
            }
            let est: i64 = counted.iter().map(|t| crate::times::estimate_min(t)).sum();
            if est > 0 {
                sub.push(format!("estimated {}", crate::times::fmt_min(est)));
            }
            let spent = crate::times::times_of(c, &p.slug, &counted, now).await?.total_ms;
            if spent > 0 {
                sub.push(format!("{} of agent time", crate::times::fmt_ms(spent)));
            }
            if kind == "empty" {
                sub.push("not planned in detail yet: the agent adds its steps and tasks when it comes up".into());
            }
            (step, sub.join(" · "))
        } else {
            (String::new(), String::new())
        };
        Ok(MsItem {
            name: m.name.clone(),
            title: m.title.clone(),
            href: ms_href(&m.name),
            kind,
            counts,
            pct: if kind == "done" { 100 } else { (done * 100).checked_div(counted.len()).unwrap_or(0) },
            tag: match (kind, m.tag.as_str()) {
                ("done" | "now", t) if !t.is_empty() => t.to_owned(),
                ("done", _) => "done".into(),
                ("now", _) => "under way".into(),
                _ => "planned".into(),
            },
            picked,
            open,
            step,
            sub,
        })
    };
    let mut ms_done: Vec<MsItem> = Vec::new();
    let mut ms_list: Vec<MsItem> = Vec::new();
    for m in top.iter().filter(|m| m.state == "closed") {
        ms_done.push(item(c, m).await?);
    }
    for m in top.iter().filter(|m| m.state == "active") {
        ms_list.push(item(c, m).await?);
    }
    for m in top.iter().filter(|m| !matches!(m.state.as_str(), "active" | "closed")) {
        ms_list.push(item(c, m).await?);
    }
    let ms_counts = {
        let active = top.iter().filter(|m| m.state == "active").count();
        let planned = top.iter().filter(|m| !matches!(m.state.as_str(), "active" | "closed")).count();
        let mut parts = Vec::new();
        if !ms_done.is_empty() {
            parts.push(format!("{} done", ms_done.len()));
        }
        if active > 0 {
            parts.push(format!("{active} under way"));
        }
        if planned > 0 {
            parts.push(format!("{planned} planned"));
        }
        parts.join(" · ")
    };

    let loose_count =
        tasks.iter().filter(|t| t.milestone_id.is_none() && !matches!(t.state.as_str(), "archived")).count();
    // "31 tasks · 25 done · estimated 279 h · 17 h of agent time" for a list of tasks.
    let totals = async |c: &mut Conn, list: &[&Record]| -> anyhow::Result<String> {
        let n = |st: &str| list.iter().filter(|t| t.state == st).count();
        let mut parts = vec![plural(list.len() as i64, "task", "tasks")];
        if n("done") > 0 {
            parts.push(format!("{} done", n("done")));
        }
        let counted: Vec<&Record> =
            list.iter().copied().filter(|t| !matches!(t.state.as_str(), "skipped" | "archived")).collect();
        let est: i64 = counted.iter().map(|t| crate::times::estimate_min(t)).sum();
        if est > 0 {
            parts.push(format!("estimated {}", crate::times::fmt_min(est)));
        }
        let spent = crate::times::times_of(c, &p.slug, &counted, now).await?.total_ms;
        if spent > 0 {
            parts.push(format!("{} of agent time", crate::times::fmt_ms(spent)));
        }
        Ok(parts.join(" · "))
    };
    let build_board = async |c: &mut Conn, cur: Option<&Milestone>| -> anyhow::Result<Board> {
        let steps: Vec<&Milestone> = match cur {
            Some(cur) => ms.iter().filter(|s| s.parent_id == Some(cur.id) && s.archived_at.is_none()).collect(),
            None => Vec::new(),
        };
        let tasks_of = |s: &Milestone| -> Vec<&Record> {
            let mut l: Vec<&Record> = tasks.iter().copied().filter(|t| t.milestone_id == Some(s.id)).collect();
            l.sort_by(|a, b| a.position.partial_cmp(&b.position).unwrap_or(std::cmp::Ordering::Equal));
            l
        };
        // Tasks put on a milestone that has steps, not on one of them: one more entry on the
        // rail (`?step=none`), or they'd be in no step's columns and nowhere on Plan.
        let own: Vec<&Record> = match cur {
            Some(cur) if !steps.is_empty() => {
                let mut l: Vec<&Record> =
                    tasks.iter().copied().filter(|t| t.milestone_id == Some(cur.id) && t.state != "archived").collect();
                l.sort_by(|a, b| a.position.partial_cmp(&b.position).unwrap_or(std::cmp::Ordering::Equal));
                l
            }
            _ => Vec::new(),
        };
        let own_picked = !own.is_empty() && chosen_step.is_some_and(|n| n.eq_ignore_ascii_case(LOOSE));
        // One step is always picked (D-219): the chosen one, else the one under way, else the
        // next planned one, else the last.
        let step = chosen_step
            .and_then(|n| steps.iter().find(|s| s.name.eq_ignore_ascii_case(n)).copied())
            .or_else(|| steps.iter().find(|s| s.state == "active").copied())
            .or_else(|| steps.iter().find(|s| s.state != "closed").copied())
            .or_else(|| steps.last().copied())
            .filter(|_| !own_picked);
        let all_mine: Vec<&Record> = match cur {
            Some(cur) => {
                let ids = projects::with_steps(&ms, cur.id);
                tasks.iter().copied().filter(|t| t.milestone_id.is_some_and(|m| ids.contains(&m))).collect()
            }
            None => tasks.iter().copied().filter(|t| t.milestone_id.is_none()).collect(),
        };
        let mut mine: Vec<&Record> = match step {
            Some(s) => tasks_of(s),
            None if own_picked => own.clone(),
            None => all_mine.clone(),
        };
        mine.sort_by(|a, b| a.position.partial_cmp(&b.position).unwrap_or(std::cmp::Ordering::Equal));
        let col = |title: &'static str, states: &[&str]| {
            let mut list: Vec<&Record> = mine.iter().copied().filter(|t| states.contains(&t.state.as_str())).collect();
            // A blocked task waits where it was blocked, To do or In review, after the others (D-307).
            list.extend(
                mine.iter()
                    .copied()
                    .filter(|t| t.state == "blocked" && states.contains(&crate::steps::unblocked_state(t))),
            );
            // Done: the newest first, six of them, the rest behind "Show all".
            let keep = if states == ["done"] {
                list.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
                6
            } else {
                usize::MAX
            };
            let count = list.len();
            let more = if list.len() > keep { list.split_off(keep) } else { Vec::new() };
            Column {
                title,
                count,
                tasks: list.into_iter().map(&task_card).collect(),
                more: more.into_iter().map(&task_card).collect(),
            }
        };
        let ms_name = cur.map(|c| c.name.as_str()).unwrap_or(LOOSE);
        let class = |s: &Milestone| match s.state.as_str() {
            "closed" => "done",
            "active" => "now",
            _ => "next",
        };
        let mut rail: Vec<RailStep> = steps
            .iter()
            .map(|s| {
                let t = tasks_of(s);
                let counted = t.iter().filter(|x| !matches!(x.state.as_str(), "skipped" | "archived")).count();
                let done = t.iter().filter(|x| x.state == "done").count();
                let on = step.is_some_and(|x| x.id == s.id);
                RailStep {
                    name: s.name.clone(),
                    title: s.title.clone(),
                    class: class(s),
                    count: if t.is_empty() { "no tasks".into() } else { format!("{done} of {counted}") },
                    // The step's page opens as a dialog (D-218).
                    href: if on {
                        format!("/p/{}/steps/{}", p.slug, s.id)
                    } else {
                        plan_href(&p.slug, ms_name, Some(&s.name))
                    },
                    on,
                    opens: on,
                }
            })
            .collect();
        if let (Some(cur), false) = (cur, own.is_empty()) {
            let counted = own.iter().filter(|x| !matches!(x.state.as_str(), "skipped" | "archived")).count();
            let done = own.iter().filter(|x| x.state == "done").count();
            rail.push(RailStep {
                name: cur.name.clone(),
                title: "Not in a step".into(),
                class: if own.iter().any(|x| x.state == "doing") {
                    "now"
                } else if done == counted {
                    "done"
                } else {
                    "next"
                },
                count: format!("{done} of {counted}"),
                href: plan_href(&p.slug, ms_name, Some(LOOSE)),
                on: own_picked,
                opens: false,
            });
        }
        let columns = vec![
            col("To do", &["todo"]),
            col("In progress", &["doing"]),
            col("In review", &["review"]),
            col("Done", &["done"]),
        ];
        let parked = mine.iter().copied().filter(|t| t.state == "parked").map(&task_card).collect();
        // On the phone: the column with work in it first.
        let first_col = [1, 0, 2, 3].into_iter().find(|&i| columns[i].count > 0).unwrap_or(0);
        Ok(Board {
            title: match cur {
                Some(cur) => format!("{} · {}", cur.name, cur.title),
                None => "Without a milestone".into(),
            },
            summary: totals(c, &all_mine).await?,
            note: if cur.is_none() {
                "Tasks the agent parked without putting them in a milestone.".into()
            } else {
                String::new()
            },
            empty: cur.is_some() && steps.is_empty() && all_mine.is_empty(),
            steps: steps.len(),
            steps_counts: {
                let n = |st: &str| steps.iter().filter(|s| s.state == st).count();
                let (done, now) = (n("closed"), n("active"));
                let rest = steps.len().saturating_sub(done + now);
                [(done, "done"), (now, "under way"), (rest, "planned")]
                    .iter()
                    .filter(|(k, _)| *k > 0)
                    .map(|(k, w)| format!("{k} {w}"))
                    .collect::<Vec<_>>()
                    .join(" · ")
            },
            rail,
            parked,
            columns,
            first_col,
        })
    };
    let board = match (plan, loose_chosen, current.as_ref()) {
        (false, ..) => None,
        (true, true, _) => Some(build_board(c, None).await?),
        (true, false, Some(cur)) => Some(build_board(c, Some(cur)).await?),
        (true, false, None) => None,
    };

    let row = |r: &Record| {
        let sub = match r.kind {
            Kind::Decision => format!(
                "{} · {}",
                tz.date(r.data.get("said_at").and_then(Value::as_i64).unwrap_or(r.created_at)),
                r.state
            ),
            Kind::Question if r.state == "answered" => format!("answered {}", ago(r.updated_at, now)),
            Kind::Question => format!("asked {}", ago(r.created_at, now)),
            _ => format!("{} · {}", r.state, ago(r.updated_at, now)),
        };
        RecordRow::new(r, sub)
    };
    // Decisions by when the owner said them, newest first.
    let mut decisions_all: Vec<&Record> = all.iter().filter(|r| r.kind == Kind::Decision).collect();
    decisions_all
        .sort_by_key(|r| std::cmp::Reverse(r.data.get("said_at").and_then(Value::as_i64).unwrap_or(r.created_at)));
    let mut questions_all: Vec<&Record> = all.iter().filter(|r| r.kind == Kind::Question).collect();
    questions_all.sort_by_key(|r| std::cmp::Reverse(r.number));

    // In force: project-wide decisions and those of milestones that aren't closed (the owner,
    // 2026-11-12); those of closed milestones, replaced and archived ones fold away.
    let in_force_scope = |r: &Record| match r.milestone_id {
        None => true,
        Some(id) => ms.iter().any(|m| m.id == id && m.state != "closed"),
    };
    let decisions: Vec<RecordRow> =
        decisions_all.iter().filter(|r| r.state == "current" && in_force_scope(r)).take(5).map(|r| row(r)).collect();
    let open_questions = questions_all.iter().filter(|r| r.state == "open").map(|r| row(r)).collect();
    let mut qcards = Vec::new();
    if tab == "overview" {
        for q in questions_all.iter().filter(|r| r.state == "open") {
            let short = q.short_id();
            qcards.push(QCard {
                open: format!("/p/{}?tab=questions&open={short}#dq-{short}", q.project),
                short,
                scope: q.milestone.clone().unwrap_or_else(|| "project".into()),
                asked: format!("asked {}", ago(q.created_at, now)),
                blocks: crate::waiting::blocks(c, q).await?,
                title: q.title.clone(),
                options: q.data.get("options").and_then(Value::as_array).map_or(0, Vec::len),
            });
        }
    }

    let shots: Vec<ShotCard> = if tab == "screenshots" {
        let mut list: Vec<&Record> =
            all.iter().filter(|r| r.kind == Kind::Screenshot && r.state != "withdrawn").collect();
        list.sort_by_key(|r| std::cmp::Reverse(r.number));
        list.iter()
            .map(|r| ShotCard {
                url: r.url(),
                image: format!("{}/image", r.url()),
                title: r.title.clone(),
                category: r.str("category").to_owned(),
                when: format!("{} · {}", r.short_id(), ago(r.created_at, now)),
                mstate: r.str("mockup_state").to_owned(),
                design: !r.str("design_url").is_empty(),
            })
            .collect()
    } else {
        Vec::new()
    };
    let (external, external_done) = external_rows(c, &all, now).await?;
    Ok(ProjectPage {
        path: Vec::new(),
        to_test_open: crate::totest::open_count(c, p.id).await?,
        doc_line: super::projectdoc::short_line(&crate::projectdoc::get(c, p.id).await?, now_ms()),
        notes: None,
        dview: None,
        bview: None,
        external,
        external_done,
        session_url: crate::usage::session_link(c, p.id).await?.map(|(u, _)| u),
        nav: Nav::new(""),
        connect: None,
        slug: p.slug.clone(),
        name: p.name.clone(),
        repo: p.repo.clone(),
        status: p.status.clone(),
        headline,
        tab: tab.into(),
        about,
        ms_done,
        ms_list,
        loose_count,
        loose_selected: loose_chosen,
        ms_counts,
        qcards,
        server: if tab == "overview" {
            crate::remote::project_builders(c, p.id).await?.into_iter().map(|b| b.name).collect::<Vec<_>>().join(", ")
        } else {
            String::new()
        },
        board,
        agent: AgentCard {
            model: [p.agent.model.as_str(), p.agent.effort.as_str()]
                .iter()
                .filter(|s| !s.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" · "),
            // Its own note if it set one, else the tasks in doing (Imaginarium's agent, 2026-11-12).
            working_on: if !p.agent.note.trim().is_empty() {
                p.agent.note.clone()
            } else {
                let mut doing: Vec<&Record> =
                    all.iter().filter(|r| r.kind == Kind::Task && r.state == "doing").collect();
                doing.sort_by(|a, b| {
                    a.position
                        .unwrap_or(f64::MAX)
                        .partial_cmp(&b.position.unwrap_or(f64::MAX))
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                match doing.as_slice() {
                    [] => String::new(),
                    [one] => format!("doing {} {}", one.short_id(), one.title),
                    [first, rest @ ..] => format!("doing {} {} (+{})", first.short_id(), first.title, rest.len()),
                }
            },
            seen: p.agent.seen_at.map(|t| ago(t, now)).unwrap_or_else(|| "never".into()),
            online,
            tokens_week: crate::usage::short(week.iter().sum()),
            strip: {
                let max = week.iter().copied().max().unwrap_or(0).max(1);
                week.iter()
                    .enumerate()
                    .map(|(i, n)| {
                        let h = if *n == 0 { 0 } else { ((*n * 100 / max) as u32).max(4) };
                        (h, format!("{}: {} new tokens", tz.date(week_days[i]), crate::usage::short(*n)))
                    })
                    .collect()
            },
        },
        open_questions,
        decisions,
        shots_all: shots.len(),
        shots,
        shot_cats: Vec::new(),
        // The overview counts them for its tab; the Pull requests tab lists them (the owner,
        // 2026-11-18: "lets remove the merge panel from the project dashboard").
        prs_total: if matches!(tab, "overview" | "plan") {
            q!("SELECT count(*) FROM records WHERE project_id = ?1 AND kind = 'pr' AND state = 'open'", p.id)
                .one::<i64>(c)
                .await? as usize
        } else {
            0
        },
        prs_drafts: 0,
        prs_ready: 0,
        prs_unfollowed: Vec::new(),
        tabs: TABS,
        prs: if tab == "prs" { super::buttons::pr_lines(c, p.id).await? } else { Vec::new() },
        // Releases appear on the overview and the Pull requests tab only.
        releases: if matches!(tab, "overview" | "prs") {
            super::buttons::release_rows(c, p.id, now).await?
        } else {
            Vec::new()
        },
        tags: if tab == "prs" {
            super::buttons::tag_lists(c, p.id, &p.slug, &p.repo, tz).await?
        } else {
            Default::default()
        },
        notice: None,
        notice_bad: false,
        next: String::new(),
    })
}

// ---------------------------------------------------------------------------------------------
// A record's page

struct LinkGroup {
    label: String,
    items: Vec<(RecordRow, bool)>,
}

struct OptionView {
    n: usize,
    title: String,
    detail: String,
    recommended: bool,
    chosen: bool,
}

pub struct TimeView {
    spent: String,
    est: String,
    pct: i64,
    over: bool,
    raw: String,
    spans: String,
    corrected: bool,
}

/// A record's History (the owner, 2026-11-18: "it seems messy"; then "couldn't we fold the whole
/// history by default?"): folded to one line, opened a timeline by day, a short line per change.
struct History {
    count: usize,
    days: Vec<HistoryDay>,
}

struct HistoryDay {
    /// "Today, 18 Nov".
    label: String,
    events: Vec<HistoryEvent>,
}

struct HistoryEvent {
    rev: i64,
    /// "23:25".
    time: String,
    who: String,
    /// "New version", "Created the note", "Answered: A, “…”".
    what: String,
    /// What changed, with the new value: ("title", "Morning report", accent).
    chips: Vec<(String, String, bool)>,
    /// The file a new version replaced: ("v11", its address).
    replaced: Option<(String, String)>,
    /// The dot's tone on the timeline: "ok" for the creation, "accent" for the owner's own
    /// changes, "quiet" for the rest.
    dot: &'static str,
}

#[derive(Template)]
#[template(path = "record.html")]
struct RecordPage {
    nav: Nav,
    /// Projects / the project / where the record lives / the record (D-222).
    path: Vec<super::pages::PathPart>,
    session_url: Option<String>,
    /// A draft for someone else's repository, with Send, Ask for changes and Drop.
    draft: Option<super::outgoing::DraftView>,
    draft_notice: Option<(bool, String)>,
    /// The To test checklist, on a release's or a build's page.
    to_test: Option<super::totest::View>,
    project_slug: String,
    project_name: String,
    kind: &'static str,
    id: String,
    short: String,
    title: String,
    state: String,
    tags: Vec<String>,
    body_html: String,
    /// The owner's words and the answer, as HTML: escaped, the record ids in them linked (D-271).
    owner_words_html: String,
    words_line: String,
    options: Vec<OptionView>,
    answer_html: String,
    answer_line: String,
    can_answer: bool,
    /// "2: Icons with labels" when the agent goes ahead with that option until the owner answers.
    going_ahead: Option<String>,
    /// A question's or decision's scope ("M9 · Effects" or "Project-wide"); empty otherwise.
    scope: String,
    /// For an open question, the owner's choices: (value, label, current).
    /// A question: the earlier decisions it touches.
    related: Vec<RecordRow>,
    extra: Vec<(String, String)>,
    links: Vec<LinkGroup>,
    /// A question: the tasks it holds up, with their step (the owner, 2026-11-12: "The question
    /// should also link what its currently blocking").
    blocking: Vec<(RecordRow, String)>,
    /// A blocked task: the open questions it waits for, or the note on what blocks it.
    waits_for: Vec<RecordRow>,
    blocked_note: String,
    stale: Vec<RecordRow>,
    history: History,
    error: Option<String>,
    buttons: Vec<super::buttons::ButtonView>,
    pr_url: String,
    next: String,
    build: Option<BuildView>,
    /// A task's time spent against its estimate.
    time: Option<TimeView>,
    /// Builds and tests timed on this task or PR.
    timings: Vec<crate::times::TimingRow>,
    /// A note: its text and its file.
    note: Option<super::notes::NotePage>,
    /// A screenshot's image and its details.
    shot: Option<ShotView>,
    is_owner: bool,
}

/// A note's page (D-264): its text in a card like a file, About, Linked records and History beside
/// it, instead of a dialog.
#[derive(Template)]
#[template(path = "note.html")]
struct NoteTpl {
    nav: Nav,
    path: Vec<super::pages::PathPart>,
    session_url: Option<String>,
    project_name: String,
    short: String,
    title: String,
    state: String,
    note: super::notes::NotePage,
    links: Vec<LinkGroup>,
    stale: Vec<RecordRow>,
    history: History,
}

/// Who wrote a record, said plainly (D-269): its project's agent, a person with their icon ("you"
/// for yourself), or another agent.
fn byline(r: &Record, project: &Project, names: &crate::people::Names) -> (bool, String, String) {
    if r.author == project.slug {
        let poss =
            if project.name.ends_with('s') { format!("{}'", project.name) } else { format!("{}'s", project.name) };
        (true, format!("{poss} project agent"), String::new())
    } else if names.is_person(&r.author) {
        (false, names.who(&r.author), names.icon(&r.author))
    } else {
        (true, r.author.clone(), String::new())
    }
}

/// The milestone `id` names, if it names one.
async fn milestone(c: &mut Conn, id: Option<i64>) -> anyhow::Result<Option<Milestone>> {
    Ok(match id {
        Some(id) => Some(projects::get_milestone(c, id).await?),
        None => None,
    })
}

/// A milestone's or step's place in Plan: (name, title, address).
async fn plan_place(c: &mut Conn, slug: &str, id: i64) -> anyhow::Result<(String, String, String)> {
    let m = projects::get_milestone(c, id).await?;
    let href = match milestone(c, m.parent_id).await? {
        Some(parent) => plan_href(slug, &parent.name, Some(&m.name)),
        None => plan_href(slug, &m.name, None),
    };
    Ok((m.name, m.title, href))
}

/// A build's page: how to start it and what to try.
struct BuildView {
    run: String,
    /// "Linux · x86_64"; a build that isn't for flow run is a download instead.
    platform: String,
    download: String,
    needs: Vec<String>,
    facts: Vec<(String, String)>,
    /// (index, title, what to try)
    features: Vec<(usize, String, String)>,
    /// Feedback already given: (feature, verdict, the owner's words)
    given: Vec<(String, String, String)>,
    can_feedback: bool,
    sent: bool,
}

#[derive(Deserialize)]
struct RecordQuery {
    error: Option<String>,
    /// Set after feedback on a build was sent.
    sent: Option<u8>,
    /// What happened to a draft for someone else's repository (sent, asked, dropped, …).
    draft: Option<String>,
    /// After a verdict on something to try: "TT-5.works".
    tried: Option<String>,
    /// After a button's press (a release's Push tag): its id, and 1 when it worked.
    ran: Option<i64>,
    ok: Option<u8>,
}

async fn record(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path((slug, id)): Path<(String, String)>,
    Query(q): Query<RecordQuery>,
    tz: Tz,
) -> AppResult<Response> {
    // Only fixed messages come from the address, never text from it.
    let error = q.error.as_deref().map(|code| match code {
        "answered" => "This question was already answered.".to_owned(),
        "option" => "That option doesn't exist; pick one of the list.".to_owned(),
        "empty" => "Pick an option or write an answer.".to_owned(),
        "both" => "Pick an option or write your own answer, not both. Nothing was sent.".to_owned(),
        _ => "That didn't work; nothing was saved. Try again.".to_owned(),
    });
    let mut page = load_record_page(&state, &actor, slug, id, error, q.draft.clone(), tz).await?;
    if let Some(note) = page.note.take() {
        return render(NoteTpl {
            nav: page.nav,
            path: page.path,
            session_url: page.session_url,
            project_name: page.project_name,
            short: page.short,
            title: page.title,
            state: page.state,
            note,
            links: page.links,
            stale: page.stale,
            history: page.history,
        });
    }
    if let Some(b) = page.build.as_mut() {
        b.sent = q.sent == Some(1);
    }
    if let Some(n) = q.tried.as_deref().and_then(super::totest::tried_notice) {
        page.draft_notice = Some((true, n));
    }
    if let (Some(_), Some(ok)) = (q.ran, q.ok) {
        page.draft_notice = Some((ok == 1, pressed(ok == 1).into()));
    }
    render(page)
}

/// The project tab a record of this kind lives under, if any.
fn record_tab(kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::Task => Some("plan"),
        Kind::Question | Kind::Decision | Kind::Adr => Some("questions"),
        Kind::Pr => Some("prs"),
        Kind::Build | Kind::Feedback => Some("builds"),
        Kind::Screenshot => Some("screenshots"),
        Kind::Test => Some("builds"),
        Kind::Note => Some("notes"),
        Kind::Release | Kind::Contribution => None,
    }
}

/// A record's path (D-222): Projects / the project / where it lives (a task: Plan, its milestone and
/// step; others: their tab) / the record.
async fn record_path(c: &mut Conn, r: &Record, project: &Project) -> anyhow::Result<Vec<super::pages::PathPart>> {
    use super::pages::PathPart;
    let slug = &project.slug;
    let mut path =
        vec![PathPart::link("Projects", "/projects"), PathPart::link(project.name.clone(), format!("/p/{slug}"))];
    let tab = record_tab(r.kind).filter(|&t| t != "plan");
    if let Some(t) = tab {
        let label = TABS.iter().find(|(k, _)| *k == t).map(|(_, l)| *l).unwrap_or(t);
        path.push(PathPart::link(label, format!("/p/{slug}?tab={t}")));
    }
    // A task: Plan, opened with its milestone and step picked.
    if r.kind == Kind::Task {
        let href = match milestone(c, r.milestone_id).await? {
            Some(m) => match milestone(c, m.parent_id).await? {
                Some(parent) => plan_href(slug, &parent.name, Some(&m.name)),
                // Under "Not in a step" when the milestone has steps; without, its board has them all.
                None => plan_href(slug, &m.name, Some(LOOSE)),
            },
            None => plan_href(slug, LOOSE, None),
        };
        path.push(PathPart::link("Plan", href));
    }
    path.push(PathPart::here(r.short_id()));
    Ok(path)
}

async fn load_record_page(
    state: &AppState,
    actor: &Actor,
    slug: String,
    id: String,
    error: Option<String>,
    draft_code: Option<String>,
    tz: Tz,
) -> AppResult<RecordPage> {
    let now = now_ms();
    let is_owner = actor.is_owner();
    let tz2 = tz.clone();
    let page = state
        .db
        .run(async move |c| {
            // A malformed id is a page that doesn't exist; a database failure is an error.
            let Ok(rref) = records::RecordRef::parse(&format!("{slug}/{id}")) else { return Ok(None) };
            let Some(r) = records::try_find(c, &rref, None).await? else { return Ok(None) };
            let project = projects::get_by_id(c, r.project_id).await?;
            let links = records::links_of(c, &r).await?;
            let history = records::revisions(c, r.id).await?;
            let buttons = super::buttons::views(c, r.id, now).await?;
            // A task's time (its share of its step's) and the timings on it or on a PR.
            let tz = &tz2;
            let time = if r.kind == Kind::Task {
                let siblings = match r.milestone_id {
                    Some(m) => crate::steps::tasks_of(c, m).await?,
                    None => vec![r.clone()],
                };
                let counted: Vec<&Record> = siblings.iter().filter(|t| t.state != "skipped").collect();
                let times = crate::times::times_of(c, &project.slug, &counted, now).await?;
                let share = times.share_ms.get(&r.id).copied().unwrap_or(0);
                let raw = times.raw_ms.get(&r.id).copied().unwrap_or(0);
                let est = crate::times::estimate_min(&r);
                let spans = crate::times::doing_spans(c, &r, now).await?;
                Some(TimeView {
                    spent: crate::times::fmt_ms(share),
                    est: if est > 0 { crate::times::fmt_min(est) } else { String::new() },
                    pct: if est > 0 { ((share as f64 / (est as f64 * 60_000.0)) * 100.0).min(100.0) as i64 } else { 0 },
                    over: est > 0 && share > est * 60_000,
                    raw: if raw > share + 60_000 {
                        format!("{} in doing; shared with tasks in doing at the same time", crate::times::fmt_ms(raw))
                    } else {
                        String::new()
                    },
                    spans: spans
                        .iter()
                        .map(|(a, b)| {
                            if *b >= now - 1000 && r.state == "doing" {
                                format!("{}–now", tz.short(*a))
                            } else {
                                format!("{}–{}", tz.short(*a), tz.hm(*b))
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", "),
                    corrected: r.data.get("time_override_min").is_some(),
                })
            } else {
                None
            };
            let timings = if matches!(r.kind, Kind::Task | Kind::Pr) {
                crate::times::rows(&crate::times::of_record(c, r.id).await?, tz)
            } else {
                Vec::new()
            };
            let session_url = crate::usage::session_link(c, project.id).await?.map(|(u, _)| u);
            let draft = super::outgoing::draft_view(c, &r, now).await?;
            // Everything still to test, on a release that isn't tagged yet and on every build.
            let to_test = match (r.kind, r.state.as_str()) {
                (Kind::Release, "planned" | "waiting") => Some(
                    super::totest::view(
                        c,
                        r.project_id,
                        &project.slug,
                        super::totest::Place::Release(&r),
                        r.url(),
                        is_owner,
                        now,
                    )
                    .await?,
                ),
                (Kind::Build, "published" | "tried") => Some(
                    super::totest::view(
                        c,
                        r.project_id,
                        &project.slug,
                        super::totest::Place::Build,
                        r.url(),
                        is_owner,
                        now,
                    )
                    .await?,
                ),
                _ => None,
            };
            let draft_notice = match &draft_code {
                Some(code) if r.kind == Kind::Contribution => super::outgoing::notice(c, &r, code).await?,
                _ => None,
            };
            // A question's or decision's scope; the owner may move an open question's before answering.
            let scope = if matches!(r.kind, Kind::Question | Kind::Decision) {
                match r.milestone_id {
                    Some(id) => {
                        let m = projects::get_milestone(c, id).await?;
                        format!("{} · {}", m.name, m.title)
                    }
                    None => "Project-wide".to_owned(),
                }
            } else {
                String::new()
            };
            let path = record_path(c, &r, &project).await?;
            let note_place = match (r.kind, r.milestone_id) {
                (Kind::Note, Some(id)) => Some(plan_place(c, &project.slug, id).await?),
                _ => None,
            };
            Ok(Some((
                r,
                project,
                links,
                history,
                buttons,
                (session_url, draft, draft_notice, to_test, time, timings, scope, path, note_place),
            )))
        })
        .await?
        .ok_or(AppError::NotFound)?;
    let (
        r,
        project,
        links,
        history,
        buttons,
        (session_url, draft, draft_notice, to_test, time, timings, scope, path, note_place),
    ) = page;
    let me = actor.person();
    // A note's text: a text note's, or its file's when the page shows it.
    let note_text = if r.kind == Kind::Note { super::notes::text_of(&state.config.data_dir(), &r) } else { None };
    // Its body as the page shows it: a draft for someone else's repository has its own view, and a
    // note's page shows its text instead.
    let body = if draft.is_some() || r.kind == Kind::Note { "" } else { r.body.as_str() };
    // The records its text mentions (D-271): its body, the owner's words, the answer and a note's
    // Markdown, looked up in one go.
    let ids = markdown::Ids::of(
        Some(&project.slug),
        &[
            body,
            r.str("owner_words"),
            r.str("answer"),
            match &note_text {
                Some((t, true)) => t.as_str(),
                _ => "",
            },
        ],
    );
    let (names, mentions) =
        state.db.run(async move |c| Ok((crate::people::Names::load(c, me).await?, ids.load(c).await?))).await?;
    let note = (r.kind == Kind::Note).then(|| {
        let mut n = super::notes::page(&r, note_text, &mentions);
        n.by = byline(&r, &project, &names);
        n.added = tz.short(r.created_at);
        n.milestone = note_place;
        n
    });

    let mut blocking = Vec::new();
    let mut waits_for = Vec::new();
    for l in links.iter().filter(|l| l.relation == "blocks") {
        if l.outgoing && r.kind == Kind::Question && l.other.kind == Kind::Task && l.other.state == "blocked" {
            let step = l.other.milestone.clone().unwrap_or_default();
            blocking.push((RecordRow::new(&l.other, l.other.state.clone()), step));
        }
        if !l.outgoing
            && r.kind == Kind::Task
            && r.state == "blocked"
            && l.other.kind == Kind::Question
            && l.other.state == "open"
        {
            waits_for.push(RecordRow::new(&l.other, "open".into()));
        }
    }
    let blocked_note = if r.state == "blocked" { r.str("blocked_note").to_owned() } else { String::new() };
    // The earlier decisions a question touches, shown where the owner answers it.
    let related: Vec<RecordRow> = if r.kind == Kind::Question {
        links
            .iter()
            .filter(|l| l.relation == "relates" && l.outgoing && l.other.kind == Kind::Decision)
            .map(|l| RecordRow::new(&l.other, l.other.state.clone()))
            .collect()
    } else {
        Vec::new()
    };
    let mut groups: Vec<LinkGroup> = Vec::new();
    let mut stale = Vec::new();
    for l in &links {
        // A build's feedback is listed on the page already ("Your feedback").
        if r.kind == Kind::Build && l.other.kind == Kind::Feedback {
            continue;
        }
        if l.stale {
            stale.push(RecordRow::new(&l.other, format!("last changed {}", ago(l.other.updated_at, now))));
        }
        let item = (RecordRow::new(&l.other, l.other.state.clone()), l.other.project != r.project);
        match groups.iter_mut().find(|g| g.label == l.label) {
            Some(g) => g.items.push(item),
            None => groups.push(LinkGroup { label: l.label.clone(), items: vec![item] }),
        }
    }
    // The records its text mentions (D-271), unless linked above already.
    let mentioned: Vec<(RecordRow, bool)> = mentions
        .found
        .iter()
        .filter(|m| m.id != r.id && !links.iter().any(|l| l.other.id == m.id))
        .map(|m| (RecordRow::new(m, m.state.clone()), m.project != r.project))
        .collect();
    if !mentioned.is_empty() {
        groups.push(LinkGroup { label: "Mentioned".into(), items: mentioned });
    }

    let options: Vec<OptionView> = r
        .data
        .get("options")
        .and_then(Value::as_array)
        .map(|opts| {
            let rec = r.data.get("recommended").and_then(Value::as_u64).unwrap_or(0) as usize;
            let chosen = r.data.get("answer_option").and_then(Value::as_u64).unwrap_or(0) as usize;
            opts.iter()
                .enumerate()
                .map(|(i, o)| OptionView {
                    n: i + 1,
                    title: o.get("title").and_then(Value::as_str).unwrap_or("").into(),
                    detail: o.get("detail").and_then(Value::as_str).unwrap_or("").into(),
                    recommended: rec == i + 1,
                    chosen: chosen == i + 1,
                })
                .collect()
        })
        .unwrap_or_default();

    let mut extra = Vec::new();
    match r.kind {
        Kind::Adr => {
            let (repo, path) = (r.str("repo"), r.str("path"));
            if !repo.is_empty() && !path.is_empty() {
                extra.push(("File".into(), format!("https://github.com/{repo}/blob/main/{path}")));
            }
        }
        Kind::Task => {
            if let Some(m) = &r.milestone {
                extra.push(("Milestone".into(), m.clone()));
            }
            for (k, label) in [
                ("estimate", "Estimate"),
                ("resurface_when", "Comes back"),
                ("importance", "Importance"),
                ("skip_reason", "Skipped because"),
            ] {
                if !r.str(k).is_empty() {
                    extra.push((label.into(), r.str(k).into()));
                }
            }
            if !r.str("source").is_empty() && r.str("source") != "planned" {
                let from = r.str("source_ref");
                let added = if r.data.get("added").and_then(Value::as_bool).unwrap_or(false) {
                    "added during the step: "
                } else {
                    ""
                };
                let src = source_label(r.str("source"));
                extra.push((
                    "Came from".into(),
                    if from.is_empty() { format!("{added}{src}") } else { format!("{added}{src} ({from})") },
                ));
            }
            if !r.str("branch").is_empty() {
                extra.push(("Branch".into(), r.str("branch").into()));
            }
        }
        Kind::Release => {
            extra.push(("Tag".into(), r.str("tag").into()));
            if let Some(waits) = r.data.get("waits_for").and_then(Value::as_array) {
                let list: Vec<String> = waits
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|w| w.rsplit('/').next().unwrap_or(w).replace("PR-", "#"))
                    .collect();
                if !list.is_empty() {
                    extra.push(("Waits for".into(), list.join(", ")));
                }
            }
        }
        _ => {}
    }

    let words_line = if r.kind == Kind::Decision {
        let said = r.data.get("said_at").and_then(Value::as_i64).map(|t| tz.full(t)).unwrap_or_default();
        let answers = links
            .iter()
            .find(|l| l.relation == "answers" && l.outgoing)
            .map(|l| format!(" · answer to {}", l.other.ref_id))
            .unwrap_or_default();
        // A person who recorded it (an answer on the page) reads as "you" to themselves.
        let by = if names.is_person(&r.author) { names.who(&r.author) } else { r.author.clone() };
        format!("{}{answers} · {} · recorded by {by}", said.get(..16).unwrap_or(&said), r.str("source"))
    } else {
        String::new()
    };
    let answer_line = match r.data.get("answered_at").and_then(Value::as_i64) {
        Some(t) => format!("answered {} ({})", ago(t, now), tz.full(t).get(..16).unwrap_or("")),
        None => String::new(),
    };

    Ok(RecordPage {
        nav: nav(state, actor, "/projects")
            .await
            .in_project(state, &project.slug, record_tab(r.kind).unwrap_or("overview"))
            .await
            .up(&path),
        path,
        session_url,
        body_html: mentions.html(body),
        draft,
        draft_notice,
        to_test,
        project_slug: project.slug,
        project_name: project.name,
        kind: r.kind.as_str(),
        id: r.ref_id.clone(),
        short: r.short_id(),
        title: r.title.clone(),
        state: r.state.clone(),
        tags: r.tags.clone(),
        owner_words_html: mentions.text_html(r.str("owner_words")),
        words_line,
        answer_html: mentions.text_html(r.str("answer")),
        answer_line,
        can_answer: is_owner && r.kind == Kind::Question && r.state == "open",
        scope,
        related,
        going_ahead: (r.kind == Kind::Question && r.state == "open" && crate::waiting::is_going_ahead(&r)).then(|| {
            let n = r.data.get("recommended").and_then(Value::as_u64).unwrap_or(0) as usize;
            let title = r
                .data
                .get("options")
                .and_then(Value::as_array)
                .and_then(|o| o.get(n.wrapping_sub(1)))
                .and_then(|o| o.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("{n}: {title}")
        }),
        options,
        extra,
        links: groups,
        blocking,
        waits_for,
        blocked_note,
        stale,
        time,
        timings,
        note,
        history: history_view(&history, &r, &tz, now_ms(), &names),
        error,
        buttons,
        pr_url: if r.kind == Kind::Pr { r.str("url").to_owned() } else { String::new() },
        build: (r.kind == Kind::Build).then(|| build_view(&r, &links, false)),
        shot: (r.kind == Kind::Screenshot).then(|| ShotView {
            image: format!("{}/image", r.url()),
            category: r.str("category").to_owned(),
            line: {
                let size = r.data.get("size").and_then(Value::as_i64).unwrap_or(0);
                let dims =
                    match (r.data.get("width").and_then(Value::as_i64), r.data.get("height").and_then(Value::as_i64)) {
                        (Some(w), Some(h)) => format!("{w} × {h} · "),
                        _ => String::new(),
                    };
                format!("{dims}{} KB · uploaded by {} {}", (size + 1023) / 1024, r.author, ago(r.created_at, now))
            },
            mstate: r.str("mockup_state").to_owned(),
            design_url: r.str("design_url").to_owned(),
            state_action: format!("{}/mockup-state", r.url()),
        }),
        is_owner,
        next: r.url(),
    })
}

fn build_view(r: &Record, links: &[records::LinkView], sent: bool) -> BuildView {
    let size = r.data.get("size").and_then(Value::as_u64).unwrap_or(0);
    let mut facts = vec![("Build".to_owned(), format!("#{} · {}", r.number, r.str("name")))];
    if !r.str("commit").is_empty() {
        facts.push(("Commit".into(), format!("{} on {}", r.str("commit"), r.str("branch"))));
    }
    let size = if size >= 1_048_576 {
        format!("{:.1} MB", size as f64 / 1_048_576.0)
    } else {
        format!("{} KB", size.div_ceil(1024))
    };
    facts.push(("Size".into(), size));
    facts.push(("Starts".into(), r.str("entry").into()));
    let platform = if r.str("platform").is_empty() { crate::builds::DEFAULT_PLATFORM } else { r.str("platform") };
    if !r.str("tag").is_empty() {
        facts.push(("Tag".into(), r.str("tag").into()));
    }
    let features = r
        .data
        .get("features")
        .and_then(Value::as_array)
        .map(|fs| {
            fs.iter()
                .enumerate()
                .map(|(i, f)| {
                    let s = |k: &str| f.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
                    (i, s("title"), s("what_to_try"))
                })
                .collect()
        })
        .unwrap_or_default();
    let given = links
        .iter()
        .filter(|l| l.relation == "feedback_on" && !l.outgoing)
        .map(|l| (l.other.title.clone(), l.other.state.clone(), l.other.str("owner_words").to_owned()))
        .collect();
    BuildView {
        run: format!("flow run {} {}", r.str("product"), r.number),
        platform: crate::builds::platform_label(platform),
        download: if platform == crate::builds::DEFAULT_PLATFORM {
            String::new()
        } else {
            format!("{}/download", r.url())
        },
        needs: r
            .data
            .get("needs")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default(),
        facts,
        features,
        given,
        // No feedback form any more (the owner, 2026-11-11: "i can give general feedback to the
        // agent via chat"): what to try is in the To test list below Try it.
        can_feedback: false,
        sent,
    }
}

/// Fields a History leaves out: set together with something it shows (a new file's size and
/// version count, the answer's own bookkeeping) or not worth a line.
pub(super) const QUIET: &[&str] = &[
    "size",
    "versions",
    "older",
    "ext",
    "bytes",
    "filename",
    "answer",
    "answered_at",
    "answer_option",
    "answer_option_title",
    "started_at",
    "ready_for_feedback",
];

fn history_view(revs: &[records::Revision], r: &Record, tz: &Tz, now: i64, names: &crate::people::Names) -> History {
    let mut days: Vec<HistoryDay> = Vec::new();
    let today = tz.day_start(now);
    for h in revs {
        let e = history_event(h, r, tz, names);
        let start = tz.day_start(h.at);
        let label = if start == today {
            format!("Today, {}", tz.day(h.at))
        } else if start == tz.day_start(today - 3_600_000) {
            format!("Yesterday, {}", tz.day(h.at))
        } else {
            tz.day(h.at)
        };
        match days.last_mut() {
            Some(d) if d.label == label => d.events.push(e),
            _ => days.push(HistoryDay { label, events: vec![e] }),
        }
    }
    History { count: revs.len(), days }
}

fn history_event(h: &records::Revision, r: &Record, tz: &Tz, names: &crate::people::Names) -> HistoryEvent {
    let person = names.is_person(&h.author);
    let mut e = HistoryEvent {
        rev: h.rev,
        time: tz.hm(h.at),
        who: if person { names.who(&h.author) } else { h.author.clone() },
        what: String::new(),
        chips: Vec::new(),
        replaced: None,
        dot: if person { "accent" } else { "quiet" },
    };
    if h.rev == 1 {
        e.what = format!("Created the {}", r.kind.label().to_lowercase());
        e.dot = "ok";
        // A note a subagent uploaded (D-229): its session's subagent, with its model.
        let sub = super::notes::subagent_line(r);
        if r.kind == Kind::Note && !sub.is_empty() {
            e.who = format!("{}'s subagent", e.who);
            e.chips.push(("by".into(), sub, false));
        }
        return e;
    }
    let obj = h.changes.as_object();
    // The owner's answer reads as the answer, not as a list of fields.
    if let Some(obj) = obj
        && obj.contains_key("answer")
    {
        let words = obj.get("answer").and_then(Value::as_str).unwrap_or("").trim();
        let option = obj.get("answer_option_title").and_then(Value::as_str);
        e.what = match (option, words) {
            (Some(o), "") => format!("Answered: {o}"),
            (Some(o), w) => format!("Answered: {o}, “{w}”"),
            (None, w) => format!("Answered: “{w}”"),
        };
        return e;
    }
    for (k, v) in obj.into_iter().flatten() {
        if QUIET.contains(&k.as_str()) {
            continue;
        }
        let value = match v {
            Value::String(s) if s.chars().count() > 60 => s.chars().take(57).collect::<String>() + "…",
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => if *b { "yes" } else { "no" }.to_owned(),
            _ => String::new(),
        };
        match k.as_str() {
            "milestone" if !value.is_empty() => e.chips.push(("moved to".into(), value, false)),
            "state" => e.chips.push(("state".into(), value, true)),
            _ => e.chips.push((k.replace('_', " "), value, false)),
        }
    }
    // A note's new file: the one it replaced is kept as v(n).
    if h.note.starts_with("new version of the file") {
        e.what = "New version".into();
        if let Some(n) = obj.and_then(|o| o.get("versions")).and_then(Value::as_i64) {
            e.replaced = Some((format!("v{n}"), format!("{}/file?v={n}", r.url())));
        }
    } else if !h.note.is_empty() {
        let mut c = h.note.chars();
        e.what = c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default();
    } else {
        e.what = "Changed".into();
    }
    e
}

#[derive(Deserialize)]
struct AnswerForm {
    option: Option<String>,
    words: Option<String>,
    /// Where to go back to (the dashboard or the phone inbox); only local paths.
    next: Option<String>,
}

async fn answer(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ip): Extension<ClientIp>,
    Path((slug, id)): Path<(String, String)>,
    Form(form): Form<AnswerForm>,
) -> AppResult<Response> {
    actor.require_owner()?;
    let option = match form.option.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(s.parse::<u32>().map_err(|_| AppError::BadRequest("Pick one of the options.".into()))?),
        None => None,
    };
    let words = form.words.unwrap_or_default();
    // An option or the owner's own words, never both (the owner, 2026-11-11).
    if option.is_some() && !words.trim().is_empty() {
        return Ok(Redirect::to(&format!("/p/{slug}/{id}?error=both")).into_response());
    }
    let (s, i, by) = (slug.clone(), id.clone(), actor.name());
    let result = state
        .db
        .run(async move |c| {
            let mut tx = crate::sql::tx(c).await?;
            let q = records::find_str(&mut tx, &format!("{s}/{i}"), None).await?;
            // The answer becomes a decision in the question's scope (the owner, 2026-11-12), with
            // the name of whoever answered (D-272).
            let (q, _) = records::answer_and_decide(
                &mut tx,
                &q,
                option,
                &words,
                &by,
                None,
                &format!("{by}, answering {} in AgentFlow", q.short_id()),
            )
            .await?;
            tx.commit().await?;
            Ok(q)
        })
        .await;
    match result {
        Ok(q) => {
            let e = Entry::new(&actor, Via::Page, Action::Write, format!("answered {}", q.ref_id))
                .project(q.project.clone())
                .target(q.ref_id.clone())
                .ip(Some(ip.0));
            activity::write(&state.db, e).await;
            // Back to the Dashboard: it says where the answer went and shows the next question.
            let next = super::local_path(form.next.as_deref()).unwrap_or_else(|| format!("/?answered={}", q.ref_id));
            Ok(Redirect::to(&next).into_response())
        }
        Err(e) => {
            // Back to the question with the reason, so reloading doesn't send the form again.
            let msg = format!("{e:#}");
            let code = if msg.contains("already") {
                "answered"
            } else if msg.contains("no option") {
                "option"
            } else if msg.contains("Pick an option") {
                "empty"
            } else {
                tracing::warn!("answering {slug}/{id}: {msg}");
                "failed"
            };
            Ok(Redirect::to(&format!("/p/{slug}/{id}?error={code}")).into_response())
        }
    }
}
