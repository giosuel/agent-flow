//! The owner's buttons on PRs and releases: what the pages show, and pressing them.

use super::tone::tone;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::post;
use axum::{Extension, Form, Router};
use serde::Deserialize;

use super::{AppError, AppResult, AppState, ClientIp};
use crate::actions::{self, ActionRow};
use crate::activity::{self, Action, Entry, Via};
use crate::auth::Actor;
use crate::q;
use crate::records::{self, Kind, Record};
use crate::sql::Conn;
use crate::util::ago;
use crate::{poller, projects, prs};

pub fn routes() -> Router<AppState> {
    Router::new().route("/actions/{id}/run", post(run_one)).route("/p/{slug}/{id}/drop-release", post(drop_release))
}

/// A button as the page shows it.
pub struct ButtonView {
    pub id: i64,
    pub confirm: actions::Confirm,
    pub label: String,
    pub hash: String,
    pub command: String,
    pub workdir: String,
    pub added_by: String,
    pub enabled: bool,
    pub why: String,
    pub state: String,
    pub output: String,
    pub result: String,
}

pub async fn view(c: &mut Conn, a: &ActionRow, now: i64) -> anyhow::Result<ButtonView> {
    let why = actions::enabled(c, a).await?.err().unwrap_or_default();
    Ok(ButtonView {
        id: a.id,
        confirm: actions::confirm(c, a).await?,
        label: a.label.clone(),
        hash: a.hash(),
        command: a.command.clone(),
        workdir: if a.workdir.is_empty() { "~".into() } else { a.workdir.clone() },
        added_by: a.added_by.clone(),
        enabled: why.is_empty(),
        why,
        state: a.state.clone(),
        output: a.output.clone(),
        result: match (a.state.as_str(), a.finished_at) {
            ("done", Some(t)) => format!("ran {}, exit 0", ago(t, now)),
            ("failed", Some(t)) => format!(
                "failed {}, exit {}",
                ago(t, now),
                a.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "none".into())
            ),
            ("running", _) => "running…".into(),
            _ => String::new(),
        },
    })
}

pub async fn views(c: &mut Conn, record_id: i64, now: i64) -> anyhow::Result<Vec<ButtonView>> {
    let mut out = Vec::new();
    for a in actions::for_record(c, record_id).await? {
        out.push(view(c, &a, now).await?);
    }
    Ok(out)
}

/// A PR in the Pull requests tab: one read-only line in merge order (the owner, 2026-11-26, Q-37,
/// D-294: merged on GitHub, "like not even have the merge functionality inside agentflow").
pub struct PrLine {
    /// Its place in the merge order, from 1; 0 for one that can't be merged now: a draft, a PR
    /// waiting for one below it, and one with a problem of its own (CI, conflicts, its base).
    pub position: usize,
    pub number: i64,
    pub title: String,
    /// The PR on GitHub.
    pub url: String,
    pub chip: String,
    pub chip_class: &'static str,
    /// The open PR it's based on, which merges first: its number and its page on GitHub.
    pub after: Option<(i64, String)>,
    /// A word on what happens about a problem: "the agent was told".
    pub note: String,
    pub draft: bool,
}

/// The project's open PRs in merge order, drafts last.
pub async fn pr_lines(c: &mut Conn, project_id: i64) -> anyhow::Result<Vec<PrLine>> {
    let order = prs::merge_order(c, project_id).await?;
    let of = |n: i64| order.iter().find(|o| o.record.number == n);
    let url_of = |n: i64| of(n).map(|o| o.record.str("url").to_owned());
    let is_draft = |r: &Record| r.data.get("draft").and_then(serde_json::Value::as_bool).unwrap_or(false);
    // The first PR down a stack that can't be merged yet (a draft, CI, conflicts): the PRs above
    // it wait for it. Merged first, they would go into its branch, not main (03-1). In a cycle of
    // bases, each waits for the one it's based on.
    let waits_for = |o: &prs::Ordered| -> Option<i64> {
        let mut seen = std::collections::HashSet::from([o.record.number]);
        let mut below = o.after;
        while let Some(n) = below {
            if !seen.insert(n) {
                return o.after;
            }
            let b = of(n)?;
            if is_draft(&b.record) || prs::ready_in_order(b).is_err() {
                return Some(n);
            }
            below = b.after;
        }
        None
    };
    // "The agent was told" only when it was: a PR that conflicted before AgentFlow announced
    // conflicts, or a draft's problems, weren't news (03-5).
    async fn told(c: &mut Conn, r: &Record, kind: &str) -> anyhow::Result<&'static str> {
        let was: bool = q!(
            "SELECT EXISTS (SELECT 1 FROM events WHERE project_id = ?1 AND record_id = ?2 AND kind = ?3)",
            r.project_id,
            r.id,
            kind
        )
        .one(c)
        .await?;
        Ok(if was { "the agent was told" } else { "" })
    }
    let mut lines = Vec::new();
    let mut position = 0;
    for o in &order {
        let r = &o.record;
        let draft = is_draft(r);
        let waits = if draft { None } else { waits_for(o) };
        let ready = prs::ready_in_order(o);
        // Numbered in merge order: only what can be merged now, itself and the whole stack below
        // it. "Merge them from the top" isn't said of a PR left on a merged branch (merged first,
        // it goes into that dead branch, 03-3), nor of one with failing CI or conflicts.
        let numbered = !draft && waits.is_none() && ready.is_ok();
        let (chip, chip_class, note) = if draft {
            ("draft".to_owned(), tone("draft"), "")
        } else {
            match ready {
                Ok(()) => match waits {
                    Some(n) => (format!("waits for #{n}"), tone("waiting"), ""),
                    None => ("ready".to_owned(), tone("ready"), ""),
                },
                Err(_) if r.str("ci") == "failing" => {
                    ("CI failing".to_owned(), tone("failing"), told(c, r, "pr.ci_failed").await?)
                }
                Err(_) if r.str("mergeable") == "conflicting" => {
                    ("conflicts".to_owned(), tone("failing"), told(c, r, "pr.conflicting").await?)
                }
                Err(_) if r.str("ci") == "pending" => ("CI running".to_owned(), tone("running"), ""),
                Err(why) => (why, tone("waiting"), ""),
            }
        };
        if numbered {
            position += 1;
        }
        lines.push(PrLine {
            position: if numbered { position } else { 0 },
            number: r.number,
            title: r.title.clone(),
            url: r.str("url").to_owned(),
            chip,
            chip_class,
            after: o.after.map(|n| (n, url_of(n).unwrap_or_default())),
            note: note.to_owned(),
            draft,
        });
    }
    // Drafts fold away under the list; the others keep the merge order.
    lines.sort_by_key(|l| l.draft);
    Ok(lines)
}

