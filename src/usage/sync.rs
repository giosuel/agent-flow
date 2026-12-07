//! The rusqlite versions of usage's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::util::expand_home;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read as _, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::*;

pub fn tokens_row(r: &rusqlite::Row, from: usize) -> rusqlite::Result<Tokens> {
    let model: String = r.get(from)?;
    let fast: bool = r.get(from + 1)?;
    let calls: i64 = r.get(from + 2)?;
    let cache_write: i64 = r.get(from + 4)?;
    let sums = crate::prices::Tokens {
        input: r.get(from + 3)?,
        output: r.get(from + 5)?,
        cache_read: r.get(from + 6)?,
        cache_write,
        cache_write_1h: r.get(from + 7)?,
    };
    let cost = crate::prices::cost(&model, &sums, fast);
    Ok(Tokens {
        calls,
        input: sums.input,
        cache_write,
        output: sums.output,
        cache_read: sums.cache_read,
        cost_micro: cost.map_or(0, |d| (d * 1e6).round() as i64),
        unpriced: if cost.is_some() { 0 } else { calls },
    })
}

/// The projects' checkouts, for [`Checkouts::project`].
pub(crate) fn checkouts(conn: &Connection) -> anyhow::Result<Checkouts> {
    Ok(Checkouts(
        crate::projects::sync::list(conn)?
            .into_iter()
            .filter(|p| !p.checkout.trim().is_empty())
            .map(|p| (expand_home(p.checkout.trim()), folder_for(&p.checkout), p.id))
            .collect(),
    ))
}

/// When the project's agent touched (created, changed, noted) which task, oldest first.
pub fn task_touches(conn: &Connection, project_id: i64) -> anyhow::Result<Vec<(i64, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT e.at, e.record_id FROM events e JOIN records r ON r.id = e.record_id
         JOIN projects p ON p.id = e.project_id
         WHERE e.project_id = ?1 AND r.kind = 'task' AND e.actor = p.slug
         ORDER BY e.at, e.seq",
    )?;
    let rows = stmt.query_map([project_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Where the last round stopped in this file, and (for a subagent) the time of its first own call.
pub fn file_state(conn: &Connection, path: &Path) -> anyhow::Result<(u64, Option<i64>)> {
    Ok(conn
        .query_row("SELECT offset, first_at FROM usage_files WHERE path = ?1", [path.to_string_lossy()], |r| {
            Ok((r.get::<_, i64>(0)? as u64, r.get(1)?))
        })
        .optional()?
        .unwrap_or((0, None)))
}

/// Fills in what [`splits`] found for calls of `project_id` that don't have it yet; returns how
/// many it filled.
pub fn fill_split(conn: &mut Connection, project_id: i64, calls: &[(String, i64, bool)]) -> anyhow::Result<usize> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut n = 0;
    {
        let mut stmt = tx.prepare(
            "UPDATE usage SET cache_write_1h = min(max(?2, 0), cache_write), fast = ?3
             WHERE message_id = ?1 AND project_id = ?4 AND cache_write_1h IS NULL",
        )?;
        for (id, w1, fast) in calls {
            n += stmt.execute(params![id, w1, fast, project_id])?;
        }
    }
    tx.commit()?;
    Ok(n)
}

/// Stores what was read and moves the file's offset; returns how many calls were new.
pub fn store(conn: &mut Connection, read: &Read) -> anyhow::Result<usize> {
    store_as(conn, read, None)
}

/// Like [`store`]; `project` given, everything read counts for that project (an upload from
/// `flow sync`, whose folders the server can't see).
pub fn store_as(conn: &mut Connection, read: &Read, project: Option<i64>) -> anyhow::Result<usize> {
    let checkouts = checkouts(conn)?;
    let mut touches: HashMap<i64, Vec<(i64, i64)>> = HashMap::new();
    // The write lock at once: a transaction that starts reading and writes later fails outright
    // ("database is locked", SQLITE_BUSY_SNAPSHOT) when another write lands in between, which
    // busy_timeout can't wait out; flow sync --all next to agents' hooks did (2026-11-17).
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut calls = 0;
    let mut first_at = read.first_at;
    for c in &read.calls {
        let project_id = project.or_else(|| checkouts.project(&c.cwd, &read.folder));
        // A subagent works for the task its session was on when it started: when it made its
        // first call of its own. Its transcript opens with copies of its parent's calls, which
        // carry the parent's older times.
        if read.subagent && first_at.is_none() {
            let repeated: bool =
                tx.query_row("SELECT EXISTS (SELECT 1 FROM usage WHERE message_id = ?1)", [&c.id], |r| r.get(0))?;
            if !repeated {
                first_at = Some(c.at);
            }
        }
        let when = if read.subagent { first_at.unwrap_or(c.at) } else { c.at };
        let task = match project_id {
            Some(p) => {
                if let std::collections::hash_map::Entry::Vacant(e) = touches.entry(p) {
                    e.insert(task_touches(&tx, p)?);
                }
                task_at(&touches[&p], when)
            }
            None => None,
        };
        calls += tx.execute(
            "INSERT OR IGNORE INTO usage (message_id, at, folder, cwd, session, subagent, model, project_id, task_id,
                                          input, output, cache_write, cache_read, cache_write_1h, fast)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                c.id,
                c.at,
                read.folder,
                c.cwd,
                c.session,
                read.subagent,
                c.model,
                project_id,
                task,
                c.usage.input_tokens,
                c.usage.output_tokens,
                c.usage.cache_creation_input_tokens,
                c.usage.cache_read_input_tokens,
                c.usage.write_1h(),
                c.usage.fast()
            ],
        )?;
    }
    if !read.log.is_empty() {
        let cwd = if read.cwd.is_empty() {
            read.calls.first().map(|c| c.cwd.as_str()).unwrap_or("")
        } else {
            read.cwd.as_str()
        };
        let project_id = project.or_else(|| checkouts.project(cwd, &read.folder));
        crate::sessionlog::sync::store(&tx, &read.log, &read.session, &read.folder, cwd, project_id)?;
    }
    for r in &read.remotes {
        tx.execute(
            "INSERT INTO remote_sessions (session, url, at, folder, cwd) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (session, url) DO UPDATE SET at = max(at, excluded.at)",
            params![r.session, r.url, r.at, read.folder, r.cwd],
        )?;
    }
    tx.execute(
        "INSERT INTO usage_files (path, offset, first_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (path) DO UPDATE SET offset = excluded.offset, first_at = coalesce(first_at, excluded.first_at)",
        params![read.path, read.offset as i64, first_at],
    )?;
    tx.commit()?;
    Ok(calls)
}

