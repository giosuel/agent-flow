//! The bell at the top (the owner, 2026-11-17: "a notification overlay that stores incoming
//! notifications … like youtube, so when the user opens the notifications on the desktop or phone,
//! they are all marked as read and the badge goes away"). Every notification AgentFlow sends is
//! kept here, whether or not a device got it as a push; they're kept for 30 days. Each person reads
//! them for themselves (D-270): the read marks are theirs.

use serde::Serialize;

use crate::q;
use crate::sql::Conn;
use crate::util::now_ms;

pub const KEEP_DAYS: i64 = 30;

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub id: i64,
    pub at: i64,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub url: String,
    pub unread: bool,
}

/// Keeps a notification. One with a tag replaces one with the same tag that nobody has read yet (as
/// pushes do).
pub async fn store(
    c: &mut Conn,
    kind: &str,
    title: &str,
    body: &str,
    url: &str,
    tag: Option<&str>,
) -> anyhow::Result<()> {
    let now = now_ms();
    if let Some(tag) = tag {
        let n = q!(
            "UPDATE notifications SET at = ?2, kind = ?3, title = ?4, body = ?5, url = ?6
             WHERE tag = ?1 AND read_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM notification_reads r WHERE r.notification_id = notifications.id)",
            tag,
            now,
            kind,
            title,
            body,
            url
        )
        .exec(c)
        .await?;
        if n > 0 {
            return Ok(());
        }
    }
    q!(
        "INSERT INTO notifications (at, kind, title, body, url, tag) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        now,
        kind,
        title,
        body,
        url,
        tag
    )
    .exec(c)
    .await?;
    Ok(())
}

/// How many the person hasn't read.
pub async fn unread(c: &mut Conn, person: i64) -> anyhow::Result<i64> {
    q!(
        "SELECT count(*) FROM notifications n WHERE n.at > ?1
           AND NOT EXISTS (SELECT 1 FROM notification_reads r WHERE r.notification_id = n.id AND r.person_id = ?2)",
        cutoff(),
        person
    )
    .one(c)
    .await
}

/// The newest first, those of the last 30 days, unread or not for the person.
pub async fn list(c: &mut Conn, person: i64, limit: i64) -> anyhow::Result<Vec<Item>> {
    let rows = q!(
        "SELECT n.id, n.at, n.kind, n.title, n.body, n.url,
                NOT EXISTS (SELECT 1 FROM notification_reads r WHERE r.notification_id = n.id AND r.person_id = ?3)
         FROM notifications n WHERE n.at > ?1 ORDER BY n.at DESC, n.id DESC LIMIT ?2",
        cutoff(),
        limit,
        person
    )
    .rows(c)
    .await
    .map(|v| {
        v.into_iter().map(|r| -> anyhow::Result<_> {
            let r = &r;
            Ok(Item {
                id: r.get(0)?,
                at: r.get(1)?,
                kind: r.get(2)?,
                title: r.get(3)?,
                body: r.get(4)?,
                url: r.get(5)?,
                unread: r.get(6)?,
            })
        })
    })?;
    rows.collect::<Result<_, _>>()
}

/// Opening the bell reads them all, for the person who opened it: all up to `until`, the newest
/// the panel showed, so one that came in meanwhile stays new (04-11).
pub async fn mark_read(c: &mut Conn, person: i64, until: i64) -> anyhow::Result<usize> {
    let now = now_ms();
    let n = q!(
        "INSERT INTO notification_reads (notification_id, person_id, read_at)
         SELECT id, ?1, ?2 FROM notifications WHERE at > ?3 AND at <= ?4 ON CONFLICT DO NOTHING",
        person,
        now,
        cutoff(),
        until
    )
    .exec(c)
    .await?;
    // The first reader's time, kept as before for the tag replacement and older readers.
    q!("UPDATE notifications SET read_at = ?1 WHERE read_at IS NULL AND at <= ?2", now, until).exec(c).await?;
    Ok(n as usize)
}

/// Forgets those older than 30 days.
pub async fn purge(c: &mut Conn) -> anyhow::Result<usize> {
    Ok(q!("DELETE FROM notifications WHERE at <= ?1", cutoff()).exec(c).await? as usize)
}

fn cutoff() -> i64 {
    now_ms() - KEEP_DAYS * 86_400_000
}

#[cfg(test)]
mod tests {
    use crate::db::Db;
    use crate::q;

    #[tokio::test]
    async fn kept_replaced_by_tag_and_read_all_at_once() {
        let db = Db::open_memory();
        db.run(async |c| {
            let me = crate::people::create(c, true, None, webauthn_rs::prelude::Uuid::new_v4()).await?;
            let mira = crate::people::create(c, false, Some(me), webauthn_rs::prelude::Uuid::new_v4()).await?;
            super::store(c, "question", "Q-1 asked", "", "/p/x/Q-1", Some("q1")).await?;
            super::store(c, "question", "Q-1 asked again", "", "/p/x/Q-1", Some("q1")).await?;
            super::store(c, "build", "Build ready", "", "", None).await?;
            assert_eq!(super::unread(c, me).await?, 2, "the tag replaced the unread one");
            assert_eq!(super::list(c, me, 10).await?[1].title, "Q-1 asked again");
            assert_eq!(super::mark_read(c, me, i64::MAX).await?, 2);
            assert_eq!(super::unread(c, me).await?, 0);
            assert!(super::list(c, me, 10).await?.iter().all(|i| !i.unread));
            assert_eq!(super::unread(c, mira).await?, 2, "each reads for themselves");
            super::store(c, "question", "Q-1 asked a third time", "", "/p/x/Q-1", Some("q1")).await?;
            assert_eq!(super::unread(c, me).await?, 1, "read by someone: a new one, not a replacement");
            q!("UPDATE notifications SET at = 0").exec(c).await?;
            assert_eq!(super::purge(c).await?, 3);
            Ok(())
        })
        .await
        .unwrap();
    }
}
