//! The Dashboard: one status line, one featured question to answer right there, every other
//! waiting item in one grouped list, then latest activity and the projects. On the phone it's the
//! home-screen app's start page, with the same grouping (the owner, 2026-11-11).

use askama::Template;
use axum::extract::{Query, State};
use axum::response::Response;
use axum::routing::get;
use axum::{Extension, Router};
use serde::Deserialize;
use serde_json::Value;

use super::icons::icon;
use super::pages::{Nav, nav, render};
use super::{AppResult, AppState};
use crate::auth::Actor;
use crate::q;
use crate::records::{self, Kind, Record};
use crate::util::{ago, now_ms};
use crate::{markdown, projects, waiting};

pub fn routes() -> Router<AppState> {
    Router::new().route("/", get(dashboard))
}

struct Featured {
    id: String,
    short: String,
    slug: String,
    url: String,
    project: String,
    when: String,
    /// What it blocks: (T-12, title, page). The chip names the first few by id, with the title
    /// on hover: whole titles in a chip that doesn't wrap ran out of the card (the owner,
    /// 2026-11-25: "this overflows").
    blocks: Vec<(String, String, String)>,
    title: String,
    body_html: String,
    options: Vec<super::uilib::Choice>,
}

struct Item {
    icon: &'static str,
    title: String,
    sub: String,
    url: String,
    action: &'static str,
}

struct Group {
    title: &'static str,
    items: Vec<Item>,
}

struct Activity {
    time: String,
    who: String,
    what: String,
    /// The dot's tone on the timeline (the library's state tones): the owner accent, a failure
    /// bad, a call for the owner warn, the rest quiet.
    tone: &'static str,
    url: Option<String>,
}

