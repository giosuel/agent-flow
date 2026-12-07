//! The rusqlite versions of projectdoc's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::records::sync::event;
use crate::util::now_ms;
use anyhow::bail;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::*;

pub fn get(conn: &Connection, project_id: i64) -> anyhow::Result<Doc> {
    Ok(conn
        .query_row(
            "SELECT text, rev, updated_at, author, what FROM project_docs WHERE project_id = ?1",
            [project_id],
            |r| Ok(Doc { text: r.get(0)?, rev: r.get(1)?, updated_at: r.get(2)?, author: r.get(3)?, what: r.get(4)? }),
        )
        .optional()?
        .unwrap_or_default())
}

/// Replaces the document, as a new revision. Returns it, and whether anything changed.
pub fn set(conn: &Connection, project_id: i64, text: &str, author: &str, what: &str) -> anyhow::Result<(Doc, bool)> {
    let text = crate::activity::redact(text.trim_end());
    let text = if text.is_empty() { String::new() } else { format!("{text}\n") };
    if text.len() > MAX_BYTES {
        bail!(
            "the project document would be {} KB; keep it under {} KB (it's read at the start of every session). \
             Move long material into notes and point to them",
            text.len() / 1024,
            MAX_BYTES / 1024
        );
    }
    // The revision's number, the revision, the document and its event: one unit.
    crate::db::atomic(conn, |conn| set_in(conn, project_id, &text, author, what))
}

pub fn set_in(conn: &Connection, project_id: i64, text: &str, author: &str, what: &str) -> anyhow::Result<(Doc, bool)> {
    let old = get(conn, project_id)?;
    if old.text == text {
        return Ok((old, false));
    }
    let rev = old.rev + 1;
    let now = now_ms();
    conn.execute(
        "INSERT INTO project_doc_revs (project_id, rev, at, author, what, text) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![project_id, rev, now, author, what, text],
    )?;
    conn.execute(
        "INSERT INTO project_docs (project_id, text, rev, updated_at, author, what) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (project_id) DO UPDATE SET text = ?2, rev = ?3, updated_at = ?4, author = ?5, what = ?6",
        params![project_id, text, rev, now, author, what],
    )?;
    event(conn, Some(project_id), None, "doc.updated", &format!("Project document: {what}"), author)?;
    Ok((get(conn, project_id)?, true))
}

pub fn revisions(conn: &Connection, project_id: i64, limit: i64) -> anyhow::Result<Vec<Rev>> {
    let mut stmt = conn.prepare(
        "SELECT rev, at, author, what FROM project_doc_revs WHERE project_id = ?1 ORDER BY rev DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![project_id, limit], |r| {
        Ok(Rev { rev: r.get(0)?, at: r.get(1)?, author: r.get(2)?, what: r.get(3)? })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn revision_text(conn: &Connection, project_id: i64, rev: i64) -> anyhow::Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT text FROM project_doc_revs WHERE project_id = ?1 AND rev = ?2",
            params![project_id, rev],
            |r| r.get(0),
        )
        .optional()?)
}
