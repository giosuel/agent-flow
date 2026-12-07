//! The rusqlite versions of sessionlog's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

use super::*;

/// A title that can name a session: one with a letter or a digit. A stray `/rename \` gave
/// Imaginarium's session the name "\" (the owner, 2026-11-18: "who is '/'?"); such titles are
/// left out, and the name before stays.
/// Tags the notes subagents uploaded (D-229): a note of the same project, with the same file name,
/// made within ten minutes after a subagent's `flow note` call, gets `data.subagent` (its id, type,
/// description and model). Called when a call comes in and when a note does; either may come first.
pub fn tag_subagent_notes(conn: &Connection) -> anyhow::Result<usize> {
    let calls: Vec<(String, i64, String, Option<i64>)> = conn
        .prepare("SELECT agent_id, at, filename, project_id FROM subagent_note_calls WHERE done = 0")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let mut n = 0;
    for (agent, at, file, project) in calls {
        let note: Option<i64> = conn
            .query_row(
                "SELECT id FROM records WHERE kind = 'note' AND json_extract(data, '$.filename') = ?1
                   AND json_extract(data, '$.subagent') IS NULL AND created_at BETWEEN ?2 - 60000 AND ?2 + 600000
                   AND (?3 IS NULL OR project_id = ?3)
                 ORDER BY abs(created_at - ?2) LIMIT 1",
                params![file, at, project],
                |r| r.get(0),
            )
            .optional()?;
        let Some(note) = note else {
            // Given up on after a day: the upload failed or went elsewhere.
            if crate::util::now_ms() - at > 86_400_000 {
                conn.execute(
                    "UPDATE subagent_note_calls SET done = 1 WHERE agent_id = ?1 AND at = ?2 AND filename = ?3",
                    params![agent, at, file],
                )?;
            }
            continue;
        };
        let who: Option<(String, String, String)> = conn
            .query_row(
                "SELECT agent_type, description, model FROM subagent_threads WHERE agent_id = ?1",
                [&agent],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (kind, description, model) = who.unwrap_or_default();
        let tag = serde_json::json!({"id": agent, "type": kind, "description": description, "model": model});
        conn.execute(
            "UPDATE records SET data = json_set(data, '$.subagent', json(?1)) WHERE id = ?2",
            params![tag.to_string(), note],
        )?;
        conn.execute(
            "UPDATE subagent_note_calls SET done = 1 WHERE agent_id = ?1 AND at = ?2 AND filename = ?3",
            params![agent, at, file],
        )?;
        n += 1;
    }
    Ok(n)
}

/// Fills in the model of subagent runs from before it was read (D-228: "can we do this
/// retroactively as well?"): from the usage records of its session in the run's time, only where
/// that's exactly one model.
pub fn backfill_models(conn: &Connection) -> anyhow::Result<usize> {
    let runs: Vec<(String, String, i64, i64)> = conn
        .prepare("SELECT agent_id, session, started_at, last_at FROM subagent_threads WHERE model = ''")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let mut n = 0;
    for (agent, session, from, to) in runs {
        let models: Vec<String> = conn
            .prepare(
                "SELECT DISTINCT model FROM usage WHERE session = ?1 AND subagent = 1 AND at BETWEEN ?2 - 60000 AND ?3 + 60000
                   AND model LIKE 'claude%'",
            )?
            .query_map(params![session, from, to], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        if let [m] = models.as_slice() {
            n += conn.execute("UPDATE subagent_threads SET model = ?1 WHERE agent_id = ?2", params![m, agent])?;
        }
    }
    Ok(n)
}

/// A session's model, from its newest call of its own (not a subagent's).
pub fn session_model(conn: &Connection, session: &str) -> anyhow::Result<String> {
    Ok(conn
        .query_row(
            "SELECT model FROM usage WHERE session = ?1 AND subagent = 0 AND model LIKE 'claude%' ORDER BY at DESC LIMIT 1",
            [session],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_default())
}

/// Repairs sessions named by such a title before it was left out: each gets back the name its own
/// transcript used most (else its project's or its folder's), and its conversations join that
/// name's (a message seen from both sides is kept once). Runs at start; does nothing once clean.
pub fn repair_names(conn: &Connection) -> anyhow::Result<usize> {
    let bad: Vec<(String, String, String)> = {
        let mut st = conn.prepare("SELECT session, name, folder FROM session_names")?;
        let rows =
            st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
        rows.collect::<Result<Vec<_>, _>>()?.into_iter().filter(|(_, n, _)| !is_name(n)).collect()
    };
    let mut fixed = 0;
    for (session, bad_name, folder) in bad {
        // The name in most of this session's own messages, from before the stray title.
        let mut st = conn.prepare(
            "SELECT name, count(*) AS n FROM (SELECT from_name AS name FROM session_messages WHERE session = ?1
               UNION ALL SELECT to_name FROM session_messages WHERE session = ?1)
             WHERE name != ?2 GROUP BY name ORDER BY n DESC",
        )?;
        let names: Vec<String> = st
            .query_map(params![session, bad_name], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|n| is_name(n))
            .collect();
        let project: Option<String> = conn
            .query_row(
                "SELECT p.name FROM session_messages m JOIN projects p ON p.id = m.project_id WHERE m.session = ?1 LIMIT 1",
                [&session],
                |r| r.get(0),
            )
            .ok();
        // Its own name among them: the one its project has, else the most used that no other
        // session goes by (the others are the sessions it talked to).
        let others: Vec<String> = {
            let mut st = conn.prepare("SELECT name FROM session_names WHERE session != ?1")?;
            let rows = st.query_map([&session], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            rows.iter().map(|n| norm(n)).collect()
        };
        let own = project
            .as_ref()
            .and_then(|p| names.iter().find(|n| norm(n) == norm(p)))
            .or_else(|| names.iter().find(|n| !others.contains(&norm(n))));
        let good =
            own.cloned().or(project).unwrap_or_else(|| folder.rsplit('-').next().unwrap_or("session").to_owned());
        conn.execute("UPDATE session_names SET name = ?1 WHERE session = ?2", params![good, session])?;
        // Its messages under the stray name: renamed, re-keyed, and moved to the right pair.
        let mut st = conn.prepare(
            "SELECT id, thread, from_name, to_name, body FROM session_messages WHERE from_name = ?1 OR to_name = ?1",
        )?;
        let rows: Vec<(i64, String, String, String, String)> = st
            .query_map([&bad_name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
            .collect::<Result<_, _>>()?;
        for (id, thread, from, to, body) in rows {
            let from = if from == bad_name { good.clone() } else { from };
            let to = if to == bad_name { good.clone() } else { to };
            let thread = if thread.starts_with("pair:") {
                let mut pair = [norm(&from), norm(&to)];
                pair.sort();
                format!("pair:{}|{}", pair[0], pair[1])
            } else {
                thread
            };
            let k = key(&[&thread, &norm(&from), body.trim()]);
            // Seen from the other side already: keep that one.
            let dup: bool = conn.query_row(
                "SELECT count(*) FROM session_messages WHERE key = ?1 AND id != ?2",
                params![k, id],
                |r| r.get::<_, i64>(0),
            )? > 0;
            if dup {
                conn.execute("DELETE FROM session_messages WHERE id = ?1", [id])?;
            } else {
                conn.execute(
                    "UPDATE session_messages SET key = ?1, thread = ?2, from_name = ?3, to_name = ?4 WHERE id = ?5",
                    params![k, thread, from, to, id],
                )?;
            }
        }
        conn.execute("UPDATE session_addresses SET name = ?1 WHERE name = ?2", params![good, bad_name])?;
        fixed += 1;
    }
    Ok(fixed)
}

/// Stores what a transcript's new lines held. `session` and `folder` are the transcript's;
/// `cwd` its working directory; `project_id` the project it belongs to.
pub fn store(
    conn: &Connection,
    found: &Found,
    session: &str,
    folder: &str,
    cwd: &str,
    project_id: Option<i64>,
) -> anyhow::Result<usize> {
    let now = crate::util::now_ms();
    if let Some(t) = &found.title
        && !session.is_empty()
        && is_name(t)
    {
        conn.execute(
            "INSERT INTO session_names (session, name, folder, at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (session) DO UPDATE SET name = excluded.name, at = excluded.at",
            params![session, t, folder, now],
        )?;
    }
    for (addr, name) in &found.addresses {
        conn.execute(
            "INSERT INTO session_addresses (address, name, at) VALUES (?1, ?2, ?3)
             ON CONFLICT (address) DO UPDATE SET name = excluded.name, at = excluded.at",
            params![addr, name, now],
        )?;
    }
    if let Some(s) = &found.subagent {
        let at = found.first_at.unwrap_or(now);
        conn.execute(
            "INSERT INTO subagent_threads (agent_id, session, folder, cwd, description, agent_type, project_id, started_at, last_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
             ON CONFLICT (agent_id) DO UPDATE SET
               description = CASE WHEN excluded.description != '' THEN excluded.description ELSE description END,
               agent_type = CASE WHEN excluded.agent_type != '' THEN excluded.agent_type ELSE agent_type END,
               project_id = coalesce(project_id, excluded.project_id), started_at = min(started_at, excluded.started_at)",
            params![s.id, s.parent_session, folder, cwd, s.description, s.agent_type, project_id, at],
        )?;
        if let Some(m) = &found.model {
            conn.execute(
                "UPDATE subagent_threads SET model = ?1 WHERE agent_id = ?2 AND model = ''",
                params![m, s.id],
            )?;
        }
        for (at, file) in &found.note_calls {
            conn.execute(
                "INSERT OR IGNORE INTO subagent_note_calls (agent_id, at, filename, project_id) VALUES (?1, ?2, ?3, ?4)",
                params![s.id, at, file, project_id],
            )?;
        }
        if !found.note_calls.is_empty() {
            tag_subagent_notes(conn)?;
        }
    }
    // This session's name: its own title, or (for a subagent) its parent's; else its folder's last
    // part, as Claude Code names untitled sessions.
    let own_session = found.subagent.as_ref().map(|s| s.parent_session.as_str()).unwrap_or(session);
    let me: String = conn
        .query_row("SELECT name FROM session_names WHERE session = ?1", [own_session], |r| r.get(0))
        .unwrap_or_else(|_| {
            Path::new(cwd).file_name().and_then(|f| f.to_str()).map(str::to_owned).unwrap_or_else(|| folder.to_owned())
        });
    let name_of = |w: &Who| -> String {
        match w {
            Who::Me => me.clone(),
            Who::Named(n) => n.clone(),
            Who::Address(a) => conn
                .query_row("SELECT name FROM session_addresses WHERE address = ?1", [a], |r| r.get(0))
                .unwrap_or_else(|_| a.clone()),
            Who::Subagent(id) => format!("subagent {id}"),
            Who::Parent => me.clone(),
        }
    };
    let mut n = 0;
    for m in &found.msgs {
        // In a subagent's transcript, "me" is the subagent and its parent is the session.
        let (thread, from, to) = match (&found.subagent, &m.to, &m.from) {
            (Some(s), _, _) => {
                let sub_name = if s.description.is_empty() { "subagent".to_owned() } else { s.description.clone() };
                let (f, t) = if m.from == Who::Parent { (me.clone(), sub_name) } else { (sub_name, me.clone()) };
                (format!("sub:{}", s.id), f, t)
            }
            (None, Who::Subagent(id), _) => (format!("sub:{id}"), me.clone(), "subagent".to_owned()),
            (None, _, _) => {
                let (f, t) = (name_of(&m.from), name_of(&m.to));
                let mut pair = [norm(&f), norm(&t)];
                pair.sort();
                (format!("pair:{}|{}", pair[0], pair[1]), f, t)
            }
        };
        let k = key(&[&thread, &norm(&from), m.body.trim()]);
        let added = conn.execute(
            "INSERT OR IGNORE INTO session_messages (key, at, thread, from_name, to_name, body, folder, cwd, session, project_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![k, m.at, thread, from, to, m.body, folder, cwd, own_session, project_id],
        )?;
        n += added;
        // In the Log too, under Conversations (the owner, 2026-11-17), once.
        if added == 1 {
            let project: Option<String> = project_id
                .and_then(|id| conn.query_row("SELECT slug FROM projects WHERE id = ?1", [id], |r| r.get(0)).ok());
            let kind = if thread.starts_with("sub:") { "subagent" } else { "message" };
            conn.execute(
                "INSERT INTO log (at, actor_kind, actor, project, via, action, summary, target, severity)
                 VALUES (?1, 'session', ?2, ?3, 'session', ?4, ?5, ?6, 'info')",
                params![
                    m.at,
                    crate::activity::clip(&from, 80),
                    project,
                    kind,
                    crate::activity::clip(&format!("{from} → {to}: {}", m.body.trim()), 300),
                    thread
                ],
            )?;
        }
        if let Some(id) = thread.strip_prefix("sub:") {
            conn.execute(
                "UPDATE subagent_threads SET last_at = max(last_at, ?1) WHERE agent_id = ?2",
                params![m.at, id],
            )?;
        }
    }
    Ok(n)
}

/// Conversations between sessions, newest first.
pub fn session_threads(conn: &Connection, limit: i64) -> anyhow::Result<Vec<Thread>> {
    let mut stmt = conn.prepare(
        "SELECT thread, count(*), max(at), max(project_id) FROM session_messages WHERE thread LIKE 'pair:%'
         GROUP BY thread ORDER BY max(at) DESC LIMIT ?1",
    )?;
    let rows: Vec<(String, i64, i64, Option<i64>)> =
        stmt.query_map([limit], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for (key, count, last_at, project_id) in rows {
        // The names as last written, one per side.
        let (a, b) = key.trim_start_matches("pair:").split_once('|').unwrap_or(("", ""));
        let shown = |n: &str| -> String {
            conn.query_row(
                "SELECT name FROM (SELECT from_name AS name, at FROM session_messages WHERE thread = ?1
                   UNION ALL SELECT to_name, at FROM session_messages WHERE thread = ?1)
                 ORDER BY at DESC",
                [&key],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .filter(|x| norm(x) == n)
            .or_else(|| {
                let mut st = conn
                    .prepare(
                        "SELECT from_name FROM session_messages WHERE thread = ?1 UNION SELECT to_name FROM session_messages WHERE thread = ?1",
                    )
                    .ok()?;
                let names: Vec<String> = st.query_map([&key], |r| r.get(0)).ok()?.filter_map(Result::ok).collect();
                names.into_iter().find(|x| norm(x) == n)
            })
            .unwrap_or_else(|| n.to_owned())
        };
        let (mut na, mut nb) = (shown(a), shown(b));
        // The side that wrote first comes first: the row names the initiator first and tags only
        // its model (the owner, 2026-11-19: "maybe it would be better if we only mention the initiator").
        let first: Option<String> = conn
            .query_row("SELECT from_name FROM session_messages WHERE thread = ?1 ORDER BY at LIMIT 1", [&key], |r| {
                r.get(0)
            })
            .optional()?;
        if first.is_some_and(|f| norm(&f) == norm(&nb) && norm(&f) != norm(&na)) {
            std::mem::swap(&mut na, &mut nb);
        }
        // Each side's model: the newest of the session with that name (D-228).
        let model_of = |name: &str| -> anyhow::Result<String> {
            let session: Option<String> = conn
                .query_row("SELECT session FROM session_names WHERE name = ?1 ORDER BY at DESC LIMIT 1", [name], |r| {
                    r.get(0)
                })
                .optional()?;
            Ok(match session {
                Some(s) => session_model(conn, &s)?,
                None => String::new(),
            })
        };
        let models = vec![model_of(&na)?, model_of(&nb)?];
        let parties = vec![self::shown(&na), self::shown(&nb)];
        out.push(Thread {
            models,
            title: format!("{} ↔ {}", parties[0], parties[1]),
            key,
            sub: String::new(),
            project_id,
            count,
            last_at,
            is_subagent: false,
            parties,
            agent_type: String::new(),
        });
    }
    Ok(out)
}

/// Subagents with what they were told and reported, newest first; of one project when given.
pub fn subagent_threads(conn: &Connection, project_id: Option<i64>, limit: i64) -> anyhow::Result<Vec<Thread>> {
    let mut stmt = conn.prepare(
        "SELECT s.agent_id, s.description, s.agent_type, s.session, s.folder, s.cwd, s.project_id, s.last_at,
                (SELECT count(*) FROM session_messages m WHERE m.thread = 'sub:' || s.agent_id), s.model
         FROM subagent_threads s
         WHERE (?1 IS NULL OR s.project_id = ?1)
           AND EXISTS (SELECT 1 FROM session_messages m WHERE m.thread = 'sub:' || s.agent_id)
         ORDER BY s.last_at DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![project_id, limit], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, Option<i64>>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, i64>(8)?,
            r.get::<_, String>(9)?,
        ))
    })?;
    let mut out = Vec::new();
    let mut session_models: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for row in rows {
        let (id, description, agent_type, session, folder, cwd, project_id, last_at, count, model) = row?;
        let parent_model = match session_models.get(&session) {
            Some(m) => m.clone(),
            None => {
                let m = session_model(conn, &session)?;
                session_models.insert(session.clone(), m.clone());
                m
            }
        };
        let session_name: String = conn
            .query_row("SELECT name FROM session_names WHERE session = ?1", [&session], |r| r.get(0))
            .unwrap_or_else(|_| {
                Path::new(&cwd).file_name().and_then(|f| f.to_str()).map(str::to_owned).unwrap_or(folder)
            });
        out.push(Thread {
            key: format!("sub:{id}"),
            title: if description.is_empty() { "Subagent".into() } else { description },
            parties: vec![self::shown(&session_name)],
            models: vec![parent_model, model],
            agent_type: agent_type.clone(),
            sub: [agent_type, format!("for {session_name}")]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · "),
            project_id,
            count,
            last_at,
            is_subagent: true,
        });
    }
    Ok(out)
}

/// The threads with a message that matches every term, and when the newest such message was: a
/// term is a word in the text, or `from:name` / `to:name` (any case, part of the name).
pub fn search(conn: &Connection, terms: &[(String, String)]) -> anyhow::Result<std::collections::HashMap<String, i64>> {
    let mut sql = String::from("SELECT thread, max(at) FROM session_messages WHERE 1");
    let mut args: Vec<String> = Vec::new();
    for (k, v) in terms {
        let col = match k.as_str() {
            "from" => "from_name",
            "to" => "to_name",
            _ => "body",
        };
        let like = format!("%{}%", v.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
        args.push(like);
        sql += &format!(" AND {col} LIKE ?{} ESCAPE '\\'", args.len());
    }
    sql += " GROUP BY thread";
    let mut stmt = conn.prepare(&sql)?;
    let rows =
        stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn messages(conn: &Connection, thread: &str) -> anyhow::Result<Vec<LogMsg>> {
    let mut stmt =
        conn.prepare("SELECT at, from_name, to_name, body FROM session_messages WHERE thread = ?1 ORDER BY at, id")?;
    let rows =
        stmt.query_map([thread], |r| Ok(LogMsg { at: r.get(0)?, from: r.get(1)?, to: r.get(2)?, body: r.get(3)? }))?;
    Ok(rows.collect::<Result<_, _>>()?)
}