/// One of the repository's earlier tags beside the next release.
pub struct TagLine {
    pub name: String,
    pub title: String,
    pub when: String,
    /// Its page on GitHub.
    pub url: String,
    /// The milestone it marks, on Plan.
    pub milestone_url: Option<String>,
}

/// Tags each card lists, newest first.
pub const TAGS_SHOWN: usize = 8;

/// The repository's tags, apart (D-319): releases, and the tags that mark milestones; the newest
/// of each, and how many there are.
#[derive(Default)]
pub struct TagLists {
    pub releases: Vec<TagLine>,
    pub releases_total: usize,
    pub milestones: Vec<TagLine>,
    pub milestones_total: usize,
}

pub async fn tag_lists(
    c: &mut Conn,
    project_id: i64,
    slug: &str,
    repo: &str,
    tz: &crate::tz::Tz,
) -> anyhow::Result<TagLists> {
    let repo = repo.trim();
    let mut out = TagLists::default();
    for t in prs::project_tags(c, project_id).await? {
        let (list, total) = if t.release {
            (&mut out.releases, &mut out.releases_total)
        } else {
            (&mut out.milestones, &mut out.milestones_total)
        };
        *total += 1;
        if list.len() < TAGS_SHOWN {
            list.push(TagLine {
                // A release's page, or the tagged tree when the tag has none.
                url: if t.release {
                    format!("https://github.com/{repo}/releases/tag/{}", t.tag.name)
                } else {
                    format!("https://github.com/{repo}/tree/{}", t.tag.name)
                },
                milestone_url: t.milestone.as_deref().map(|m| super::projects::plan_href(slug, m, None)),
                when: if t.tag.at > 0 { tz.day(t.tag.at) } else { String::new() },
                name: t.tag.name,
                title: t.tag.title,
            });
        }
    }
    Ok(out)
}

/// A release card.
pub struct ReleaseRow {
    pub tag: String,
    /// Where its trash button posts: the owner drops it ([`prs::drop_release`]).
    pub drop: String,
    pub title: String,
    pub url: String,
    pub waits: String,
    /// The PRs it still waits for: "#58" and its page.
    pub open_prs: Vec<(String, String)>,
    pub buttons: Vec<ButtonView>,
}

pub async fn release_rows(c: &mut Conn, project_id: i64, now: i64) -> anyhow::Result<Vec<ReleaseRow>> {
    let mut out = Vec::new();
    let list = records::query(
        c,
        &records::Query {
            project_id: Some(project_id),
            kinds: vec![Kind::Release],
            states: vec!["waiting".into(), "planned".into()],
            ..Default::default()
        },
    )
    .await?;
    for r in list {
        let waits: Vec<String> = r
            .data
            .get("waits_for")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        let mut open_prs: Vec<(String, String)> = Vec::new();
        for w in &waits {
            if let Ok(x) = records::find_str(c, w, None).await
                && x.state != "merged"
            {
                open_prs.push((format!("#{}", x.number), x.url()));
            }
        }
        out.push(ReleaseRow {
            tag: r.str("tag").to_owned(),
            drop: format!("{}/drop-release", r.url()),
            title: r.title.clone(),
            url: r.url(),
            waits: match (waits.len(), open_prs.len()) {
                (0, _) => "Ready to tag: it waits for no PRs.".into(),
                (n, 0) => format!("Ready to tag: all {n} of its PRs are merged."),
                (n, k) => format!("Waiting for {k} of its {n} PRs:"),
            },
            open_prs,
            buttons: views(c, r.id, now).await?,
        });
    }
    Ok(out)
}

