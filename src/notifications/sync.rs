//! The rusqlite versions of notifications's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::util::now_ms;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;

use super::*;

/// Keeps a notification. One with a tag replaces one with the same tag that nobody has read yet (as
/// pushes do).
pub fn store(c: &Connection, kind: &str, title: &str, body: &str, url: &str, tag: Option<&str>) -> anyhow::Result<()> {
    let now = now_ms();
    if let Some(tag) = tag {
        let n = c.execute(
            "UPDATE notifications SET at = ?2, kind = ?3, title = ?4, body = ?5, url = ?6
             WHERE tag = ?1 AND read_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM notification_reads r WHERE r.notification_id = notifications.id)",
            params![tag, now, kind, title, body, url],
        )?;
        if n > 0 {
            return Ok(());
        }
    }
    c.execute(
        "INSERT INTO notifications (at, kind, title, body, url, tag) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![now, kind, title, body, url, tag],
    )?;
    Ok(())
}

/// How many the person hasn't read.
pub fn unread(c: &Connection, person: i64) -> anyhow::Result<i64> {
    Ok(c.query_row(
        "SELECT count(*) FROM notifications n WHERE n.at > ?1
           AND NOT EXISTS (SELECT 1 FROM notification_reads r WHERE r.notification_id = n.id AND r.person_id = ?2)",
        params![cutoff(), person],
        |r| r.get(0),
    )?)
}

/// The newest first, those of the last 30 days, unread or not for the person.
pub fn list(c: &Connection, person: i64, limit: i64) -> anyhow::Result<Vec<Item>> {
    let mut st = c.prepare(
        "SELECT n.id, n.at, n.kind, n.title, n.body, n.url,
                NOT EXISTS (SELECT 1 FROM notification_reads r WHERE r.notification_id = n.id AND r.person_id = ?3)
         FROM notifications n WHERE n.at > ?1 ORDER BY n.at DESC, n.id DESC LIMIT ?2",
    )?;
    let rows = st.query_map(params![cutoff(), limit, person], |r| {
        Ok(Item {
            id: r.get(0)?,
            at: r.get(1)?,
            kind: r.get(2)?,
            title: r.get(3)?,
            body: r.get(4)?,
            url: r.get(5)?,
            unread: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Opening the bell reads them all, for the person who opened it: all up to `until`, the newest
/// the panel showed, so one that came in meanwhile stays new (04-11).
pub fn mark_read(c: &Connection, person: i64, until: i64) -> anyhow::Result<usize> {
    let now = now_ms();
    let n = c.execute(
        "INSERT OR IGNORE INTO notification_reads (notification_id, person_id, read_at)
         SELECT id, ?1, ?2 FROM notifications WHERE at > ?3 AND at <= ?4",
        params![person, now, cutoff(), until],
    )?;
    // The first reader's time, kept as before for the tag replacement and older readers.
    c.execute("UPDATE notifications SET read_at = ?1 WHERE read_at IS NULL AND at <= ?2", params![now, until])?;
    Ok(n)
}

/// Forgets those older than 30 days.
pub fn purge(c: &Connection) -> anyhow::Result<usize> {
    Ok(c.execute("DELETE FROM notifications WHERE at <= ?1", [cutoff()])?)
}