struct ProjectLine {
    slug: String,
    name: String,
    online: bool,
    milestone: String,
    percent: i64,
    waiting: i64,
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct DashboardPage {
    nav: Nav,
    online: usize,
    agents: usize,
    machine: String,
    warnings: i64,
    today: String,
    notice: Option<String>,
    featured: Option<Featured>,
    groups: Vec<Group>,
    merge_count: usize,
    activity: Vec<Activity>,
    projects: Vec<ProjectLine>,
    /// The overview tiles on top (D-212).
    overview: super::overview::Overview,
}

#[derive(Deserialize)]
struct DashQuery {
    /// Set after answering from here: the question that was answered.
    answered: Option<String>,
}

async fn dashboard(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<DashQuery>,
    tz: crate::tz::Tz,
) -> AppResult<Response> {
    let today = tz.long(crate::util::now_ms());
    let now = now_ms();
    let answered = q.answered.clone();
    let me = actor.person();
    let data = state
        .db
        .run(async move |c| {
            let w = waiting::load(c).await?;
            let all_projects = projects::list(c).await?;
            let names: std::collections::HashMap<String, String> =
                all_projects.iter().map(|p| (p.slug.clone(), p.name.clone())).collect();
            // People by name, "you" for yourself (D-272).
            let people = crate::people::Names::load(c, me).await?;
            let name = |slug: &str| names.get(slug).cloned().unwrap_or_else(|| slug.to_owned());

            let featured = match w.questions.first() {
                Some(q) => {
                    let mentions = markdown::Mentions::load(c, Some(&q.project), &[&q.body]).await?;
                    Some(featured(q, name(&q.project), waiting::blocked(c, q).await?, now, &mentions))
                }
                None => None,
            };
            let mut groups = Vec::new();
            let mut more: Vec<Item> = Vec::new();
            for q in w.questions.iter().skip(1) {
                let blocks = waiting::blocks(c, q).await.unwrap_or_default();
                let detail = if blocks.is_empty() {
                    format!("asked {}", ago(q.created_at, now))
                } else {
                    format!("blocks {}", blocks.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join(", "))
                };
                more.push(Item {
                    icon: icon("question"),
                    title: q.title.clone(),
                    sub: format!("{} · {detail}", name(&q.project)),
                    url: q.url(),
                    action: "Answer",
                });
            }
            if !more.is_empty() {
                groups.push(Group {
                    title: if featured.is_some() { "More questions" } else { "Questions" },
                    items: more,
                });
            }
            // Questions an agent goes ahead on meanwhile: answer when you get to it.
            let going: Vec<Item> = w
                .going_ahead
                .iter()
                .map(|q| {
                    let n = q.data.get("recommended").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let default = q
                        .data
                        .get("options")
                        .and_then(Value::as_array)
                        .and_then(|o| o.get(n.wrapping_sub(1)))
                        .and_then(|o| o.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    Item {
                        icon: icon("question"),
                        title: q.title.clone(),
                        sub: format!("{} · going ahead with {n}: {default}", name(&q.project)),
                        url: q.url(),
                        action: "Confirm or change",
                    }
                })
                .collect();
            if !going.is_empty() {
                groups.push(Group { title: "Going ahead unless you say otherwise", items: going });
            }
            // Asked in a chat you're having with the agent: no notification, no badge.
            let chat: Vec<Item> = w
                .in_chat
                .iter()
                .map(|q| Item {
                    icon: icon("question"),
                    title: q.title.clone(),
                    sub: format!("{} · asked in your chat", name(&q.project)),
                    url: q.url(),
                    action: "Answer",
                })
                .collect();
            if !chat.is_empty() {
                groups.push(Group { title: "Asked in chat", items: chat });
            }
            let merges: Vec<Item> = w
                .merges
                .iter()
                .map(|r| Item {
                    icon: icon(if r.kind == Kind::Release { "tag" } else { "merge" }),
                    title: r.title.clone(),
                    sub: if r.kind == Kind::Release {
                        format!("{} · {} · every PR merged", name(&r.project), r.str("tag"))
                    } else {
                        format!("{} · #{} · ready, CI {}", name(&r.project), r.number, r.str("ci"))
                    },
                    // PRs are merged on GitHub (D-294).
                    url: if r.kind == Kind::Pr && !r.str("url").is_empty() { r.str("url").to_owned() } else { r.url() },
                    action: if r.kind == Kind::Release { "Tag" } else { "Merge on GitHub" },
                })
                .collect();
            let merge_count = merges.len();
            if !merges.is_empty() {
                groups.push(Group { title: "Merge and release", items: merges });
            }
            let builds: Vec<Item> = w
                .builds
                .iter()
                .map(|r| Item {
                    icon: icon("build"),
                    title: r.title.clone(),
                    sub: format!("{} · {}", name(&r.project), ago(r.created_at, now)),
                    url: r.url(),
                    action: "Try it",
                })
                .collect();
            if !builds.is_empty() {
                groups.push(Group { title: "Builds to try", items: builds });
            }
            // What the owner can test, per project (not counted: they test when they can).
            let to_test: Vec<Item> = {
                let d = crate::sql::Dialect::of(c);
                let rows = q!(format!(
                    "SELECT p.slug, p.name, count(*), {}
                     FROM records r JOIN projects p ON p.id = r.project_id
                     WHERE r.kind = 'test' AND r.state = 'open' AND p.status != 'archived'
                     GROUP BY p.id, p.slug, p.name ORDER BY min(r.created_at)",
                    d.group_concat_distinct(&d.json_text("r.data", "category"))
                ))
                .rows(c)
                .await
                .map(|v| {
                    v.into_iter().map(|row| -> anyhow::Result<_> {
                        let row = &row;
                        Ok((
                            row.get::<String>(0)?,
                            row.get::<String>(1)?,
                            row.get::<i64>(2)?,
                            row.get::<Option<String>>(3)?,
                        ))
                    })
                })?;
                rows.filter_map(Result::ok)
                    .map(|(slug, pname, n, cats)| Item {
                        icon: icon("task"),
                        title: format!("{pname}: {n} to test"),
                        sub: cats.unwrap_or_default().replace(',', ", "),
                        url: format!("/p/{slug}?tab=builds"),
                        action: "Test",
                    })
                    .collect()
            };
            if !to_test.is_empty() {
                groups.push(Group { title: "To test", items: to_test });
            }
            // The owner, 2026-11-11: "put it on the dashboard in the existing card under a new
            // title "external PRs / issues"". Only drafts waiting for their Send.
            let drafts: Vec<Item> = w
                .drafts
                .iter()
                .filter_map(|r| {
                    let p = crate::outgoing::pending(r)?;
                    Some(Item {
                        icon: icon("draft"),
                        title: crate::outgoing::heading(r, &p),
                        sub: format!(
                            "{} · draft, waiting for your Send{}",
                            name(&r.project),
                            if p.version > 1 { format!(" · version {}", p.version) } else { String::new() }
                        ),
                        url: r.url(),
                        action: "Review",
                    })
                })
                .collect();
            if !drafts.is_empty() {
                groups.push(Group { title: "External PRs / issues", items: drafts });
            }

            let mut seen = std::collections::HashSet::new();
            // A button being added is part of the PR's story, each piece of feedback part of "Owner
            // tried build #n", and a PR found on GitHub shows under "Merge and release"; none is
            // news of its own. An archived project has no news. Left out in the query, as an
            // import brings hundreds at once (R1 04-14).
            let activity = records::recent_news(c, &["action.added", "feedback.created", "pr.created"], 60)
                .await?
                .into_iter()
                // A message lands in every recipient's feed; show it once.
                .filter(|e| seen.insert((e.summary.clone(), e.actor.clone(), e.at / 1000)))
                .take(12)
                .map(|e| Activity {
                    time: tz.hm(e.at),
                    who: if people.is_person(&e.actor) {
                        people.who(&e.actor)
                    } else {
                        names.get(e.actor.as_str()).cloned().unwrap_or_else(|| e.actor.clone())
                    },
                    tone: if e.kind == "question.answered" || people.is_person(&e.actor) {
                        "accent"
                    } else if e.kind.contains("failed") {
                        "bad"
                    } else if e.kind == "owner.notified" {
                        "warn"
                    } else {
                        "quiet"
                    },
                    url: e.record.as_ref().and_then(|r| r.split_once('/')).map(|(p, id)| format!("/p/{p}/{id}")),
                    what: lowercase_first(&plain(e.summary.strip_prefix("Owner ").unwrap_or(&e.summary))),
                })
                .collect();

            let mut lines = Vec::new();
            let open_by_project = |id: i64| w.questions.iter().filter(|q| q.project_id == id).count() as i64;
            for p in all_projects.iter().filter(|p| p.status == "active") {
                let ms = projects::milestones(c, p.id).await?;
                let current = ms.iter().filter(|m| m.parent_id.is_none()).find(|m| m.state == "active");
                let percent = match current {
                    Some(m) => {
                        let ids: Vec<i64> = projects::with_steps(&ms, m.id);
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
                        if tasks.is_empty() { 0 } else { (done * 100 / tasks.len()) as i64 }
                    }
                    None => 0,
                };
                lines.push(ProjectLine {
                    slug: p.slug.clone(),
                    name: p.name.clone(),
                    online: p.agent.online(now),
                    milestone: current.map(|m| format!("{} · {}", m.name, m.title)).unwrap_or_else(|| "—".into()),
                    percent,
                    waiting: open_by_project(p.id),
                });
            }
            let agents = all_projects.iter().filter(|p| p.status == "active" && p.agent.seen_at.is_some()).count();
            // Online among the agents counted beside it: an archived project's isn't (R1 04-13).
            let online = all_projects.iter().filter(|p| p.status == "active" && p.agent.online(now)).count();
            // Counted as the Log it links to shows them: without the lines of build output, which
            // the Log leaves out unless asked. The job's own row carries its warnings.
            let warnings: i64 = q!(
                "SELECT count(*) FROM log WHERE severity IN ('warn', 'error') AND action != 'output' AND at > ?1",
                now - 86_400_000
            )
            .one(c)
            .await?;
            let notice = match answered {
                Some(id) => match records::RecordRef::parse(&id) {
                    Ok(r) => records::try_find(c, &r, None).await?.filter(|q| q.state == "answered").map(|q| {
                        format!("Sent to {}: {}. The agent gets your answer word for word.", name(&q.project), q.ref_id)
                    }),
                    Err(_) => None,
                },
                None => None,
            };
            let overview = super::overview::load(c, now, &tz, online, agents).await?;
            Ok((featured, groups, merge_count, activity, lines, agents, online, warnings, notice, overview))
        })
        .await?;
    let (featured, groups, merge_count, activity, projects, agents, online, warnings, notice, overview) = data;
    let overview = super::overview::with_machine(overview);
    render(DashboardPage {
        nav: nav(&state, &actor, "/").await,
        online,
        agents,
        machine: overview.machine_line.clone(),
        warnings,
        today,
        notice,
        featured,
        groups,
        merge_count,
        activity,
        projects,
        overview,
    })
}

/// The question on top, the record ids in its text linked (D-271).
fn featured(q: &Record, project: String, blocks: Vec<Record>, now: i64, mentions: &markdown::Mentions) -> Featured {
    let rec = q.data.get("recommended").and_then(Value::as_u64).unwrap_or(0) as usize;
    let options = q
        .data
        .get("options")
        .and_then(Value::as_array)
        .map(|opts| {
            opts.iter()
                .enumerate()
                .map(|(i, o)| {
                    let s = |k: &str| o.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
                    super::uilib::Choice { n: i + 1, title: s("title"), detail: s("detail"), recommended: rec == i + 1 }
                })
                .collect()
        })
        .unwrap_or_default();
    Featured {
        id: q.ref_id.clone(),
        short: q.short_id(),
        slug: q.project.clone(),
        url: q.url(),
        project,
        when: format!("asked {}", ago(q.created_at, now)),
        blocks: blocks.iter().map(|r| (r.short_id(), r.title.clone(), r.url())).collect(),
        title: q.title.clone(),
        body_html: mentions.html(&q.body),
        options,
    }
}

/// One line without Markdown marks: summaries quote messages and notes as written.
fn plain(s: &str) -> String {
    let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.replace("**", "").replace('`', "")
}

fn lowercase_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        // Keep ids and names ("Q-1 …", "Vinculum …") as they are; lower only plain words.
        Some(f)
            if f.is_uppercase() && c.clone().next().is_some_and(|n| n.is_lowercase()) && !s.starts_with("Owner") =>
        {
            f.to_lowercase().chain(c).collect()
        }
        _ => s.replace("Owner answered", "answered"),
    }
}