/// The newest link to a session of the project's agent, and when it was announced: the session
/// worked in the project's checkout (the deepest one, for nested checkouts), or its transcripts are
/// in the checkout's folder.
pub fn session_link(conn: &Connection, project_id: i64) -> anyhow::Result<Option<(String, i64)>> {
    let checkouts = checkouts(conn)?;
    let Some((dir, folder, _)) = checkouts.0.iter().find(|(_, _, id)| *id == project_id) else {
        return Ok(None);
    };
    let dir = dir.to_string_lossy().to_string();
    let mut stmt = conn.prepare(
        "SELECT url, at, cwd, folder FROM remote_sessions
         WHERE cwd = ?1 OR substr(cwd, 1, length(?1) + 1) = ?1 || '/' OR folder = ?2
         ORDER BY at DESC LIMIT 50",
    )?;
    let rows = stmt.query_map(params![dir, folder], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
    })?;
    for row in rows {
        let (url, at, cwd, folder) = row?;
        if checkouts.project(&cwd, &folder) == Some(project_id) && is_session_url(&url) {
            return Ok(Some((url, at)));
        }
    }
    Ok(None)
}

/// Calls without a project get one when they can: a checkout set since they were read, or the
/// project the rest of their session works for (one agent per project, so a session is one
/// project's, even the part spent in a directory of an older name).
pub fn assign_projects(conn: &Connection) -> anyhow::Result<()> {
    // Deepest checkouts first, as for new calls, so a nested checkout keeps its own calls.
    let mut checkouts = checkouts(conn)?.0;
    checkouts.sort_by_key(|(dir, _, _)| std::cmp::Reverse(dir.as_os_str().len()));
    for (dir, folder, id) in checkouts {
        let dir = dir.to_string_lossy().to_string();
        conn.execute(
            "UPDATE usage SET project_id = ?1 WHERE project_id IS NULL
               AND (cwd = ?2 OR substr(cwd, 1, length(?2) + 1) = ?2 || '/' OR (cwd = '' AND folder = ?3))",
            params![id, dir, folder],
        )?;
    }
    // Sessions with calls both with and without a project: one grouped read, then an indexed
    // update per session (a correlated UPDATE over every row took seconds, holding the lock).
    let mut stmt = conn.prepare(
        "SELECT session, project_id, count(*) FROM usage
         WHERE project_id IS NOT NULL
           AND session IN (SELECT DISTINCT session FROM usage WHERE project_id IS NULL AND session != '')
         GROUP BY session, project_id",
    )?;
    let mut best: HashMap<String, (i64, i64)> = HashMap::new();
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))? {
        let (session, project, n) = row?;
        let e = best.entry(session).or_insert((project, 0));
        if n > e.1 {
            *e = (project, n);
        }
    }
    for (session, (project, _)) in best {
        conn.execute(
            "UPDATE usage SET project_id = ?1 WHERE session = ?2 AND project_id IS NULL",
            params![project, session],
        )?;
    }
    Ok(())
}

/// Everything at once, holding the connection (tests; the server reads files outside the lock).
#[cfg(test)]
pub fn ingest(conn: &mut Connection, root: &Path) -> anyhow::Result<Stats> {
    let mut stats = Stats::default();
    for path in transcripts(root) {
        let (offset, first_at) = file_state(conn, &path)?;
        if let Some(read) = read_new(root, &path, offset, first_at)? {
            let n = store(conn, &read)?;
            if n > 0 {
                stats.files += 1;
                stats.calls += n;
            }
        }
    }
    assign_projects(conn)?;
    Ok(stats)
}

