//! The rusqlite versions of handbook's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::util::now_ms;
use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

use super::*;

/// Every file's path, pages first in the page's order, then the rest.
pub fn paths(conn: &Connection) -> anyhow::Result<Vec<String>> {
    let mut st = conn.prepare("SELECT path FROM handbook_files")?;
    let mut all: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    all.sort_by_key(|p| (!is_page(p), p == "README.md", p.clone()));
    Ok(all)
}

pub fn pages(conn: &Connection) -> anyhow::Result<Vec<String>> {
    Ok(paths(conn)?.into_iter().filter(|p| is_page(p)).collect())
}

pub fn read(conn: &Connection, path: &str) -> anyhow::Result<File> {
    check_path(path)?;
    let binary: bool = conn
        .query_row("SELECT bin IS NOT NULL FROM handbook_files WHERE path = ?1", [path], |r| r.get(0))
        .optional()?
        .unwrap_or(false);
    if binary {
        bail!("{path} is a binary file (an image); it's in the copy on every machine");
    }
    conn.query_row("SELECT text, rev, updated_at, author FROM handbook_files WHERE path = ?1", [path], |r| {
        let text: String = r.get(0)?;
        Ok(File {
            name: path.to_owned(),
            sections: split(&text),
            text,
            rev: r.get(1)?,
            updated_at: r.get(2)?,
            author: r.get(3)?,
        })
    })
    .optional()?
    .with_context(|| format!("the handbook has no {path}"))
}

/// Writes a file as a new revision: a new file when `version` is empty and there's none; else only
/// over the version the editor read. An empty text removes the file. Returns the new revision.
pub fn save(
    conn: &Connection,
    path: &str,
    version: &str,
    text: &str,
    author: &str,
    what: &str,
) -> Result<i64, SaveError> {
    check_path(path)?;
    let text = text.replace("\r\n", "\n");
    if text.len() > MAX_FILE {
        return Err(anyhow::anyhow!("a handbook file can be {} KB at most", MAX_FILE / 1024).into());
    }
    // The version check and the next revision's number are read inside the transaction that
    // writes: read before it, two saves of one file at once both passed the check and took the
    // same number, and the later one replaced the earlier without the "newer version" refusal.
    crate::db::atomic(conn, |tx| save_in(tx, path, version, &text, author, what))
}

pub fn save_in(
    tx: &Connection,
    path: &str,
    version: &str,
    text: &str,
    author: &str,
    what: &str,
) -> Result<i64, SaveError> {
    let cur = read(tx, path).ok();
    match &cur {
        Some(c) if c.version() != version => return Err(SaveError::Stale),
        Some(c) if c.text == text => return Err(SaveError::Unchanged),
        None if text.trim().is_empty() => return Err(SaveError::Unchanged),
        _ => {}
    }
    let rev = cur.as_ref().map(|c| c.rev).unwrap_or(0) + 1;
    let now = now_ms();
    tx.execute(
        "INSERT INTO handbook_revs (path, rev, at, author, what, text) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![path, rev, now, author, what, text],
    )?;
    if text.trim().is_empty() {
        tx.execute("DELETE FROM handbook_files WHERE path = ?1", [path])?;
    } else {
        tx.execute(
            "INSERT INTO handbook_files (path, text, rev, updated_at, author, what) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (path) DO UPDATE SET text = ?2, bin = NULL, rev = ?3, updated_at = ?4, author = ?5, what = ?6",
            params![path, text, rev, now, author, what],
        )?;
    }
    Ok(rev)
}

