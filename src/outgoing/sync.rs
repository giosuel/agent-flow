//! The rusqlite versions of outgoing's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::records::{self, Kind, NewRecord, Patch, Record, RecordRef};
use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::*;

pub fn checks(conn: &Connection, r: &Record, p: &Pending<'_>) -> anyhow::Result<Vec<Check>> {
    let mut out = Vec::new();
    // AgentFlow restarted while it was being sent (see `recover_interrupted`).
    if p.data.get("interrupted_at").is_some() {
        let repo = r.str("repo");
        let link = match p.kind {
            DraftType::Pr => (format!("{repo}'s pull requests"), format!("https://github.com/{repo}/pulls")),
            DraftType::Issue => (format!("{repo}'s issues"), format!("https://github.com/{repo}/issues")),
            DraftType::Comment | DraftType::Commits => (r.title.clone(), r.str("url").to_owned()),
        };
        out.push(Check {
            ok: false,
            text: "AgentFlow restarted while this was being sent. Before you send it again, look whether it got there:"
                .into(),
            link: Some(link),
        });
    }
    if let Some(t) = r.data.get("template").and_then(|t| t.get("text")).and_then(Value::as_str)
        && p.kind == DraftType::Pr
    {
        let name = r.data.get("template").and_then(|t| t.get("name")).and_then(Value::as_str).unwrap_or("");
        let missing = missing_headings(t, p.body);
        out.push(Check {
            ok: missing.is_empty(),
            text: if missing.is_empty() {
                format!("Has every heading of their PR template ({name})")
            } else {
                format!("Their PR template ({name}) has headings the text doesn't: {}", missing.join(", "))
            },
            link: None,
        });
    }
    // No check of Claude's attribution: that's the standard of the user's own agent, which they
    // override in its configuration if they want (the owner, 2026-11-24, D-252).
    let agreed = p.data.get("agreed").and_then(Value::as_str).unwrap_or("");
    if p.kind.is_new() {
        let found = if agreed.is_empty() {
            None
        } else {
            records::sync::try_find(conn, &RecordRef::parse(agreed)?, Some(&r.project))?
                .filter(|d| d.kind == Kind::Decision)
        };
        out.push(match found {
            Some(d) => Check { ok: true, text: "You agreed to it:".into(), link: Some((d.ref_id.clone(), d.url())) },
            None => Check { ok: false, text: "No decision of yours is linked to it".into(), link: None },
        });
    }
    Ok(out)
}

/// The owner asks for changes: their edits are kept, their note goes to the agent word for word,
/// and the draft waits for a new version.
/// `by` is the person who did it, here and below: the author of what it writes.
pub fn ask_changes(
    conn: &Connection,
    r: &Record,
    title: &str,
    body: &str,
    note: &str,
    by: &str,
) -> anyhow::Result<Record> {
    let note = note.trim();
    if note.is_empty() {
        bail!("say what should change");
    }
    let p = pending(r).context("there's no draft here")?;
    if p.state != "shown" {
        bail!("the draft isn't waiting for you");
    }
    let r = save_edits(conn, r, title, body, by)?;
    let r = set_pending_state(conn, &r, "draft", Some(note), by)?;
    let what = format!("The owner asked for changes to the draft {}: \"{note}\"", r.short_id());
    records::sync::event(conn, Some(r.project_id), Some(r.id), "contribution.changes", &what, by)?;
    Ok(r)
}

/// The owner drops the draft: nothing is sent; the agent hears it, with the owner's reason if any.
pub fn drop_draft(conn: &Connection, r: &Record, note: &str, by: &str) -> anyhow::Result<Record> {
    let p = pending(r).context("there's no draft here")?;
    if !matches!(p.state, "shown" | "draft") {
        bail!("the draft isn't waiting for you");
    }
    let new_record = p.kind.is_new();
    let note = note.trim();
    let r = if new_record {
        let (r, _) = records::sync::update(
            conn,
            r,
            by,
            Patch { state: Some("dropped".into()), quiet: true, ..Default::default() },
        )?;
        r
    } else {
        set_pending_state(conn, r, "dropped", (!note.is_empty()).then_some(note), by)?
    };
    let what = if note.is_empty() {
        format!("The owner dropped the draft {}; nothing was sent.", r.short_id())
    } else {
        format!("The owner dropped the draft {}; nothing was sent: \"{note}\"", r.short_id())
    };
    records::sync::event(conn, Some(r.project_id), Some(r.id), "contribution.dropped", &what, by)?;
    Ok(r)
}