/// Totals per (bucket, project) for the buckets between consecutive `bounds` (the owner's local
/// hours or days, see [`crate::tz`]). Project None is everything not in a project.
pub fn buckets(conn: &Connection, bounds: &[i64]) -> anyhow::Result<Vec<(usize, Option<i64>, Tokens)>> {
    let (Some(&from), Some(&to)) = (bounds.first(), bounds.last()) else { return Ok(Vec::new()) };
    let mut stmt = conn.prepare(&format!(
        "SELECT (at - ?1) / ?3, project_id, {SUMS} FROM usage WHERE at >= ?1 AND at < ?2 GROUP BY 1, 2, {BY_PRICE}"
    ))?;
    let rows = stmt.query_map(params![from, to, QUARTER], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?, tokens_row(r, 2)?))
    })?;
    let mut by: std::collections::BTreeMap<(usize, Option<i64>), Tokens> = Default::default();
    for row in rows {
        let (q, project, t) = row?;
        if let Some(i) = crate::tz::bucket(bounds, from + q * QUARTER) {
            by.entry((i, project)).or_default().add(&t);
        }
    }
    Ok(by.into_iter().map(|((i, p), t)| (i, p, t)).collect())
}

/// One row per project (None: outside any project) for the window, with its session count.
pub fn per_project(conn: &Connection, from: i64, to: i64) -> anyhow::Result<Vec<(Option<i64>, i64, Tokens)>> {
    let mut stmt = conn
        .prepare(&format!("SELECT project_id, {SUMS} FROM usage WHERE at >= ?1 AND at < ?2 GROUP BY 1, {BY_PRICE}"))?;
    let rows = stmt.query_map(params![from, to], |r| Ok((r.get::<_, Option<i64>>(0)?, tokens_row(r, 1)?)))?;
    let mut by: std::collections::BTreeMap<Option<i64>, Tokens> = Default::default();
    for row in rows {
        let (project, t) = row?;
        by.entry(project).or_default().add(&t);
    }
    let mut stmt =
        conn.prepare("SELECT project_id, count(DISTINCT session) FROM usage WHERE at >= ?1 AND at < ?2 GROUP BY 1")?;
    let sessions: std::collections::HashMap<Option<i64>, i64> =
        stmt.query_map(params![from, to], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    Ok(by.into_iter().map(|(p, t)| (p, sessions.get(&p).copied().unwrap_or(0), t)).collect())
}

pub fn per_task(conn: &Connection, from: i64, to: i64) -> anyhow::Result<Vec<TaskUsage>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT task_id, project_id, subagent, min(at), max(at), {SUMS} FROM usage
         WHERE at >= ?1 AND at < ?2 AND project_id IS NOT NULL GROUP BY 1, 2, 3, {BY_PRICE}"
    ))?;
    type Row = (Option<i64>, Option<i64>, bool, i64, i64, Tokens);
    let rows: Vec<Row> = stmt
        .query_map(params![from, to], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, tokens_row(r, 5)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut by: Vec<TaskUsage> = Vec::new();
    for (task, project, sub, first, last, t) in rows {
        let i = match by.iter().position(|x| x.task_id == task && x.project_id == project) {
            Some(i) => i,
            None => {
                by.push(TaskUsage {
                    task_id: task,
                    project_id: project,
                    main: Tokens::default(),
                    subagents: Tokens::default(),
                    first_at: first,
                    last_at: last,
                });
                by.len() - 1
            }
        };
        let e = &mut by[i];
        if sub {
            e.subagents.add(&t)
        } else {
            e.main.add(&t)
        }
        e.first_at = e.first_at.min(first);
        e.last_at = e.last_at.max(last);
    }
    by.sort_by_key(|t| std::cmp::Reverse(t.total().new_tokens()));
    Ok(by)
}

/// A project's new tokens per bucket of `bounds` (the agent card's strip of local days).
pub fn project_days(conn: &Connection, project_id: i64, bounds: &[i64]) -> anyhow::Result<Vec<i64>> {
    let (Some(&from), Some(&to)) = (bounds.first(), bounds.last()) else { return Ok(Vec::new()) };
    let mut out = vec![0; bounds.len() - 1];
    let mut stmt = conn.prepare(
        "SELECT (at - ?2) / ?4, sum(input + cache_write + output) FROM usage
         WHERE project_id = ?1 AND at >= ?2 AND at < ?3 GROUP BY 1",
    )?;
    for row in
        stmt.query_map(params![project_id, from, to, QUARTER], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
    {
        let (q, n) = row?;
        if let Some(i) = crate::tz::bucket(bounds, from + q * QUARTER) {
            out[i] += n;
        }
    }
    Ok(out)
}
