//! The rusqlite versions of activity's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::auth::Actor;
use crate::db::Db;
use crate::util::now_ms;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde_json::Value;

use super::*;

pub fn write_conn(conn: &Connection, e: &Entry) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO log (at, actor_kind, actor, project, via, action, summary, target, status, duration_ms, ip, detail, severity)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            now_ms(),
            e.actor_kind,
            e.actor,
            e.project,
            e.via.as_str(),
            e.action.as_str(),
            e.summary,
            e.target,
            e.status,
            e.duration_ms,
            e.ip,
            e.detail.as_ref().map(|d| d.to_string()),
            e.severity,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}