/// Keeps the owner's edits of the title and text.
pub fn save_edits(conn: &Connection, r: &Record, title: &str, body: &str, by: &str) -> anyhow::Result<Record> {
    let p = pending(r).context("there's no draft here")?;
    check_text(body, p.kind != DraftType::Commits)?;
    if p.kind.is_new() {
        if title.trim().is_empty() || title.chars().count() > 256 {
            bail!("the title can't be empty (up to 256 characters)");
        }
        let (r, _) = records::sync::update(
            conn,
            r,
            by,
            Patch { title: Some(title.trim().into()), body: Some(body.into()), quiet: true, ..Default::default() },
        )?;
        Ok(r)
    } else {
        let mut reply = p.data.clone();
        if reply.get("body").and_then(Value::as_str) == Some(body) {
            return Ok(r.clone());
        }
        reply.insert("body".into(), body.into());
        let mut data = Map::new();
        data.insert("reply".into(), Value::Object(reply));
        let (r, _) = records::sync::update(conn, r, by, Patch { data, quiet: true, ..Default::default() })?;
        Ok(r)
    }
}

pub fn set_pending_state(
    conn: &Connection,
    r: &Record,
    state: &str,
    note: Option<&str>,
    by: &str,
) -> anyhow::Result<Record> {
    let p = pending(r).context("there's no draft here")?;
    if p.kind.is_new() {
        let mut data = Map::new();
        if let Some(n) = note {
            data.insert("note".into(), n.into());
        }
        let record_state = if state == "sending" { "approved" } else { state };
        let (r, _) = records::sync::update(
            conn,
            r,
            by,
            Patch { state: Some(record_state.into()), data, quiet: true, ..Default::default() },
        )?;
        Ok(r)
    } else {
        let mut reply = p.data.clone();
        reply.insert("state".into(), state.into());
        if let Some(n) = note {
            reply.insert("note".into(), n.into());
        }
        let mut data = Map::new();
        data.insert("reply".into(), Value::Object(reply));
        let (r, _) = records::sync::update(conn, r, by, Patch { data, quiet: true, ..Default::default() })?;
        Ok(r)
    }
}

/// Marks the draft as being sent, if it still waits for the owner. The state is checked in the
/// UPDATE itself, as in `actions::claim`: of two presses at once (a double tap, two tabs), each
/// read "shown", and only one finds it so when it writes. Before, both went on to post it (NEW-1).
/// A note that AgentFlow restarted during an earlier send goes with the claim.
pub fn claim(conn: &Connection, r: &Record) -> anyhow::Result<()> {
    let p = pending(r).context("there's no draft here")?;
    let now = crate::util::now_ms();
    let n = if p.kind.is_new() {
        conn.execute(
            "UPDATE records SET state = 'approved', data = json_remove(data, '$.interrupted_at'), updated_at = ?2
             WHERE id = ?1 AND state = 'shown'",
            rusqlite::params![r.id, now],
        )?
    } else {
        conn.execute(
            "UPDATE records
             SET data = json_remove(json_set(data, '$.reply.state', 'sending'), '$.reply.interrupted_at'), updated_at = ?2
             WHERE id = ?1 AND state = ?3 AND json_extract(data, '$.reply.state') = 'shown'",
            rusqlite::params![r.id, now, r.state],
        )?
    };
    if n == 0 {
        bail!("{SENDING_ALREADY}");
    }
    Ok(())
}

