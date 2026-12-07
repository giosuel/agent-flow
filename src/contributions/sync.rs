//! The rusqlite versions of contributions's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::github::ItemInfo;
use crate::records::{self, Kind, NewRecord, Patch, Query, Record};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde_json::{Map, Value};

use super::*;

/// Refuses a new one when the project watches MAX_WATCHED already.
pub fn check_room(conn: &Connection, project_id: i64) -> anyhow::Result<()> {
    let open = records::sync::query(
        conn,
        &Query {
            project_id: Some(project_id),
            kinds: vec![Kind::Contribution],
            states: vec![WATCHING.into()],
            limit: 0,
            ..Default::default()
        },
    )?
    .len();
    if open >= MAX_WATCHED {
        anyhow::bail!("this project watches {open} contributions already; that's the most at once");
    }
    Ok(())
}

/// Starts watching `repo#number` for a project. Idempotent.
pub fn track(
    conn: &Connection,
    project_id: i64,
    repo: &str,
    number: i64,
    info: &ItemInfo,
    author: &str,
) -> anyhow::Result<Record> {
    let existing = records::sync::query(
        conn,
        &Query { project_id: Some(project_id), kinds: vec![Kind::Contribution], ..Default::default() },
    )?
    .into_iter()
    .find(|r| r.str("repo") == repo && r.data.get("number").and_then(Value::as_i64) == Some(number));
    if let Some(r) = existing {
        return Ok(r);
    }
    // The draft of this PR or issue, when it was sent some other way (its Send failed and the
    // agent opened it with the owner's go): it becomes the watched record instead of waiting on
    // the owner for good next to a second one (imaginarium/C-2 and C-3, 2026-11-24).
    if let Some(d) = unsent_draft(conn, project_id, repo, info)? {
        let mut data = Map::new();
        data.insert("number".into(), number.into());
        data.insert("url".into(), info.url.clone().into());
        data.insert("sent_title".into(), d.title.clone().into());
        data.insert("sent_body".into(), d.body.clone().into());
        data.insert("sent_at".into(), crate::util::now_ms().into());
        data.insert("sent_by".into(), author.into());
        data.insert("comments".into(), info.comments.into());
        data.insert("reviews".into(), info.reviews.into());
        data.insert("review_comments".into(), info.review_comments.into());
        let state = finished_state(&info.state).unwrap_or(WATCHING);
        let (r, _) = records::sync::update(
            conn,
            &d,
            author,
            Patch {
                title: Some(format!("{repo}#{number}: {}", info.title)),
                state: Some(state.into()),
                data,
                note: format!("sent outside AgentFlow: {}", info.url),
                ..Default::default()
            },
        )?;
        return Ok(r);
    }
    check_room(conn, project_id)?;
    let mut data = Map::new();
    data.insert("repo".into(), repo.into());
    data.insert("number".into(), number.into());
    data.insert("url".into(), info.url.clone().into());
    data.insert("type".into(), if info.is_pr { "pr" } else { "issue" }.into());
    data.insert("comments".into(), info.comments.into());
    data.insert("reviews".into(), info.reviews.into());
    data.insert("review_comments".into(), info.review_comments.into());
    let state = finished_state(&info.state).unwrap_or(WATCHING);
    records::sync::create(
        conn,
        project_id,
        author,
        NewRecord {
            kind: Some(Kind::Contribution),
            title: format!("{repo}#{number}: {}", info.title),
            state: Some(state.into()),
            data,
            ..Default::default()
        },
    )
}

/// A draft PR or issue of the project, not sent yet, for the same repository with GitHub's title.
pub fn unsent_draft(conn: &Connection, project_id: i64, repo: &str, info: &ItemInfo) -> anyhow::Result<Option<Record>> {
    let kind = if info.is_pr { "pr" } else { "issue" };
    let title = info.title.trim();
    Ok(records::sync::query(
        conn,
        &Query {
            project_id: Some(project_id),
            kinds: vec![Kind::Contribution],
            states: vec!["draft".into(), "shown".into(), "approved".into()],
            limit: 0,
            ..Default::default()
        },
    )?
    .into_iter()
    .find(|r| {
        r.str("repo").eq_ignore_ascii_case(repo)
            && r.str("type") == kind
            && r.data.get("number").is_none()
            && r.title.trim().eq_ignore_ascii_case(title)
    }))
}

/// Applies what GitHub says now; returns what to tell the agent, if anything changed.
pub fn update(conn: &Connection, r: &Record, info: &ItemInfo) -> anyhow::Result<Option<String>> {
    let state = finished_state(&info.state).unwrap_or(r.state.as_str());
    let counts = [
        ("comments", info.comments, "new comment", "new comments"),
        ("reviews", info.reviews, "new review", "new reviews"),
        ("review_comments", info.review_comments, "new comment on the code", "new comments on the code"),
    ];
    let mut news = Vec::new();
    let mut moved = false;
    for (key, now, one, many) in counts {
        // A record from before a count was kept starts from today's number, quietly.
        let Some(before) = r.data.get(key).and_then(Value::as_i64) else {
            moved = true;
            continue;
        };
        if now > before {
            let n = now - before;
            news.push(format!("{n} {}", if n == 1 { one } else { many }));
        }
        moved |= now != before;
    }
    if state != r.state {
        news.push(format!("now {state}"));
    }
    if news.is_empty() && !moved {
        return Ok(None);
    }
    let mut data = Map::new();
    for (key, now, ..) in counts {
        data.insert(key.into(), now.into());
    }
    let (r, _) = records::sync::update(
        conn,
        r,
        "github",
        // Only a state GitHub reports is written: "the state I read" would undo a change since.
        Patch { state: finished_state(&info.state).map(Into::into), data, quiet: true, ..Default::default() },
    )?;
    if news.is_empty() {
        return Ok(None);
    }
    let what = format!("{}: {} ({})", r.title, news.join(", "), r.str("url"));
    records::sync::event(conn, Some(r.project_id), Some(r.id), "contribution.updated", &what, "github")?;
    Ok(Some(what))
}

/// Contributions still worth watching: not merged or closed.
pub fn watched(conn: &Connection) -> anyhow::Result<Vec<Record>> {
    records::sync::query(
        conn,
        &Query { kinds: vec![Kind::Contribution], states: vec![WATCHING.into()], ..Default::default() },
    )
}
