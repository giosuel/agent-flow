//! The feed cursor's database functions on rusqlite, as they were before sqlx (M25.2), for code
//! that hasn't moved yet. They go once nothing calls them.

use rusqlite::{Connection, OptionalExtension, params};

use crate::util::now_ms;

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
