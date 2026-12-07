//! The rusqlite versions of remote's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::config::BuildServer;
use crate::util::now_ms;
use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

use super::*;

pub fn job_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
    let list = |s: String| serde_json::from_str::<Vec<String>>(&s).unwrap_or_default();
    Ok(Job {
        id: r.get(0)?,
        name: r.get(28)?,
        server: r.get(1)?,
        project_id: r.get(2)?,
        project: r.get(3)?,
        actor: r.get(4)?,
        dir: r.get(5)?,
        subdir: r.get(6)?,
        command: list(r.get(7)?),
        fetch: list(r.get(8)?),
        gpu: r.get(9)?,
        state: r.get(10)?,
        reason: r.get(11)?,
        exit_code: r.get(12)?,
        commit_sha: r.get(13)?,
        dirty: r.get(14)?,
        threads: r.get(15)?,
        sent_bytes: r.get(16)?,
        lines: r.get(17)?,
        warnings: r.get(18)?,
        errors: r.get(19)?,
        created_at: r.get(20)?,
        started_at: r.get(21)?,
        finished_at: r.get(22)?,
        manifest: r.get(23)?,
        bundle: r.get(24)?,
        setup: r.get(25)?,
        artifacts: list(r.get(26)?),
        slot: r.get(27)?,
    })
}

pub fn get(conn: &Connection, id: i64) -> anyhow::Result<Option<Job>> {
    Ok(conn
        .query_row(
            &format!("SELECT {JOB_COLUMNS} FROM remote_jobs j JOIN projects p ON p.id = j.project_id WHERE j.id = ?1"),
            [id],
            job_from_row,
        )
        .optional()?)
}