/// Drafts that were being sent when AgentFlow stopped go back to the owner (T-172). Whether GitHub
/// got them can't be told from here: the draft says so, and asks to look there before sending it
/// again. Buttons are recovered the same way (`actions::recover_interrupted`).
pub fn recover_interrupted(conn: &mut Connection) -> anyhow::Result<usize> {
    let tx = conn.transaction()?;
    let ids: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM records WHERE kind = 'contribution'
               AND (state = 'approved' OR json_extract(data, '$.reply.state') = 'sending')",
        )?;
        stmt.query_map([], |row| row.get(0))?.collect::<Result<_, _>>()?
    };
    let mut n = 0;
    for id in ids {
        let r = records::sync::get(&tx, id)?;
        let Some(p) = pending(&r).filter(|p| p.state == "sending") else { continue };
        let now = crate::util::now_ms();
        let mut data = Map::new();
        let state = if p.kind.is_new() {
            data.insert("interrupted_at".into(), now.into());
            Some("shown".to_owned())
        } else {
            let mut reply = p.data.clone();
            reply.insert("state".into(), "shown".into());
            reply.insert("interrupted_at".into(), now.into());
            data.insert("reply".into(), Value::Object(reply));
            None
        };
        records::sync::update(&tx, &r, "agentflow", Patch { state, data, quiet: true, ..Default::default() })?;
        let what = format!(
            "AgentFlow restarted while {} was being sent. It may be on GitHub already: look there before sending it again.",
            r.short_id()
        );
        records::sync::event(&tx, Some(r.project_id), Some(r.id), "contribution.failed", &what, "github")?;
        n += 1;
    }
    tx.commit()?;
    Ok(n)
}

pub fn finish_sent(conn: &Connection, r: &Record, url: &str, fork: Option<&str>, by: &str) -> anyhow::Result<Record> {
    let p = pending(r).context("there's no draft here")?;
    let kind = p.kind;
    let now = crate::util::now_ms();
    let (r, what) = if kind.is_new() {
        let number = number_of(url).context("no number in the URL")?;
        let mut data = Map::new();
        data.insert("number".into(), number.into());
        data.insert("url".into(), url.into());
        data.insert("sent_title".into(), r.title.clone().into());
        data.insert("sent_body".into(), r.body.clone().into());
        data.insert("sent_at".into(), now.into());
        data.insert("sent_by".into(), by.into());
        // The watcher starts from nothing new.
        for k in ["comments", "reviews", "review_comments"] {
            data.insert(k.into(), 0.into());
        }
        if let Some(f) = fork {
            data.insert("fork".into(), f.into());
        }
        let title = format!("{}#{number}: {}", r.str("repo"), r.title);
        let (r, _) = records::sync::update(
            conn,
            r,
            by,
            Patch { title: Some(title), state: Some("sent".into()), data, quiet: true, ..Default::default() },
        )?;
        let what = format!(
            "The owner sent {} {}: {url}",
            if kind == DraftType::Pr { "the PR" } else { "the issue" },
            r.short_id()
        );
        (r, what)
    } else {
        let mut reply = p.data.clone();
        reply.insert("state".into(), "sent".into());
        reply.insert("url".into(), url.into());
        reply.insert("sent_at".into(), now.into());
        let mut sent = r.data.get("replies_sent").and_then(Value::as_array).cloned().unwrap_or_default();
        sent.push(Value::Object(reply.clone()));
        let mut data = Map::new();
        data.insert("reply".into(), Value::Object(reply));
        data.insert("replies_sent".into(), Value::Array(sent));
        let (r, _) = records::sync::update(conn, r, by, Patch { data, quiet: true, ..Default::default() })?;
        let what = match kind {
            DraftType::Comment => format!("The owner posted the comment on {}: {url}", r.title),
            _ => format!("The owner pushed the new commits to {}: {}", r.title, r.str("url")),
        };
        (r, what)
    };
    records::sync::event(conn, Some(r.project_id), Some(r.id), "contribution.sent", &what, by)?;
    Ok(r)
}