#[derive(Deserialize)]
struct RunForm {
    hash: String,
    next: Option<String>,
}

/// The owner drops a release that won't be tagged (its trash button), and lands back where they
/// pressed it with a line saying so.
async fn drop_release(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ip): Extension<ClientIp>,
    Path((slug, id)): Path<(String, String)>,
    Form(form): Form<DropForm>,
) -> AppResult<Response> {
    actor.require_owner()?;
    let who = actor.name();
    let done = state
        .db
        .run_write(async move |c| {
            let Ok(rref) = records::RecordRef::parse(&format!("{slug}/{id}")) else { return Ok(None) };
            let Some(r) = records::try_find(c, &rref, None).await?.filter(|r| r.kind == Kind::Release) else {
                return Ok(None);
            };
            prs::drop_release(c, &r, &who).await.map(Some)
        })
        .await
        .map_err(|e| AppError::BadRequest(format!("{e:#}")))?
        .ok_or(AppError::NotFound)?;
    let tag = done.str("tag").to_owned();
    let e = Entry::new(&actor, Via::Page, Action::Write, format!("dropped the release {} ({tag})", done.short_id()))
        .project(done.project.clone())
        .target(done.ref_id.clone())
        .ip(Some(ip.0.clone()));
    activity::write(&state.db, e).await;
    let next = safe_next(form.next, format!("/p/{}?tab=prs", done.project));
    let sep = if next.contains('?') { '&' } else { '?' };
    // A tag is letters, digits and . _ - + (add_release): only the + needs escaping.
    Ok(Redirect::to(&format!("{next}{sep}dropped={}", tag.replace('+', "%2B"))).into_response())
}

#[derive(Deserialize)]
struct DropForm {
    next: Option<String>,
}

fn safe_next(next: Option<String>, fallback: String) -> String {
    super::local_path(next.as_deref()).unwrap_or(fallback)
}

async fn run_one(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ip): Extension<ClientIp>,
    Path(id): Path<i64>,
    Form(form): Form<RunForm>,
) -> AppResult<Response> {
    actor.require_owner()?;
    let (record, ok) = press(&state, &actor, &ip, id, &form.hash).await?;
    let next = safe_next(form.next, record.url());
    let sep = if next.contains('?') { '&' } else { '?' };
    Ok(Redirect::to(&format!("{next}{sep}ran={id}&ok={}", u8::from(ok))).into_response())
}

/// Claims, runs and records one button; refreshes a merged PR right away.
async fn press(state: &AppState, actor: &Actor, ip: &ClientIp, id: i64, hash: &str) -> AppResult<(Record, bool)> {
    let hash = hash.to_owned();
    let claimed = state
        .db
        .run(async move |c| actions::claim(c, id, &hash).await)
        .await
        .map_err(|e| AppError::BadRequest(format!("{e:#}")))?;
    // The run lives in its own task: if the phone drops the connection, the merge still finishes
    // and is recorded. The request waits for it as long as it stays open.
    let (state2, actor2, ip2) = (state.clone(), actor.clone(), ip.clone());
    let run = tokio::spawn(async move {
        let started = std::time::Instant::now();
        let result = actions::execute(&claimed).await;
        let ok = result.ok;
        let (a, who) = (claimed.clone(), actor2.name());
        let summary = format!(
            "pressed \"{}\": {}",
            a.label,
            if ok { "done".to_owned() } else { format!("failed, exit {:?}", result.exit_code) }
        );
        let record = state2
            .db
            .run(async move |c| {
                actions::finish(c, &a, &result, &who).await?;
                records::get(c, a.record_id).await
            })
            .await?;
        let e = Entry::new(&actor2, Via::Button, Action::Run, summary)
            .project(record.project.clone())
            .target(record.ref_id.clone())
            .duration_ms(started.elapsed().as_millis() as i64)
            .ip(Some(ip2.0.clone()))
            .severity(if ok { "info" } else { "warn" });
        activity::write(&state2.db, e).await;
        if ok && record.kind == Kind::Pr {
            refresh_pr(&state2, &record).await;
        }
        anyhow::Ok((record, ok))
    });
    let (record, ok) = run.await.map_err(|e| AppError::Internal(e.into()))??;
    Ok((record, ok))
}

async fn refresh_pr(state: &AppState, record: &Record) {
    let slug = record.project.clone();
    let Ok(project) = state.db.run(async move |c| projects::require(c, &slug).await).await else { return };
    let repo = if record.str("repo").is_empty() { project.repo.clone() } else { record.str("repo").to_owned() };
    match state.github.pr(&repo, record.number).await {
        Ok(info) => {
            if let Err(e) = poller::apply(state, &project, &repo, info).await {
                tracing::warn!("refreshing {} after a press: {e:#}", record.ref_id);
            }
        }
        Err(e) => tracing::warn!("refreshing {} after a press: {e:#}", record.ref_id),
    }
}
