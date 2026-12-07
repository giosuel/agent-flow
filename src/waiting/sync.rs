//! The rusqlite versions of waiting's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::records::{self, Event, Kind, Query, Record};
use crate::util::now_ms;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use super::*;

pub fn cursor(conn: &Connection, project_id: i64) -> anyhow::Result<i64> {
    let c: Option<i64> =
        conn.query_row("SELECT last_seq FROM cursors WHERE project_id = ?1", [project_id], |r| r.get(0)).optional()?;
    match c {
        Some(c) => Ok(c),
        // A new agent starts from now, not from the project's whole history.
        None => {
            let latest = latest_seq(conn)?;
            set_cursor(conn, project_id, latest)?;
            Ok(latest)
        }
    }
}

pub fn set_cursor(conn: &Connection, project_id: i64, seq: i64) -> anyhow::Result<()> {
    conn.execute(
        "INSERT INTO cursors (project_id, last_seq, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (project_id) DO UPDATE SET last_seq = max(last_seq, excluded.last_seq), updated_at = excluded.updated_at",
        params![project_id, seq, now_ms()],
    )?;
    Ok(())
}

/// The newest event seq overall; where a new agent starts reading.
pub fn latest_seq(conn: &Connection) -> anyhow::Result<i64> {
    Ok(conn.query_row("SELECT coalesce(max(seq), 0) FROM events", [], |r| r.get(0))?)
}

/// Just the badge number, for every page's navigation.
pub fn count(conn: &Connection) -> anyhow::Result<usize> {
    let questions: i64 = conn.query_row(
        &format!(
            "SELECT count(*) FROM records WHERE kind = 'question' AND state = 'open'
               AND NOT coalesce(json_extract(data, '$.going_ahead'), 0)
               AND NOT coalesce(json_extract(data, '$.in_chat'), 0) {LIVE}"
        ),
        [],
        |r| r.get(0),
    )?;
    let builds: i64 = conn.query_row(
        &format!("SELECT count(*) FROM records WHERE kind = 'build' AND state = 'published' AND json_extract(data, '$.ready_for_feedback') {LIVE}"),
        [],
        |r| r.get(0),
    )?;
    let drafts: i64 = conn.query_row(
        &format!(
            "SELECT count(*) FROM records WHERE kind = 'contribution'
               AND (state = 'shown' OR (state = 'sent' AND json_extract(data, '$.reply.state') = 'shown')) {LIVE}"
        ),
        [],
        |r| r.get(0),
    )?;
    Ok((questions + builds + drafts) as usize)
}

