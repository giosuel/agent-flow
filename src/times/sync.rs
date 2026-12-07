//! The rusqlite versions of times's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::projects;
use crate::records::{self, Record};
use anyhow::bail;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;

use super::*;

pub fn timing_from_row(r: &rusqlite::Row) -> rusqlite::Result<Timing> {
    Ok(Timing {
        id: r.get(0)?,
        what: r.get(1)?,
        place: r.get(2)?,
        wall_ms: r.get(3)?,
        cpu_ms: r.get(4)?,
        peak_mb: r.get(5)?,
        exit_code: r.get(6)?,
        note: r.get(7)?,
        at: r.get(8)?,
        on: r.get(9)?,
        job_id: r.get(10)?,
    })
    .map(|mut t| {
        // A job shows by its name, also the ones logged by their command before (039).
        if t.job_id.is_some() {
            t.what = r.get(11).unwrap_or(t.what);
        }
        t
    })
}

/// When the task was in doing, from its revisions.
pub fn doing_spans(conn: &Connection, task: &Record, now: i64) -> anyhow::Result<Vec<Span>> {
    let mut revs = records::sync::revisions(conn, task.id)?;
    revs.sort_by_key(|r| r.rev);
    let mut spans = Vec::new();
    let mut since: Option<i64> = None;
    for r in &revs {
        let Some(state) = r.changes.get("state").and_then(Value::as_str) else { continue };
        match (state == "doing", since) {
            (true, None) => since = Some(r.at),
            (false, Some(s)) => {
                spans.push((s, r.at));
                since = None;
            }
            _ => {}
        }
    }
    if let Some(s) = since {
        spans.push((s, now));
    }
    Ok(spans)
}

