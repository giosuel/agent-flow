//! The rusqlite versions of plan's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};

use super::*;

pub fn sample(r: &rusqlite::Row) -> rusqlite::Result<Sample> {
    Ok(Sample { at: r.get(0)?, five_pct: r.get(1)?, five_reset: r.get(2)?, week_pct: r.get(3)?, week_reset: r.get(4)? })
}

/// Keeps a sample unless one came in the last 50 seconds.
pub fn store(conn: &Connection, l: &Limits, at: i64, project_id: Option<i64>, machine: &str) -> anyhow::Result<Stored> {
    let l = l.checked();
    if l.is_empty() {
        return Ok(Stored::default());
    }
    let recent: bool =
        conn.query_row("SELECT EXISTS (SELECT 1 FROM plan_samples WHERE at > ?1)", [at - 50_000], |r| r.get(0))?;
    if recent {
        return Ok(Stored::default());
    }
    // A window at 80% or more that no earlier sample saw there: once per window.
    let mut crossed = Vec::new();
    for (five, w, pct, reset) in
        [(true, l.five_hour, "five_pct", "five_reset"), (false, l.seven_day, "week_pct", "week_reset")]
    {
        let Some(w) = w.filter(|w| w.used_percentage >= 80.0) else { continue };
        let ms = w.resets_at * 1000;
        let seen: bool = conn.query_row(
            &format!("SELECT EXISTS (SELECT 1 FROM plan_samples WHERE {pct} >= 80 AND abs({reset} - ?1) < 120000)"),
            [ms],
            |r| r.get(0),
        )?;
        if !seen {
            crossed.push(Crossed { five, pct: w.used_percentage, reset: ms });
        }
    }
    conn.execute(
        "INSERT INTO plan_samples (at, five_pct, five_reset, week_pct, week_reset, project_id, machine)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            at,
            l.five_hour.map(|w| w.used_percentage),
            l.five_hour.map(|w| w.resets_at * 1000),
            l.seven_day.map(|w| w.used_percentage),
            l.seven_day.map(|w| w.resets_at * 1000),
            project_id,
            machine.chars().take(64).collect::<String>(),
        ],
    )?;
    Ok(Stored { kept: true, crossed })
}

/// The newest sample.
pub fn latest(conn: &Connection) -> anyhow::Result<Option<Sample>> {
    Ok(conn
        .query_row(
            "SELECT at, five_pct, five_reset, week_pct, week_reset FROM plan_samples ORDER BY at DESC LIMIT 1",
            [],
            sample,
        )
        .optional()?)
}

/// The samples between two times, oldest first.
pub fn between(conn: &Connection, from: i64, to: i64) -> anyhow::Result<Vec<Sample>> {
    let mut stmt = conn.prepare(
        "SELECT at, five_pct, five_reset, week_pct, week_reset FROM plan_samples WHERE at >= ?1 AND at < ?2 ORDER BY at",
    )?;
    let rows = stmt.query_map(params![from, to], sample)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The last `n` windows that ended before `now`, newest first: the 5-hour ones, or the weeks.
pub fn past(conn: &Connection, five: bool, now: i64, n: usize) -> anyhow::Result<Vec<Past>> {
    let (pct, reset, len) =
        if five { ("five_pct", "five_reset", FIVE_HOURS) } else { ("week_pct", "week_reset", WEEK) };
    // Resets can come a second apart between samples of one window: grouped by the minute.
    let mut stmt = conn.prepare(&format!(
        "SELECT {reset} / 60000 * 60000 AS r, max({pct}), min(CASE WHEN {pct} >= 100 THEN at END)
         FROM plan_samples WHERE {reset} IS NOT NULL AND {pct} IS NOT NULL
         GROUP BY r HAVING r <= ?1 ORDER BY r DESC LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![now, n as i64], |r| {
        let end: i64 = r.get(0)?;
        Ok(Past { start: end - len, end, peak: r.get(1)?, limit_at: r.get(2)? })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The current week's pace, from its samples; none without a sample of a week still running.
pub fn week_pace(conn: &Connection, now: i64) -> anyhow::Result<Option<Pace>> {
    let Some(last) = latest(conn)? else { return Ok(None) };
    let (Some(used), Some(reset)) = (last.week_pct, last.week_reset) else { return Ok(None) };
    if reset <= now {
        return Ok(None);
    }
    let start = reset - WEEK;
    // This week's samples (a reset can come a second apart between samples), never going down.
    let mut points = vec![(start, 0.0)];
    let mut top = 0.0_f64;
    for s in between(conn, start, now + 1)? {
        let (Some(p), Some(r)) = (s.week_pct, s.week_reset) else { continue };
        if (r - reset).abs() >= 120_000 {
            continue;
        }
        // The sample that reached 100% stays whatever the thinning says: "used up" is its time, not
        // the next kept point's or now's (04-1).
        let reached = top < 100.0 && p >= 100.0;
        top = top.max(p);
        if reached || s.at - points[points.len() - 1].0 >= 20 * 60_000 {
            points.push((s.at, top));
        }
    }
    let used = used.max(top);
    match points.last_mut() {
        Some(last) if last.0 >= now => last.1 = used,
        _ => points.push((now, used)),
    }
    let mut pace = Pace {
        start,
        reset,
        now,
        used,
        gone: ((now - start) as f64 / WEEK as f64 * 100.0).clamp(0.0, 100.0),
        day_rate: None,
        week_rate: None,
        full_day: now - start >= DAY,
        points,
    };
    if now - start >= 3 * 3_600_000 {
        let from = (now - DAY).max(start);
        pace.day_rate = Some((used - pace.used_at(from)).max(0.0) / (now - from) as f64 * DAY as f64);
        pace.week_rate = Some(used / (now - start) as f64 * DAY as f64);
    }
    Ok(Some(pace))
}