pub fn blocking_ids(conn: &Connection) -> anyhow::Result<Vec<i64>> {
    let mut stmt = conn.prepare("SELECT DISTINCT from_id FROM links WHERE relation = 'blocks'")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// What a question blocks, by name and page, for "Blocks: Sidebar layout".
pub fn blocks(conn: &Connection, q: &Record) -> anyhow::Result<Vec<(String, String)>> {
    Ok(blocked(conn, q)?.into_iter().map(|r| (r.title.clone(), r.url())).collect())
}

/// The records the question holds, in the order they were linked.
pub fn blocked(conn: &Connection, q: &Record) -> anyhow::Result<Vec<Record>> {
    let mut stmt = conn.prepare("SELECT to_id FROM links WHERE from_id = ?1 AND relation = 'blocks' ORDER BY id")?;
    let ids: Vec<i64> = stmt.query_map([q.id], |r| r.get(0))?.collect::<Result<_, _>>()?;
    ids.into_iter().map(|id| records::sync::get(conn, id)).collect()
}

/// Events in the project that someone else caused (the owner answering, another agent, the
/// consultant, AgentFlow itself), after the agent's cursor.
/// Returns at most `UNREAD_PAGE`; the caller moves the cursor to the last one it handed out.
pub fn unread(conn: &Connection, project_id: i64, slug: &str) -> anyhow::Result<Vec<Event>> {
    let after = sync::cursor(conn, project_id)?;
    records::sync::events_by_others(conn, project_id, slug, after, UNREAD_PAGE)
}

/// Reads the news: unread events by others, oldest first, and moves the bookmark past them, so
/// each comes once, whichever way it reaches the agent (since_last_check, a write call's reply,
/// `flow news`).
pub fn read_news(conn: &Connection, project_id: i64, slug: &str) -> anyhow::Result<Vec<Event>> {
    let events = unread(conn, project_id, slug)?;
    if let Some(last) = events.last() {
        sync::set_cursor(conn, project_id, last.seq)?;
    }
    Ok(events)
}

/// News again: events by others within the last `window_ms`, read or not; the bookmark stays.
pub fn news_again(conn: &Connection, project_id: i64, slug: &str, window_ms: i64) -> anyhow::Result<Vec<Event>> {
    records::sync::events_by_others_since(conn, project_id, slug, now_ms() - window_ms, UNREAD_PAGE)
}

/// How many unread events there are, without a cap.
pub fn unread_count(conn: &Connection, project_id: i64, slug: &str) -> anyhow::Result<i64> {
    let after = sync::cursor(conn, project_id)?;
    Ok(conn.query_row(
        "SELECT count(*) FROM events WHERE project_id = ?1 AND seq > ?2 AND actor != ?3",
        params![project_id, after, slug],
        |r| r.get(0),
    )?)
}

pub fn load(conn: &Connection) -> anyhow::Result<Waiting> {
    let questions = records::sync::query(
        conn,
        &Query { kinds: vec![Kind::Question], states: vec!["open".into()], limit: 0, ..Default::default() },
    )?;
    // Urgent first, then questions that block something, then the oldest.
    let (going_ahead, questions): (Vec<Record>, Vec<Record>) = questions.into_iter().partition(is_going_ahead);
    let (in_chat, mut questions): (Vec<Record>, Vec<Record>) = questions.into_iter().partition(is_in_chat);
    let blocking = sync::blocking_ids(conn)?;
    questions.sort_by_key(|q| {
        let urgent = q.data.get("urgent").and_then(Value::as_bool).unwrap_or(false);
        (!urgent, !blocking.contains(&q.id), q.created_at)
    });
    // PRs that can be merged now (ready, and not waiting for a PR they're based on), in each
    // project's merge order; then releases whose PRs are all merged.
    let mut merges: Vec<Record> = Vec::new();
    let mut with_prs: Vec<i64> = records::sync::query(
        conn,
        &Query { kinds: vec![Kind::Pr], states: vec!["open".into()], ..Default::default() },
    )?
    .iter()
    .map(|r| r.project_id)
    .collect();
    with_prs.sort_unstable();
    with_prs.dedup();
    for project_id in with_prs {
        for o in crate::prs::sync::merge_order(conn, project_id)? {
            if o.after.is_none() && crate::prs::ready_in_order(&o).is_ok() {
                merges.push(o.record);
            }
        }
    }
    for r in records::sync::query(
        conn,
        &Query { kinds: vec![Kind::Release], states: vec!["waiting".into()], ..Default::default() },
    )? {
        if crate::prs::sync::release_ready(conn, &r)? {
            merges.push(r);
        }
    }
    let builds = records::sync::query(
        conn,
        &Query { kinds: vec![Kind::Build], states: vec!["published".into()], limit: 0, ..Default::default() },
    )?
    .into_iter()
    .filter(|r| r.data.get("ready_for_feedback").and_then(Value::as_bool).unwrap_or(false))
    .collect();
    // An archived project waits for nothing.
    let archived: Vec<i64> = {
        let mut stmt = conn.prepare("SELECT id FROM projects WHERE status = 'archived'")?;
        stmt.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?
    };
    let mut builds: Vec<Record> = builds;
    let mut drafts: Vec<Record> = records::sync::query(
        conn,
        &Query {
            kinds: vec![Kind::Contribution],
            states: vec!["shown".into(), "sent".into()],
            limit: 0,
            ..Default::default()
        },
    )?
    .into_iter()
    .filter(crate::outgoing::waits_for_owner)
    .collect();
    drafts.sort_by_key(|r| r.updated_at);
    let (mut going_ahead, mut in_chat) = (going_ahead, in_chat);
    for list in [&mut questions, &mut going_ahead, &mut in_chat, &mut merges, &mut builds, &mut drafts] {
        list.retain(|r| !archived.contains(&r.project_id));
    }
    Ok(Waiting { questions, going_ahead, in_chat, merges, builds, drafts })
}