pub fn revisions(conn: &Connection, path: &str, limit: i64) -> anyhow::Result<Vec<Rev>> {
    let mut st =
        conn.prepare("SELECT rev, at, author, what FROM handbook_revs WHERE path = ?1 ORDER BY rev DESC LIMIT ?2")?;
    let rows = st.query_map(params![path, limit], |r| {
        Ok(Rev { rev: r.get(0)?, at: r.get(1)?, author: r.get(2)?, what: r.get(3)? })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn revision_text(conn: &Connection, path: &str, rev: i64) -> anyhow::Result<Option<String>> {
    Ok(conn
        .query_row("SELECT text FROM handbook_revs WHERE path = ?1 AND rev = ?2", params![path, rev], |r| r.get(0))
        .optional()?)
}

/// Writes a binary file (an image) as a new revision, over whatever is there.
pub fn save_bin(conn: &Connection, path: &str, bytes: &[u8], author: &str, what: &str) -> anyhow::Result<i64> {
    check_path(path)?;
    if bytes.len() > MAX_BIN {
        bail!("a binary handbook file can be {} MB at most", MAX_BIN / 1024 / 1024);
    }
    // The next revision's number is read inside the transaction, as in `save`.
    crate::db::atomic(conn, |tx| save_bin_in(tx, path, bytes, author, what))
}

pub fn save_bin_in(tx: &Connection, path: &str, bytes: &[u8], author: &str, what: &str) -> anyhow::Result<i64> {
    let rev: i64 =
        tx.query_row("SELECT rev FROM handbook_files WHERE path = ?1", [path], |r| r.get(0)).optional()?.unwrap_or(0)
            + 1;
    let now = now_ms();
    tx.execute(
        "INSERT INTO handbook_revs (path, rev, at, author, what, text, bin) VALUES (?1, ?2, ?3, ?4, ?5, '', ?6)",
        params![path, rev, now, author, what, bytes],
    )?;
    tx.execute(
        "INSERT INTO handbook_files (path, text, bin, rev, updated_at, author, what) VALUES (?1, '', ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (path) DO UPDATE SET text = '', bin = ?2, rev = ?3, updated_at = ?4, author = ?5, what = ?6",
        params![path, bytes, rev, now, author, what],
    )?;
    Ok(rev)
}

/// Every file's bytes and a fingerprint of them all, for the copies on machines.
pub fn bundle(conn: &Connection) -> anyhow::Result<(String, Files)> {
    let mut st = conn.prepare("SELECT path, text, bin FROM handbook_files ORDER BY path")?;
    let files: Vec<(String, Vec<u8>)> = st
        .query_map([], |r| {
            let bin: Option<Vec<u8>> = r.get(2)?;
            Ok((r.get(0)?, bin.unwrap_or(r.get::<_, String>(1)?.into_bytes())))
        })?
        .collect::<Result<_, _>>()?;
    let mut h = Sha256::new();
    for (p, t) in &files {
        h.update(p.as_bytes());
        h.update([0]);
        h.update(t);
        h.update([0]);
    }
    Ok((crate::util::hex(&h.finalize()[..8]), files))
}

/// Writes the server's own copy of the files.
pub fn mirror(conn: &Connection, data_dir: &Path) -> anyhow::Result<()> {
    let (version, files) = bundle(conn)?;
    write_out(&server_dir(data_dir), &version, &files)
}

/// Brings the files in once, from the old ai-handbook checkout, when the handbook is still empty:
/// every text file of the tree, `.git` and dot files left out. Returns how many came in.
pub fn import(conn: &Connection, from: &Path) -> anyhow::Result<usize> {
    let have: i64 = conn.query_row("SELECT count(*) FROM handbook_revs", [], |r| r.get(0))?;
    if have > 0 || !from.is_dir() {
        return Ok(0);
    }
    let mut found = Vec::new();
    walk(from, from, &mut found)?;
    let mut n = 0;
    let what = "brought in from the ai-handbook repository";
    for (path, bytes) in found {
        let done = match String::from_utf8(bytes) {
            Ok(text) => save(conn, &path, "", &text, "import", what).is_ok(),
            Err(e) => save_bin(conn, &path, e.as_bytes(), "import", what).is_ok(),
        };
        if done {
            n += 1;
        } else {
            tracing::warn!("handbook import: {path} left out (too big?)");
        }
    }
    Ok(n)
}
