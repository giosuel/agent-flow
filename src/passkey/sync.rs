//! The rusqlite versions of passkey's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::config::Config;
use crate::util::{new_secret, now_ms};
use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, KeyInit};
use anyhow::{Context, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::{Connection, params};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use webauthn_rs::{Webauthn, WebauthnBuilder};

use super::*;

/// Keeps a checked passkey for a person. Returns its row id.
pub fn store(conn: &Connection, person: i64, name: &str, passkey: &Passkey) -> anyhow::Result<i64> {
    let name = match name.trim() {
        "" => "Passkey".to_owned(),
        n => n.chars().take(60).collect(),
    };
    let cred_id: &[u8] = passkey.cred_id().as_ref();
    conn.execute(
        "INSERT INTO passkeys (cred_id, name, passkey, created_at, person_id) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![cred_id, name, serde_json::to_string(passkey)?, now_ms(), person],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Everyone's passkeys, or one person's.
pub fn load(conn: &Connection, person: Option<i64>) -> anyhow::Result<Vec<(PasskeyRow, Passkey)>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, created_at, last_used_at, passkey, person_id FROM passkeys
         WHERE ?1 IS NULL OR person_id = ?1 ORDER BY id",
    )?;
    let rows = stmt.query_map([person], |r| {
        Ok((
            PasskeyRow {
                id: r.get(0)?,
                name: r.get(1)?,
                created_at: r.get(2)?,
                last_used_at: r.get(3)?,
                person: r.get(5)?,
            },
            r.get::<_, String>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (row, json) = row?;
        out.push((row, serde_json::from_str(&json).context("a stored passkey is unreadable")?));
    }
    Ok(out)
}

/// A person's passkeys.
pub fn list(conn: &Connection, person: i64) -> anyhow::Result<Vec<PasskeyRow>> {
    Ok(load(conn, Some(person))?.into_iter().map(|(r, _)| r).collect())
}

/// Everyone's, for the sign-in page (any passkey at all?).
pub fn count(conn: &Connection) -> anyhow::Result<i64> {
    Ok(conn.query_row("SELECT count(*) FROM passkeys", [], |r| r.get(0))?)
}

/// Removes one of the person's own passkeys; another's is left alone.
pub fn remove(conn: &Connection, id: i64, person: i64) -> anyhow::Result<bool> {
    Ok(conn.execute("DELETE FROM passkeys WHERE id = ?1 AND person_id = ?2", [id, person])? > 0)
}
