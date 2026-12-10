//! What's waiting on the owner, across all projects: the Dashboard, the phone inbox and the
//! count in the navigation all come from here.
//!
//! The owner, 2026-11-11: merges "don't really matter that much. we could keep a separate count
//! for that". So merges and releases are listed but not counted in the badge.

use serde_json::Value;

use crate::q;
use crate::records::{self, Event, Kind, Query, Record};
use crate::sql::Conn;
use crate::util::now_ms;

pub struct Waiting {
    /// Open questions, the one to answer first at the front (not the ones agents go ahead on).
    pub questions: Vec<Record>,
    /// Open questions whose agent goes ahead with its recommendation meanwhile; not counted.
    pub going_ahead: Vec<Record>,
    /// Open questions asked in a chat the owner is having with the agent; not counted.
    pub in_chat: Vec<Record>,
    /// PRs and releases with a button for the owner (M4).
    pub merges: Vec<Record>,
    /// Builds published for the owner to try (M5).
    pub builds: Vec<Record>,
    /// Drafts for other people's repositories, waiting for the owner's Send.
    pub drafts: Vec<Record>,
}

pub async fn load(conn: &mut Conn) -> anyhow::Result<Waiting> {
    let questions = records::query(
        conn,
        &Query { kinds: vec![Kind::Question], states: vec!["open".into()], limit: 0, ..Default::default() },
    )
    .await?;
    // Urgent first, then questions that block something, then the oldest.
    let (going_ahead, questions): (Vec<Record>, Vec<Record>) = questions.into_iter().partition(is_going_ahead);
    let (in_chat, mut questions): (Vec<Record>, Vec<Record>) = questions.into_iter().partition(is_in_chat);
    let blocking = blocking_ids(conn).await?;
    questions.sort_by_key(|q| {
        let urgent = q.data.get("urgent").and_then(Value::as_bool).unwrap_or(false);
        (!urgent, !blocking.contains(&q.id), q.created_at)
    });
    // PRs that can be merged now (ready, and not waiting for a PR they're based on), in each
    // project's merge order; then releases whose PRs are all merged.
    let mut merges: Vec<Record> = Vec::new();
    let mut with_prs: Vec<i64> =
        records::query(conn, &Query { kinds: vec![Kind::Pr], states: vec!["open".into()], ..Default::default() })
            .await?
            .iter()
            .map(|r| r.project_id)
            .collect();
    with_prs.sort_unstable();
    with_prs.dedup();
    for project_id in with_prs {
        for o in crate::prs::merge_order(conn, project_id).await? {
            if o.after.is_none() && crate::prs::ready_in_order(&o).is_ok() {
                merges.push(o.record);
            }
        }
    }
    for r in records::query(
        conn,
        &Query { kinds: vec![Kind::Release], states: vec!["waiting".into()], ..Default::default() },
    )
    .await?
    {
        if crate::prs::release_ready(conn, &r).await? {
            merges.push(r);
        }
    }
    let builds = records::query(
        conn,
        &Query { kinds: vec![Kind::Build], states: vec!["published".into()], limit: 0, ..Default::default() },
    )
    .await?
    .into_iter()
    .filter(|r| r.data.get("ready_for_feedback").and_then(Value::as_bool).unwrap_or(false))
    .collect();
    // An archived project waits for nothing.
    let archived: Vec<i64> = {
        q!("SELECT id FROM projects WHERE status = 'archived'")
            .col(conn)
            .await
            .map(|v| v.into_iter().map(anyhow::Ok))?
            .collect::<Result<_, _>>()?
    };
    let mut builds: Vec<Record> = builds;
    let mut drafts: Vec<Record> = records::query(
        conn,
        &Query {
            kinds: vec![Kind::Contribution],
            states: vec!["shown".into(), "sent".into()],
            limit: 0,
            ..Default::default()
        },
    )
    .await?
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

/// Leaves out archived projects' records.
const LIVE: &str = "AND project_id NOT IN (SELECT id FROM projects WHERE status = 'archived')";

/// Just the badge number, for every page's navigation.
pub async fn count(conn: &mut Conn) -> anyhow::Result<usize> {
    let d = crate::sql::Dialect::of(conn);
    let questions: i64 = q!(format!(
        "SELECT count(*) FROM records WHERE kind = 'question' AND state = 'open'
               AND NOT {} AND NOT {} {LIVE}",
        d.json_true("data", "going_ahead"),
        d.json_true("data", "in_chat"),
    ))
    .one(conn)
    .await?;
    let builds: i64 = q!(format!(
        "SELECT count(*) FROM records WHERE kind = 'build' AND state = 'published' AND {} {LIVE}",
        d.json_true("data", "ready_for_feedback")
    ))
    .one(conn)
    .await?;
    let drafts: i64 = q!(format!(
        "SELECT count(*) FROM records WHERE kind = 'contribution'
               AND (state = 'shown' OR (state = 'sent' AND {} = 'shown')) {LIVE}",
        d.json_text("data", "reply.state")
    ))
    .one(conn)
    .await?;
    Ok((questions + builds + drafts) as usize)
}

/// A question its agent goes ahead on with its recommendation (no badge, no notification).
pub fn is_going_ahead(q: &Record) -> bool {
    q.data.get("going_ahead").and_then(Value::as_bool).unwrap_or(false)
}

/// A question asked in a chat the owner is having with its agent (no badge, no notification).
pub fn is_in_chat(q: &Record) -> bool {
    q.data.get("in_chat").and_then(Value::as_bool).unwrap_or(false)
}

async fn blocking_ids(conn: &mut Conn) -> anyhow::Result<Vec<i64>> {
    let rows = q!("SELECT DISTINCT from_id FROM links WHERE relation = 'blocks'")
        .col(conn)
        .await
        .map(|v| v.into_iter().map(anyhow::Ok))?;
    rows.collect::<Result<_, _>>()
}

/// What a question blocks, by name and page, for "Blocks: Sidebar layout".
pub async fn blocks(conn: &mut Conn, q: &Record) -> anyhow::Result<Vec<(String, String)>> {
    Ok(blocked(conn, q).await?.into_iter().map(|r| (r.title.clone(), r.url())).collect())
}

/// The records the question holds, in the order they were linked.
pub async fn blocked(conn: &mut Conn, q: &Record) -> anyhow::Result<Vec<Record>> {
    let ids: Vec<i64> = q!("SELECT to_id FROM links WHERE from_id = ?1 AND relation = 'blocks' ORDER BY id", q.id)
        .col(conn)
        .await
        .map(|v| v.into_iter().map(anyhow::Ok))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        out.push(records::get(conn, id).await?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// The agent's side: what happened in its project since it last looked.

/// Events in the project that someone else caused (the owner answering, another agent, the
/// consultant, AgentFlow itself), after the agent's cursor.
/// Returns at most `UNREAD_PAGE`; the caller moves the cursor to the last one it handed out.
pub async fn unread(conn: &mut Conn, project_id: i64, slug: &str) -> anyhow::Result<Vec<Event>> {
    let after = cursor(conn, project_id).await?;
    records::events_by_others(conn, project_id, slug, after, UNREAD_PAGE).await
}

pub const UNREAD_PAGE: i64 = 200;

/// Reads the news: unread events by others, oldest first, and moves the bookmark past them, so
/// each comes once, whichever way it reaches the agent (since_last_check, a write call's reply,
/// `flow news`).
pub async fn read_news(conn: &mut Conn, project_id: i64, slug: &str) -> anyhow::Result<Vec<Event>> {
    let events = unread(conn, project_id, slug).await?;
    if let Some(last) = events.last() {
        set_cursor(conn, project_id, last.seq).await?;
    }
    Ok(events)
}

/// News again: events by others within the last `window_ms`, read or not; the bookmark stays.
pub async fn news_again(conn: &mut Conn, project_id: i64, slug: &str, window_ms: i64) -> anyhow::Result<Vec<Event>> {
    records::events_by_others_since(conn, project_id, slug, now_ms() - window_ms, UNREAD_PAGE).await
}

/// How an event reads in news.
pub fn news_json(e: &Event) -> serde_json::Value {
    serde_json::json!({"at": crate::util::fmt_utc(e.at), "record": e.record, "what": e.summary, "by": e.actor})
}

/// News as it's handed out: each event as `news_json`, and a handbook change with what it
/// changed (`handbook`: the file, the revision, its sections and their new text).
pub async fn news_list(conn: &mut Conn, events: &[Event]) -> anyhow::Result<Vec<serde_json::Value>> {
    let mut out = Vec::with_capacity(events.len());
    for e in events {
        let mut j = news_json(e);
        if e.kind == "handbook"
            && let Some(about) = &e.about
            && let Some(n) = crate::handbook::notice(conn, about).await?
        {
            j["handbook"] = n;
        }
        out.push(j);
    }
    Ok(out)
}

/// How many unread events there are, without a cap.
pub async fn unread_count(conn: &mut Conn, project_id: i64, slug: &str) -> anyhow::Result<i64> {
    let after = cursor(conn, project_id).await?;
    q!("SELECT count(*) FROM events WHERE project_id = ?1 AND seq > ?2 AND actor != ?3", project_id, after, slug)
        .one(conn)
        .await
}

pub async fn cursor(c: &mut Conn, project_id: i64) -> anyhow::Result<i64> {
    let at: Option<i64> = q!("SELECT last_seq FROM cursors WHERE project_id = ?1", project_id).opt_one(c).await?;
    match at {
        Some(at) => Ok(at),
        // A new agent starts from now, not from the project's whole history.
        None => {
            let latest = latest_seq(c).await?;
            set_cursor(c, project_id, latest).await?;
            Ok(latest)
        }
    }
}

pub async fn set_cursor(c: &mut Conn, project_id: i64, seq: i64) -> anyhow::Result<()> {
    q!(
        format!(
            "INSERT INTO cursors (project_id, last_seq, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (project_id) DO UPDATE SET last_seq = {}, updated_at = excluded.updated_at",
            crate::sql::Dialect::of(c).greatest("cursors.last_seq", "excluded.last_seq")
        ),
        project_id,
        seq,
        now_ms()
    )
    .exec(c)
    .await?;
    Ok(())
}

/// The newest event seq overall; where a new agent starts reading.
pub async fn latest_seq(c: &mut Conn) -> anyhow::Result<i64> {
    q!("SELECT coalesce(max(seq), 0) FROM events").one(c).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::records::NewRecord;
    use serde_json::{Map, json};

    #[tokio::test]
    async fn urgent_and_blocking_questions_come_first() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "v", "V", "t").await?.id;
            let q = async |c: &mut crate::sql::Conn, title: &str, urgent: bool| {
                let mut data = Map::new();
                if urgent {
                    data.insert("urgent".into(), json!(true));
                }
                records::create(
                    c,
                    p,
                    "v",
                    NewRecord { kind: Some(Kind::Question), title: title.into(), data, ..Default::default() },
                )
                .await
            };
            let _old = q(c, "old", false).await?;
            let blocker = q(c, "blocker", false).await?;
            let urgent = q(c, "urgent", true).await?;
            let task = records::create(
                c,
                p,
                "v",
                NewRecord { kind: Some(Kind::Task), title: "t".into(), ..Default::default() },
            )
            .await?;
            records::link(c, &blocker, &task, "blocks", "v").await?;
            let w = super::load(c).await?;
            let order: Vec<_> = w.questions.iter().map(|q| q.title.as_str()).collect();
            assert_eq!(order, ["urgent", "blocker", "old"]);
            assert_eq!(count(c).await?, 3);
            assert_eq!(blocks(c, &blocker).await?, [("t".to_owned(), "/p/v/T-1".to_owned())]);
            let _ = urgent;
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unread_skips_own_events_and_starts_now() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "v", "V", "admin").await?.id;
            assert!(unread(c, p, "v").await?.is_empty(), "history before the first look isn't unread");
            records::event(c, Some(p), None, "x", "agent did something", "v").await?;
            let seq = records::event(c, Some(p), None, "question.answered", "Owner answered Q-1", "owner").await?;
            let u = unread(c, p, "v").await?;
            assert_eq!(u.len(), 1);
            set_cursor(c, p, seq).await?;
            assert!(unread(c, p, "v").await?.is_empty());
            set_cursor(c, p, 1).await?;
            assert_eq!(cursor(c, p).await?, seq, "cursors never move back");
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn many_own_events_dont_hide_the_owners() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "v", "V", "admin").await?.id;
            cursor(c, p).await?;
            for i in 0..250 {
                records::event(c, Some(p), None, "task.created", &format!("own {i}"), "v").await?;
            }
            records::event(c, Some(p), None, "question.answered", "Owner answered Q-1", "owner").await?;
            let u = unread(c, p, "v").await?;
            assert_eq!(u.len(), 1);
            assert_eq!(unread_count(c, p, "v").await?, 1);
            for i in 0..(UNREAD_PAGE + 5) {
                records::event(c, Some(p), None, "x", &format!("theirs {i}"), "owner").await?;
            }
            let page = unread(c, p, "v").await?;
            assert_eq!(page.len() as i64, UNREAD_PAGE);
            set_cursor(c, p, page.last().unwrap().seq).await?;
            assert_eq!(unread(c, p, "v").await?.len(), 6, "the rest stays unread, nothing is skipped");
            Ok(())
        })
        .await
        .unwrap();
    }
}