/// When the project's agent was around: each of its calls counts for an hour, and a build or test
/// it ran (`flow time`, a build server job) for as long as it ran.
pub fn present_spans(conn: &Connection, slug: &str, from: i64, to: i64) -> anyhow::Result<Vec<Span>> {
    let mut stmt = conn.prepare(
        "SELECT at FROM log WHERE project = ?1 AND actor_kind = 'project' AND at >= ?2 AND at <= ?3 ORDER BY at",
    )?;
    let mut spans: Vec<Span> = stmt
        .query_map(params![slug, from - AWAY_AFTER, to], |r| r.get::<_, i64>(0))?
        .map(|r| r.map(|at| (at, at + AWAY_AFTER)))
        .collect::<Result<_, _>>()?;
    let mut stmt = conn.prepare(
        "SELECT t.at - t.wall_ms, t.at FROM timings t JOIN projects p ON p.id = t.project_id
         WHERE p.slug = ?1 AND t.at >= ?2 AND t.at - t.wall_ms <= ?3
         UNION ALL
         SELECT j.started_at, coalesce(j.finished_at, ?3) FROM remote_jobs j JOIN projects p ON p.id = j.project_id
         WHERE p.slug = ?1 AND j.started_at IS NOT NULL AND coalesce(j.finished_at, ?3) >= ?2 AND j.started_at <= ?3",
    )?;
    let runs: Vec<Span> =
        stmt.query_map(params![slug, from, to], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    spans.extend(runs);
    spans.sort_unstable();
    let mut out: Vec<Span> = Vec::new();
    for (a, b) in spans {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    Ok(out)
}

pub fn times_of(conn: &Connection, slug: &str, tasks: &[&Record], now: i64) -> anyhow::Result<Times> {
    let mut per: Vec<(i64, Vec<Span>)> = Vec::new();
    let (mut lo, mut hi) = (i64::MAX, i64::MIN);
    for t in tasks {
        let spans = doing_spans(conn, t, now)?;
        if let (Some(f), Some(l)) = (spans.first(), spans.last()) {
            lo = lo.min(f.0);
            hi = hi.max(l.1);
        }
        per.push((t.id, spans));
    }
    let mut out = Times::default();
    if lo == i64::MAX {
        apply_overrides(tasks, &mut out);
        return Ok(out);
    }
    let present = present_spans(conn, slug, lo, hi)?;
    let per: Vec<(i64, Vec<Span>)> = per.into_iter().map(|(id, s)| (id, intersect(&s, &present))).collect();
    for (id, spans) in &per {
        out.raw_ms.insert(*id, spans.iter().map(|s| s.1 - s.0).sum());
    }
    // Sweep: between two change points, the tasks in doing share the time evenly.
    let mut points: Vec<i64> = per.iter().flat_map(|(_, s)| s.iter().flat_map(|x| [x.0, x.1])).collect();
    points.sort_unstable();
    points.dedup();
    let mut share: HashMap<i64, f64> = HashMap::new();
    for w in points.windows(2) {
        let (a, b) = (w[0], w[1]);
        let active: Vec<i64> =
            per.iter().filter(|(_, s)| s.iter().any(|x| x.0 <= a && x.1 >= b)).map(|(id, _)| *id).collect();
        if active.is_empty() {
            continue;
        }
        let len = (b - a) as f64;
        out.total_ms += b - a;
        for id in &active {
            *share.entry(*id).or_default() += len / active.len() as f64;
        }
    }
    out.share_ms = share.into_iter().map(|(k, v)| (k, v.round() as i64)).collect();
    apply_overrides(tasks, &mut out);
    Ok(out)
}

/// The times of one step (or a milestone's own tasks).
pub fn step_times(conn: &Connection, step_id: i64, now: i64) -> anyhow::Result<(Times, i64)> {
    let m = projects::sync::get_milestone(conn, step_id)?;
    let p = projects::sync::get_by_id(conn, m.project_id)?;
    let tasks = crate::steps::sync::tasks_of(conn, step_id)?;
    let counted: Vec<&Record> = tasks.iter().filter(|t| t.state != "skipped").collect();
    let est: i64 = counted.iter().map(|t| estimate_min(t)).sum();
    Ok((times_of(conn, &p.slug, &counted, now)?, est))
}

pub fn resolve_on(conn: &Connection, project_id: i64, slug: &str, on: Option<&str>) -> anyhow::Result<On> {
    if let Some(on) = on.map(str::trim).filter(|o| !o.is_empty()) {
        if let Ok(r) = records::RecordRef::parse(on)
            && let Some(rec) = records::sync::try_find(conn, &r, Some(slug))?
        {
            if rec.project_id != project_id {
                bail!("{} belongs to another project", rec.ref_id);
            }
            return Ok(On::Record(rec));
        }
        let on = on.trim_start_matches('#');
        if let Ok(n) = on.parse::<i64>()
            && let Some(rec) = records::sync::try_find(
                conn,
                &records::RecordRef { project: Some(slug.into()), kind: records::Kind::Pr, number: n },
                None,
            )?
        {
            return Ok(On::Record(rec));
        }
        return Ok(On::Step(projects::sync::find_milestone(conn, project_id, on)?));
    }
    let doing = records::sync::query(
        conn,
        &records::Query {
            project_id: Some(project_id),
            kinds: vec![records::Kind::Task],
            states: vec!["doing".into()],
            ..Default::default()
        },
    )?;
    if doing.len() == 1 {
        return Ok(On::Record(doing.into_iter().next().unwrap()));
    }
    let active: Vec<projects::Milestone> = projects::sync::milestones(conn, project_id)?
        .into_iter()
        .filter(|m| m.state == "active" && m.parent_id.is_some())
        .collect();
    if active.len() == 1 {
        return Ok(On::Step(active.into_iter().next().unwrap()));
    }
    bail!("say what it's on (--on): a task (T-12), a step (P9.3d) or a PR (#58)")
}

pub fn add(conn: &Connection, project_id: i64, on: &On, t: &NewTiming, actor: &str) -> anyhow::Result<Timing> {
    let what = t.what.trim();
    if what.is_empty() || what.chars().count() > 200 {
        bail!("say what was timed in a line (up to 200 characters), e.g. \"cargo test --workspace\"");
    }
    if t.wall_ms < 0 || t.wall_ms > 7 * 86_400_000 {
        bail!("wall time is out of range");
    }
    let (rid, mid, label) = match on {
        On::Record(r) => (Some(r.id), None, records::display_id(r)),
        On::Step(m) => (None, Some(m.id), m.name.clone()),
    };
    let now = crate::util::now_ms();
    conn.execute(
        "INSERT INTO timings (project_id, record_id, milestone_id, what, place, wall_ms, cpu_ms, peak_mb, exit_code, note, actor, at, job_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            project_id,
            rid,
            mid,
            crate::activity::redact(what),
            t.place.trim(),
            t.wall_ms,
            t.cpu_ms,
            t.peak_mb,
            t.exit_code,
            crate::activity::redact(t.note.trim()),
            actor,
            now,
            t.job_id
        ],
    )?;
    let id = conn.last_insert_rowid();
    Ok(Timing {
        id,
        what: what.into(),
        place: t.place.trim().into(),
        wall_ms: t.wall_ms,
        cpu_ms: t.cpu_ms,
        peak_mb: t.peak_mb,
        exit_code: t.exit_code,
        note: t.note.trim().into(),
        at: now,
        on: label,
        job_id: t.job_id,
    })
}

/// Timings on one record (a task, a PR), newest first.
pub fn of_record(conn: &Connection, record_id: i64) -> anyhow::Result<Vec<Timing>> {
    let mut stmt = conn.prepare(&format!("{TIMING_SELECT} WHERE t.record_id = ?1 ORDER BY t.at DESC LIMIT 50"))?;
    let rows = stmt.query_map([record_id], timing_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Timings of a step: on it, on its tasks, and on the PRs that carry its tasks out.
pub fn of_step(conn: &Connection, step_id: i64) -> anyhow::Result<Vec<Timing>> {
    let mut stmt = conn.prepare(&format!(
        "{TIMING_SELECT} WHERE t.milestone_id = ?1
            OR t.record_id IN (SELECT id FROM records WHERE kind = 'task' AND milestone_id = ?1)
            OR t.record_id IN (SELECT l.from_id FROM links l JOIN records x ON x.id = l.to_id
                               WHERE l.relation = 'implements' AND x.kind = 'task' AND x.milestone_id = ?1)
         ORDER BY t.at DESC LIMIT 100"
    ))?;
    let rows = stmt.query_map([step_id], timing_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}
