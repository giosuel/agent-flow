//! The rusqlite versions of consultant's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::auth::{self, TokenKind};
use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::*;

pub fn setting(c: &Connection, key: &str) -> anyhow::Result<Option<String>> {
    Ok(c.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0)).optional()?)
}

pub fn set_setting(c: &Connection, key: &str, value: &str) -> anyhow::Result<()> {
    c.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

pub fn is_on(c: &Connection) -> anyhow::Result<bool> {
    Ok(setting(c, "consultant.on")?.as_deref() == Some("1"))
}

pub fn set_on(c: &Connection, on: bool) -> anyhow::Result<()> {
    set_setting(c, "consultant.on", if on { "1" } else { "0" })
}

/// A conversation to continue on its first start (the session moved in from the consultant that
/// ran by itself before).
pub fn resume_first(c: &Connection) -> anyhow::Result<Option<String>> {
    setting(c, "consultant.resume")
}

pub fn set_resume_first(c: &Connection, session: &str) -> anyhow::Result<()> {
    set_setting(c, "consultant.resume", session)
}

/// Its one token: a new one each time it's set up; any other consultant token is revoked.
pub fn new_token(c: &mut Connection) -> anyhow::Result<String> {
    let tx = c.transaction()?;
    tx.execute(
        "UPDATE tokens SET revoked_at = ?1 WHERE kind = 'admin' AND name = ?2 AND revoked_at IS NULL",
        params![crate::util::now_ms(), NAME],
    )?;
    let (_, secret) = auth::sync::create_token(&tx, TokenKind::Admin, NAME, None)?;
    tx.commit()?;
    Ok(secret)
}

/// Its newest claude.ai link (from its own conversations' Remote Control lines).
pub fn session_link(c: &Connection, folder: &Path) -> anyhow::Result<Option<String>> {
    let f = crate::usage::folder_for(&folder.display().to_string());
    let mut stmt = c.prepare("SELECT url FROM remote_sessions WHERE folder = ?1 ORDER BY at DESC LIMIT 20")?;
    let urls = stmt.query_map([f], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
    Ok(urls.into_iter().find(|u| crate::usage::is_session_url(u)))
}

/// Reads what's new in its conversations (the server reads no other transcripts when
/// `local_transcripts` is off).
pub fn ingest(c: &mut Connection, transcripts: &Path, folder: &Path) -> anyhow::Result<usize> {
    let d = transcripts.join(crate::usage::folder_for(&folder.display().to_string()));
    let mut calls = 0;
    for path in crate::usage::transcripts(&d) {
        let (offset, first_at) = crate::usage::sync::file_state(c, &path)?;
        if let Some(read) = crate::usage::read_new(transcripts, &path, offset, first_at)? {
            calls += crate::usage::sync::store(c, &read)?;
        }
    }
    Ok(calls)
}
