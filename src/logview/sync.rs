//! The rusqlite versions of logview's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use anyhow::Context;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params, params_from_iter};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use super::*;

/// A page of entries, newest first, older than `before` (a seq) when given.
pub fn page(conn: &Connection, f: &Filter, before: Option<i64>, limit: i64) -> anyhow::Result<Vec<LogRow>> {
    let (mut sql, mut args) = f.sql();
    if let Some(b) = before {
        args.push(crate::sql::Arg::Int(b));
        sql.push_str(&format!(" AND seq < ?{}", args.len()));
    }
    let mut stmt =
        conn.prepare(&format!("SELECT {COLUMNS} FROM log{sql} ORDER BY seq DESC LIMIT {}", limit.clamp(1, 500)))?;
    let rows = stmt.query_map(params_from_iter(args), from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Entries after `after` (a seq), oldest first: the live stream.
pub fn newer(conn: &Connection, f: &Filter, after: i64) -> anyhow::Result<Vec<LogRow>> {
    let (mut sql, mut args) = f.sql();
    args.push(crate::sql::Arg::Int(after));
    sql.push_str(&format!(" AND seq > ?{}", args.len()));
    let mut stmt = conn.prepare(&format!("SELECT {COLUMNS} FROM log{sql} ORDER BY seq LIMIT 200"))?;
    let rows = stmt.query_map(params_from_iter(args), from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn latest_seq(conn: &Connection) -> anyhow::Result<i64> {
    Ok(conn.query_row("SELECT coalesce(max(seq), 0) FROM log", [], |r| r.get(0))?)
}

/// How many matching entries each category has, the category itself left out of the filter (the
/// tabs).
pub fn category_counts(conn: &Connection, f: &Filter) -> anyhow::Result<Vec<(String, i64)>> {
    let mut f = f.clone();
    f.fields.retain(|(c, _, _)| c != "cat");
    let (sql, args) = f.sql();
    let mut stmt = conn.prepare(&format!("SELECT {CATEGORY_SQL} AS c, count(*) FROM log{sql} GROUP BY c"))?;
    let rows = stmt.query_map(params_from_iter(args), |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// How many matching entries have each value of `column` (the sidebar).
pub fn facet(conn: &Connection, f: &Filter, column: &str) -> anyhow::Result<Vec<(String, i64)>> {
    let col = FIELDS.iter().find(|(_, c)| *c == column).map(|(_, c)| *c).context("unknown field")?;
    let (sql, args) = f.sql();
    let mut stmt = conn
        .prepare(&format!("SELECT coalesce({col}, ''), count(*) FROM log{sql} GROUP BY 1 ORDER BY 2 DESC LIMIT 12"))?;
    let rows = stmt.query_map(params_from_iter(args), |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Counts in `buckets` equal slices of [from, to) (the timeline).
pub fn histogram(conn: &Connection, f: &Filter, from: i64, to: i64, buckets: i64) -> anyhow::Result<Vec<i64>> {
    let width = ((to - from) / buckets).max(1);
    let mut f = f.clone();
    f.from = Some(from);
    f.to = Some(to);
    let (sql, mut args) = f.sql();
    args.push(crate::sql::Arg::Int(from));
    args.push(crate::sql::Arg::Int(width));
    let n = args.len();
    let mut stmt = conn.prepare(&format!("SELECT (at - ?{}) / ?{n}, count(*) FROM log{sql} GROUP BY 1", n - 1))?;
    let mut out = vec![0; buckets as usize];
    let rows = stmt.query_map(params_from_iter(args), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        let (i, c) = row?;
        // The width is rounded down, so the range's last moments fall one past the end; they
        // belong to the last bucket (the query already stops at `to`).
        if let Some(slot) = out.get_mut((i.max(0) as usize).min(buckets as usize - 1)) {
            *slot += c;
        }
    }
    Ok(out)
}

/// Moves reads older than 90 days into the month's archive file, then removes them from the
/// database. Each run appends one zstd frame; readers handle any number of frames. Returns how
/// many rows moved.
pub fn archive_old_reads(conn: &mut Connection, data_dir: &Path, now: i64) -> anyhow::Result<usize> {
    // Months archived before their counts (or their lowest seq) were kept get them, once.
    for month in months(data_dir) {
        if stored_count(data_dir, &month).is_none_or(|t| t.reads > 0 && t.first.is_none()) {
            store_count(data_dir, &month, count_lines(&archive_file(data_dir, &month)));
        }
    }
    let cutoff = now - READS_KEPT_DAYS * 86_400_000;
    let rows: Vec<LogRow> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM log WHERE action = 'read' AND at < ?1 ORDER BY seq LIMIT 50000"
        ))?;
        let rows = stmt.query_map([cutoff], from_row)?;
        rows.collect::<Result<_, _>>()?
    };
    if rows.is_empty() {
        return Ok(0);
    }
    let dir = archive_dir(data_dir);
    std::fs::create_dir_all(&dir)?;
    let mut by_month: std::collections::BTreeMap<String, Vec<&LogRow>> = Default::default();
    for r in &rows {
        by_month.entry(month_of(r.at)).or_default().push(r);
    }
    for (month, list) in &by_month {
        let path = archive_file(data_dir, month);
        let had = month_count(data_dir, month);
        // No count while the month grows: if this stops halfway, the month is counted again
        // rather than keeping a count these rows aren't in (T-191).
        let _ = std::fs::remove_file(count_file(data_dir, month));
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
        let len = file.metadata()?.len();
        if let Err(e) = append_frame(file, list) {
            // A frame cut short (a full disk) would hide every frame after it from readers: cut
            // it off, and the rows, still in the database, go in whole next time (07-9).
            if std::fs::OpenOptions::new().write(true).open(&path).and_then(|f| f.set_len(len)).is_ok() {
                store_count(data_dir, month, had);
            }
            return Err(e);
        }
        // The lowest seq stays unknown when the month's earlier reads had none.
        let lowest = list.iter().map(|r| r.seq).min();
        let first = match (had.reads, had.first) {
            (0, _) => lowest,
            (_, Some(f)) => Some(lowest.map_or(f, |l| l.min(f))),
            (_, None) => None,
        };
        store_count(data_dir, month, Tally { reads: had.reads + list.len() as u64, first });
    }
    let tx = conn.transaction()?;
    let last = rows.last().map(|r| r.seq).unwrap_or(0);
    tx.execute("DELETE FROM log WHERE action = 'read' AND at < ?1 AND seq <= ?2", [cutoff, last])?;
    tx.commit()?;
    Ok(rows.len())
}

pub fn from_row(r: &Row) -> rusqlite::Result<LogRow> {
    Ok(LogRow {
        seq: r.get(0)?,
        at: r.get(1)?,
        actor_kind: r.get(2)?,
        actor: r.get(3)?,
        project: r.get(4)?,
        via: r.get(5)?,
        action: r.get(6)?,
        summary: r.get(7)?,
        target: r.get(8)?,
        status: r.get(9)?,
        duration_ms: r.get(10)?,
        ip: r.get(11)?,
        detail: r.get(12)?,
        severity: r.get(13)?,
    })
}
