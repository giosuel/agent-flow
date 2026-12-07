//! The rusqlite versions of secrets's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, KeyInit};
use anyhow::{Context, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use super::*;

pub fn store(c: &Connection, data_dir: &Path, which: GitHub, token: &str) -> anyhow::Result<()> {
    check_token(token)?;
    c.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![which.key(), seal(data_dir, token)?],
    )?;
    set_cached(which, Some(token.to_owned()));
    Ok(())
}

pub fn remove(c: &Connection, which: GitHub) -> anyhow::Result<()> {
    c.execute("DELETE FROM settings WHERE key = ?1", [which.key()])?;
    set_cached(which, None);
    Ok(())
}

pub fn load(c: &Connection, data_dir: &Path, which: GitHub) -> anyhow::Result<Option<String>> {
    let sealed: Option<String> =
        c.query_row("SELECT value FROM settings WHERE key = ?1", [which.key()], |r| r.get(0)).optional()?;
    sealed.map(|s| open(data_dir, &s)).transpose()
}

/// Loads both at start.
pub fn load_all(c: &Connection, data_dir: &Path) {
    for which in [GitHub::Own, GitHub::External] {
        match load(c, data_dir, which) {
            Ok(t) => set_cached(which, t),
            Err(e) => tracing::warn!("the {which:?} GitHub token can't be read: {e:#}"),
        }
    }
}
