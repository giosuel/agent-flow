//! The rusqlite versions of approvals's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::auth::{self, Actor, TokenKind};
use crate::util::{hash_secret, new_secret, now_ms};
use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::*;

pub fn row(r: &rusqlite::Row) -> rusqlite::Result<Approval> {
    let args: String = r.get(3)?;
    Ok(Approval {
        id: r.get(0)?,
        code: r.get(1)?,
        action: r.get(2)?,
        args: serde_json::from_str(&args).unwrap_or(Value::Null),
        machine: r.get(4)?,
        requested_by: r.get(5)?,
        ip: r.get(6)?,
        state: r.get(7)?,
        error: r.get(8)?,
        created_at: r.get(9)?,
        expires_at: r.get(10)?,
        whose: String::new(),
    })
}

/// Looks up whose token a request revokes or replaces (revoked ones too: the page is shown
/// again after the decision).
pub fn with_whose(c: &Connection, mut a: Approval) -> anyhow::Result<Approval> {
    if !matches!(a.action.as_str(), "token_revoke" | "token_rotate") {
        return Ok(a);
    }
    let id = a.args.get("id").and_then(Value::as_i64).unwrap_or(0);
    let found: Option<(String, String, Option<String>)> = c
        .query_row(
            "SELECT t.kind, t.name, p.slug FROM tokens t LEFT JOIN projects p ON p.id = t.project_id WHERE t.id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    a.whose = match found {
        Some((kind, name, project)) => match (kind.as_str(), project) {
            ("project", Some(slug)) => format!("the project {slug}'s token"),
            ("device", _) => format!("the machine {name}'s token"),
            ("builder", _) => format!("the builder {name}'s token"),
            (kind, _) => format!("the {kind} token \"{name}\""),
        },
        None => String::new(),
    };
    Ok(a)
}

/// Requests past their time are expired, and results nobody fetched are dropped.
pub fn expire(c: &Connection) -> anyhow::Result<()> {
    let now = now_ms();
    c.execute("UPDATE approvals SET state = 'expired' WHERE state = 'pending' AND expires_at <= ?1", [now])?;
    // A result waits 10 minutes from the owner's decision for flow to fetch it, then goes.
    c.execute(
        "UPDATE approvals SET result = NULL WHERE result IS NOT NULL AND coalesce(decided_at, expires_at) + ?2 <= ?1",
        params![now, MINUTES * 60_000],
    )?;
    // Nothing else removes them, and anyone may ask to connect.
    c.execute(
        "DELETE FROM approvals WHERE state != 'pending' AND coalesce(decided_at, expires_at) + ?2 <= ?1",
        params![now, KEEP_MS],
    )?;
    Ok(())
}

pub fn by_code(c: &Connection, code: &str) -> anyhow::Result<Option<Approval>> {
    expire(c)?;
    let code = code.trim().to_uppercase();
    let found = c.query_row(&format!("SELECT {COLUMNS} FROM approvals WHERE code = ?1"), [code], row).optional()?;
    found.map(|a| with_whose(c, a)).transpose()
}

/// The requests waiting now, newest first (the owner's list).
pub fn pending(c: &Connection) -> anyhow::Result<Vec<Approval>> {
    expire(c)?;
    let mut st =
        c.prepare(&format!("SELECT {COLUMNS} FROM approvals WHERE state = 'pending' ORDER BY created_at DESC"))?;
    let all = st.query_map([], row)?.collect::<Result<Vec<_>, _>>()?;
    all.into_iter().map(|a| with_whose(c, a)).collect()
}

/// A person's answer, kept with who gave it. Only a pending request can be decided; the caller
/// then does it (see [`execute`]) and records the outcome with [`finish`].
pub fn decide(c: &Connection, code: &str, approve: bool, by: Option<i64>) -> anyhow::Result<Approval> {
    let a = by_code(c, code)?.context("no such request")?;
    if a.state != "pending" {
        bail!("this request is {} already", a.state);
    }
    let state = if approve { "approved" } else { "denied" };
    // One decision: a second press (a double click) finds it decided and does nothing.
    let n = c.execute(
        "UPDATE approvals SET state = ?1, decided_at = ?2, decided_by = ?4 WHERE id = ?3 AND state = 'pending'",
        params![state, now_ms(), a.id, by],
    )?;
    if n != 1 {
        bail!("this request was decided a moment ago");
    }
    Ok(Approval { state: state.into(), ..a })
}

/// Records what came of an approved request: its result for the poller, or why it failed.
pub fn finish(c: &Connection, id: i64, outcome: &anyhow::Result<Value>) -> anyhow::Result<()> {
    match outcome {
        Ok(v) => c.execute("UPDATE approvals SET result = ?1 WHERE id = ?2", params![v.to_string(), id])?,
        Err(e) => {
            c.execute("UPDATE approvals SET state = 'failed', error = ?1 WHERE id = ?2", params![format!("{e:#}"), id])?
        }
    };
    Ok(())
}

/// What flow sees when it polls: the state, and once approved, the result (handed out once).
pub fn poll(c: &Connection, secret: &str) -> anyhow::Result<Option<Value>> {
    expire(c)?;
    type Polled = (i64, String, Option<String>, Option<String>, Option<i64>);
    let found: Option<Polled> = c
        .query_row(
            "SELECT id, state, result, error, fetched_at FROM approvals WHERE poll_hash = ?1",
            [hash_secret(secret)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((id, state, result, error, fetched)) = found else { return Ok(None) };
    match (state.as_str(), result) {
        ("approved", Some(result)) => {
            c.execute(
                "UPDATE approvals SET state = 'done', result = NULL, fetched_at = ?1 WHERE id = ?2",
                params![now_ms(), id],
            )?;
            let result: Value = serde_json::from_str(&result).unwrap_or(Value::Null);
            Ok(Some(json!({"state": "approved", "result": result})))
        }
        // Approved, and the server is still doing it: flow keeps waiting.
        ("approved", None) => Ok(Some(json!({"state": "pending"}))),
        ("done", _) if fetched.is_some() => Ok(Some(json!({"state": "done"}))),
        (state, _) => Ok(Some(json!({"state": state, "error": error}))),
    }
}