/// The newest jobs, of one server or all.
pub fn recent(conn: &Connection, server: Option<&str>, limit: i64) -> anyhow::Result<Vec<Job>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {JOB_COLUMNS} FROM remote_jobs j JOIN projects p ON p.id = j.project_id
         WHERE (?1 IS NULL OR j.server = ?1) ORDER BY j.id DESC LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![server, limit], job_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn in_state(conn: &Connection, server: &str, states: &[&str]) -> anyhow::Result<Vec<Job>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {JOB_COLUMNS} FROM remote_jobs j JOIN projects p ON p.id = j.project_id
         WHERE j.server = ?1 AND j.state IN (SELECT value FROM json_each(?2)) ORDER BY j.id"
    ))?;
    let rows = stmt.query_map(params![server, serde_json::to_string(states)?], job_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn counts(conn: &Connection, server: &str, today: i64) -> anyhow::Result<Counts> {
    Ok(conn.query_row(
        "SELECT count(*), coalesce(sum(state = 'failed'), 0), coalesce(sum(state IN ('running', 'paused', 'queued')), 0),
                min(created_at), coalesce(sum(created_at >= ?2), 0), coalesce(sum(created_at >= ?2 AND state = 'failed'), 0),
                max(finished_at)
         FROM remote_jobs WHERE server = ?1",
        params![server, today],
        |r| {
            Ok(Counts {
                all: r.get(0)?,
                failed: r.get(1)?,
                running: r.get(2)?,
                first: r.get(3)?,
                today: r.get(4)?,
                today_failed: r.get(5)?,
                last_finished: r.get(6)?,
            })
        },
    )?)
}

/// One page of a build server's jobs, the newest first: `limit` of those `show` lists, from `offset`.
pub fn history(conn: &Connection, server: &str, show: Show, limit: i64, offset: i64) -> anyhow::Result<Vec<Job>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {JOB_COLUMNS} FROM remote_jobs j JOIN projects p ON p.id = j.project_id
         WHERE j.server = ?1 AND {} ORDER BY j.id DESC LIMIT ?2 OFFSET ?3",
        show.sql()
    ))?;
    let rows = stmt.query_map(params![server, limit, offset], job_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Moves a job from one state to another; false when it isn't in `from` any more (the scheduler
/// decides on what it read before it asked the builder: a cancel since then must stand).
pub fn move_state(conn: &Connection, id: i64, from: &str, to: &str, reason: &str) -> anyhow::Result<bool> {
    let n = conn.execute(
        "UPDATE remote_jobs SET state = ?3, reason = ?4 WHERE id = ?1 AND state = ?2",
        params![id, from, to, reason],
    )?;
    Ok(n > 0)
}

/// Jobs that are over here but still hold their slot on a builder: their unit there has yet to be
/// stopped (`stop_pending`), or their task here (`alive`) is still at it, e.g. copying files.
pub fn held(conn: &Connection, server: &str, alive: &[i64]) -> anyhow::Result<Vec<Job>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {JOB_COLUMNS} FROM remote_jobs j JOIN projects p ON p.id = j.project_id
         WHERE j.server = ?1 AND j.state IN ('done', 'failed', 'cancelled')
           AND (j.stop_pending = 1 OR j.id IN (SELECT value FROM json_each(?2))) ORDER BY j.id"
    ))?;
    let rows = stmt.query_map(params![server, serde_json::to_string(alive)?], job_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The jobs of a builder whose unit there has yet to be stopped.
pub fn to_stop(conn: &Connection, server: &str) -> anyhow::Result<Vec<i64>> {
    let mut stmt = conn.prepare("SELECT id FROM remote_jobs WHERE server = ?1 AND stop_pending = 1 ORDER BY id")?;
    let rows = stmt.query_map([server], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn set_stop_pending(conn: &Connection, id: i64, on: bool) -> anyhow::Result<()> {
    conn.execute("UPDATE remote_jobs SET stop_pending = ?2 WHERE id = ?1", params![id, on])?;
    Ok(())
}

pub fn create(conn: &Connection, j: &NewJob) -> anyhow::Result<i64> {
    if j.command.is_empty() || j.command.iter().map(String::len).sum::<usize>() > 8000 {
        bail!("give the command to run, e.g. -- cargo build --release");
    }
    let name = j.name.trim();
    if name.is_empty() || name.chars().count() > 120 || name.contains('\n') {
        bail!("give the job a name, a few words on one line: flow remote --name \"Tests for PR #170\" -- …");
    }
    for f in &j.fetch {
        check_fetch(f)?;
    }
    conn.execute(
        "INSERT INTO remote_jobs (server, project_id, actor, dir, subdir, command, fetch, gpu, state, reason, created_at,
                                  manifest, bundle, setup, name, on_record, on_milestone)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'queued', 'waiting for its turn', ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            j.server,
            j.project_id,
            j.actor,
            j.dir,
            j.subdir,
            serde_json::to_string(&j.command)?,
            serde_json::to_string(&j.fetch)?,
            j.gpu,
            now_ms(),
            j.manifest,
            j.bundle,
            j.setup,
            name,
            j.on_record,
            j.on_milestone
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Jobs that were running when AgentFlow stopped: nobody waits for their output any more, so
/// they're over.
pub fn fail_orphans(conn: &Connection) -> anyhow::Result<Vec<(Job, u64)>> {
    // Those whose request on the builder is known run on: the scheduler follows them again.
    let keep: Vec<(Job, u64)> = in_states(conn, &["running", "paused"])?
        .into_iter()
        .filter_map(|j| {
            let rid: Option<i64> =
                conn.query_row("SELECT req_id FROM remote_jobs WHERE id = ?1", [j.id], |r| r.get(0)).ok().flatten();
            rid.map(|r| (j, r as u64))
        })
        .collect();
    conn.execute(
        "UPDATE remote_jobs SET state = 'failed', reason = 'AgentFlow restarted while it ran', finished_at = ?1
         WHERE state IN ('running', 'paused') AND req_id IS NULL",
        [now_ms()],
    )?;
    Ok(keep)
}

pub fn in_states(conn: &Connection, states: &[&str]) -> anyhow::Result<Vec<Job>> {
    let mut out = Vec::new();
    for s in load_servers(conn)? {
        out.extend(in_state(conn, &s.name, states)?);
    }
    Ok(out)
}

pub fn load_servers(conn: &Connection) -> anyhow::Result<Vec<BuildServer>> {
    let mut stmt = conn.prepare(
        "SELECT name, root, min_threads, min_memory_gb, reserve_memory_gb, keep_days, slots
         FROM build_servers ORDER BY created_at, name",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(BuildServer {
            name: r.get(0)?,
            root: r.get(1)?,
            min_threads: r.get(2)?,
            min_memory_gb: r.get(3)?,
            reserve_memory_gb: r.get(4)?,
            keep_days: r.get(5)?,
            slots: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The builder whose name is this one in any case, as it's written.
pub fn same_name(conn: &Connection, name: &str) -> anyhow::Result<Option<String>> {
    Ok(conn
        .query_row("SELECT name FROM build_servers WHERE lower(name) = lower(?1) LIMIT 1", [name], |r| r.get(0))
        .optional()?)
}

/// Whether a builder has a token it can connect with.
pub fn has_token(conn: &Connection, name: &str) -> anyhow::Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM tokens WHERE kind = 'builder' AND name = ?1 AND revoked_at IS NULL)",
        [name],
        |r| r.get(0),
    )?)
}

/// A builder that connects itself (`flow builder add`). One without a token yet (a former SSH
/// builder) is taken over: its projects and job history stay.
pub fn add_daemon(conn: &Connection, b: &BuildServer) -> anyhow::Result<()> {
    check_server(b)?;
    let n = conn.execute(
        "INSERT OR IGNORE INTO build_servers (name, ssh, key_file, root, min_threads, min_memory_gb, reserve_memory_gb, keep_days, created_at, kind)
         VALUES (?1, '', '', ?2, ?3, ?4, ?5, ?6, ?7, 'daemon')",
        params![b.name, b.root, b.min_threads, b.min_memory_gb, b.reserve_memory_gb, b.keep_days, now_ms()],
    )?;
    if n == 0 && has_token(conn, &b.name)? {
        bail!("a builder called {} exists already; flow builder edit or remove it", b.name);
    }
    Ok(())
}

pub fn set_limits(conn: &Connection, name: &str, b: &BuildServer) -> anyhow::Result<()> {
    check_server(b)?;
    conn.execute(
        "UPDATE build_servers SET min_threads = ?2, min_memory_gb = ?3, reserve_memory_gb = ?4, keep_days = ?5, slots = ?6 WHERE name = ?1",
        params![name, b.min_threads, b.min_memory_gb, b.reserve_memory_gb, b.keep_days, b.slots],
    )?;
    Ok(())
}

/// Removes a server; refused while jobs wait or run on it. Projects that picked it build locally.
pub fn remove_server(conn: &Connection, name: &str) -> anyhow::Result<()> {
    let busy: i64 = conn.query_row(
        "SELECT count(*) FROM remote_jobs WHERE server = ?1 AND state IN ('queued', 'running', 'paused')",
        [name],
        |r| r.get(0),
    )?;
    if busy > 0 {
        bail!("{name} has jobs waiting or running; cancel them first");
    }
    conn.execute("DELETE FROM project_build_server WHERE server = ?1", [name])?;
    conn.execute("DELETE FROM build_servers WHERE name = ?1", [name])?;
    // A builder that connected itself loses its token with it.
    conn.execute(
        "UPDATE tokens SET revoked_at = ?2 WHERE kind = 'builder' AND name = ?1 AND revoked_at IS NULL",
        params![name, now_ms()],
    )?;
    Ok(())
}

/// Renames a builder: its projects, its job history and its token (a builder connects by name)
/// move with it.
pub fn rename_server(conn: &mut Connection, old: &str, new: &str) -> anyhow::Result<()> {
    let probe = BuildServer { name: new.to_owned(), ..Default::default() };
    check_server(&probe)?;
    let tx = conn.transaction()?;
    // A job in flight is tied to the builder's name: rename once it's idle.
    let busy: i64 = tx.query_row(
        "SELECT count(*) FROM remote_jobs WHERE server = ?1 AND state IN ('queued', 'running', 'paused')",
        [old],
        |r| r.get(0),
    )?;
    if busy > 0 {
        bail!("{old} has jobs waiting or running; rename it when they're done");
    }
    let taken: bool =
        tx.query_row("SELECT EXISTS (SELECT 1 FROM build_servers WHERE name = ?1)", [new], |r| r.get(0))?;
    if taken {
        bail!("there's a builder called {new} already");
    }
    if tx.execute("UPDATE build_servers SET name = ?2 WHERE name = ?1", params![old, new])? == 0 {
        bail!("no builder called {old}");
    }
    tx.execute("UPDATE project_build_server SET server = ?2 WHERE server = ?1", params![old, new])?;
    tx.execute("UPDATE remote_jobs SET server = ?2 WHERE server = ?1", params![old, new])?;
    tx.execute("UPDATE tokens SET name = ?2 WHERE kind = 'builder' AND name = ?1", params![old, new])?;
    tx.commit()?;
    Ok(())
}

/// The build server a project picked, if any.
pub fn project_server(conn: &Connection, project_id: i64) -> anyhow::Result<Option<String>> {
    Ok(conn
        .query_row("SELECT server FROM project_build_server WHERE project_id = ?1", [project_id], |r| r.get(0))
        .optional()?)
}

/// Where a project's agent builds, for `hello` and `flow remote` (the owner, 2026-11-17: agents
/// kept building locally while a builder was online): the picked builder and whether it's online,
/// or, with none picked, the builders that are online.
pub fn build_hint(conn: &Connection, project_id: i64) -> anyhow::Result<serde_json::Value> {
    let hub = crate::builders::hub();
    let online: Vec<String> = load_servers(conn)?.into_iter().map(|b| b.name).filter(|n| hub.is_online(n)).collect();
    Ok(match project_server(conn, project_id)? {
        Some(name) => {
            let up = hub.is_online(&name);
            serde_json::json!({
                "server": name,
                "online": up,
                "how": if up {
                    format!("Heavy builds and tests go to {name}: flow remote --name \"Release build\" [--fetch target/release/app] -- cargo build --release. Programs that must run on this machine (a different glibc) are built here.")
                } else {
                    format!("{name} is offline: build here (flow remote exits 75).")
                },
            })
        }
        None => serde_json::json!({
            "server": null,
            "online_builders": online,
            "how": if online.is_empty() {
                "No build server is picked for this project and none is online: build here.".to_owned()
            } else {
                format!("No build server is picked for this project (the owner picks one in its Settings), but {} online: flow remote --server {} --name \"…\" -- …", online.join(", "), online[0])
            },
        }),
    })
}

/// Picks a project's build server ("" for none).
pub fn set_project_server(conn: &Connection, project_id: i64, server: &str) -> anyhow::Result<()> {
    if server.is_empty() {
        conn.execute("DELETE FROM project_build_server WHERE project_id = ?1", [project_id])?;
        return Ok(());
    }
    let known: bool =
        conn.query_row("SELECT EXISTS (SELECT 1 FROM build_servers WHERE name = ?1)", [server], |r| r.get(0))?;
    if !known {
        bail!("there's no build server called {server}");
    }
    conn.execute(
        "INSERT INTO project_build_server (project_id, server) VALUES (?1, ?2)
         ON CONFLICT (project_id) DO UPDATE SET server = excluded.server",
        params![project_id, server],
    )?;
    Ok(())
}

/// Removes the output of jobs that ended more than OUTPUT_KEPT_DAYS ago (T-180). A job that hasn't
/// ended keeps its file whatever its age: `flow remote` and a restarted AgentFlow read on from it.
/// Also the Log's entries of single lines, from before the file was the one copy, as old. Returns
/// how many files went.
pub fn remove_old_output(conn: &Connection, data_dir: &Path, now: i64) -> anyhow::Result<usize> {
    let cutoff = now - OUTPUT_KEPT_DAYS * 86_400_000;
    let mut removed = 0;
    if let Ok(dir) = std::fs::read_dir(data_dir.join("remote").join("jobs")) {
        for e in dir.flatten() {
            let name = e.file_name();
            let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".log")).and_then(|n| n.parse::<i64>().ok())
            else {
                continue;
            };
            let ended: Option<i64> = conn
                .query_row(
                    "SELECT COALESCE(finished_at, created_at) FROM remote_jobs
                     WHERE id = ?1 AND state IN ('done', 'failed', 'cancelled')",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            if ended.is_some_and(|t| t < cutoff) && std::fs::remove_file(e.path()).is_ok() {
                removed += 1;
            }
        }
    }
    // A batch at a time, so the database isn't held long; what's left goes next time.
    for _ in 0..20 {
        let n = conn.execute(
            "DELETE FROM log WHERE seq IN (SELECT seq FROM log WHERE action = 'output' AND at < ?1 LIMIT 50000)",
            [cutoff],
        )?;
        if n < 50000 {
            break;
        }
    }
    Ok(removed)
}
