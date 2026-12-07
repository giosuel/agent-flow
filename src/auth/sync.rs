//! The rusqlite versions of auth's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::util::{hash_secret, new_secret, now_ms};
use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, params};

use super::*;

pub fn link_row(r: &rusqlite::Row) -> rusqlite::Result<Link> {
    Ok(Link { purpose: r.get(0)?, person: r.get(1)?, made_by: r.get(2)?, expires_at: r.get(3)? })
}

/// Creates a token nobody approved in a browser: on the server itself, or in tests. See
/// [`create_token_by`].
pub fn create_token(
    conn: &Connection,
    kind: TokenKind,
    name: &str,
    project: Option<&str>,
) -> anyhow::Result<(i64, String)> {
    create_token_by(conn, kind, name, project, None)
}

/// Creates a token and returns `(id, secret)`. The secret is shown once and never stored.
/// A project token needs its project to exist. `approved_by` is the person who approved it: the
/// token goes when they're removed (see `people::remove`).
pub fn create_token_by(
    conn: &Connection,
    kind: TokenKind,
    name: &str,
    project: Option<&str>,
    approved_by: Option<i64>,
) -> anyhow::Result<(i64, String)> {
    let name = name.trim();
    if name.is_empty() {
        bail!("a token needs a name, e.g. the machine or project it's for");
    }
    // A machine, the consultant and a builder write under their token's name: one named like a
    // person would write as that person (the second review).
    if matches!(kind, TokenKind::Device | TokenKind::Admin | TokenKind::Builder)
        && crate::people::sync::name_owner(conn, name)?.is_some()
    {
        bail!("{name:?} is a person's name here; give the token another name");
    }
    let project_id = match (kind, project) {
        (TokenKind::Project, Some(slug)) => Some(
            conn.query_row("SELECT id FROM projects WHERE slug = ?1", [slug], |r| r.get::<_, i64>(0))
                .optional()?
                .with_context(|| format!("no project {slug:?}"))?,
        ),
        (TokenKind::Project, None) => bail!("a project token needs --project"),
        (_, Some(_)) => bail!("only project tokens belong to a project"),
        (_, None) => None,
    };
    let secret = new_secret(kind.prefix());
    conn.execute(
        "INSERT INTO tokens (kind, name, project_id, hash, created_at, hint, approved_by)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            kind.as_str(),
            name,
            project_id,
            hash_secret(&secret),
            now_ms(),
            &secret[secret.len() - 4..],
            approved_by
        ],
    )?;
    let id = conn.last_insert_rowid();
    // Asked after the token is there, not before: a removal that came first is seen here, and one
    // that comes later finds the token and revokes it. Asking first leaves a gap between the two.
    if let Some(p) = approved_by {
        let there: bool =
            conn.query_row("SELECT EXISTS (SELECT 1 FROM people WHERE id = ?1 AND removed_at IS NULL)", [p], |r| {
                r.get(0)
            })?;
        if !there {
            conn.execute("DELETE FROM tokens WHERE id = ?1", [id])?;
            bail!("the person who approved this was removed; nothing was made");
        }
    }
    Ok((id, secret))
}

/// [`create_token_by`] for what a person does in a browser (approving a request, Rotate, a new
/// project): the token is theirs to answer for, and it isn't made when they were removed, signed
/// out or set up again while the request was under way (see [`require_standing`]).
pub fn create_token_as(
    conn: &Connection,
    kind: TokenKind,
    name: &str,
    project: Option<&str>,
    by: &Actor,
) -> anyhow::Result<(i64, String)> {
    let (id, secret) = create_token_by(conn, kind, name, project, by.person())?;
    if let Err(e) = require_standing(conn, by) {
        conn.execute("DELETE FROM tokens WHERE id = ?1", [id])?;
        return Err(e);
    }
    Ok((id, secret))
}

pub fn list_tokens(conn: &Connection) -> anyhow::Result<Vec<TokenInfo>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, t.kind, t.name, p.slug, t.created_at, t.last_used_at, t.last_used_from, t.revoked_at, t.hint,
                CASE WHEN a.id IS NULL THEN NULL
                     ELSE COALESCE(a.username, CASE WHEN a.admin THEN 'the admin' ELSE 'person ' || a.id END) END
         FROM tokens t LEFT JOIN projects p ON p.id = t.project_id LEFT JOIN people a ON a.id = t.approved_by
         ORDER BY t.id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(TokenInfo {
            id: r.get(0)?,
            kind: r.get(1)?,
            name: r.get(2)?,
            project: r.get(3)?,
            created_at: r.get(4)?,
            last_used_at: r.get(5)?,
            last_used_from: r.get(6)?,
            revoked_at: r.get(7)?,
            hint: r.get(8)?,
            approved_by: r.get(9)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn revoke_token(conn: &Connection, id: i64) -> anyhow::Result<bool> {
    let n =
        conn.execute("UPDATE tokens SET revoked_at = ?1 WHERE id = ?2 AND revoked_at IS NULL", params![now_ms(), id])?;
    // A builder's open connection ends with its token (it was only checked when it connected).
    if n == 1
        && let Ok((kind, name)) = conn.query_row("SELECT kind, name FROM tokens WHERE id = ?1", [id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        && kind == "builder"
    {
        crate::builders::hub().drop_builder(&name);
    }
    Ok(n == 1)
}

/// Looks up a bearer token and records where it was used from.
#[cfg(test)]
pub fn token_actor(conn: &Connection, secret: &str, from: &str) -> anyhow::Result<Option<Actor>> {
    Ok(token_lookup(conn, secret, from)?.map(|(a, _)| a))
}

/// Like `token_actor`, and also says where else the token was used in the last ten minutes, if
/// that was another address: a copied token, most likely (the owner, 2026-11-07: "alert when a
/// token is used from two places").
pub fn token_lookup(conn: &Connection, secret: &str, from: &str) -> anyhow::Result<Option<(Actor, Option<String>)>> {
    type Row = (i64, String, String, Option<i64>, Option<String>, Option<i64>, Option<String>);
    let row: Option<Row> = conn
        .query_row(
            "SELECT t.id, t.kind, t.name, t.project_id, p.slug, t.last_used_at, t.last_used_from
             FROM tokens t LEFT JOIN projects p ON p.id = t.project_id
             WHERE t.hash = ?1 AND t.revoked_at IS NULL",
            [hash_secret(secret)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .optional()?;
    let Some((id, kind, name, project_id, slug, last_at, last_from)) = row else { return Ok(None) };
    let now = now_ms();
    let elsewhere = match (last_at, last_from) {
        (Some(at), Some(prev)) if now - at < TWO_PLACES_MS && prev != from => Some(prev),
        _ => None,
    };
    conn.execute("UPDATE tokens SET last_used_at = ?1, last_used_from = ?2 WHERE id = ?3", params![now, from, id])?;
    let actor = match kind.as_str() {
        "device" => Actor::Device { token_id: id, name },
        "admin" => Actor::Admin { token_id: id, name },
        "builder" => Actor::Builder { token_id: id, name },
        "project" => Actor::Project {
            token_id: id,
            project_id: project_id.context("project token without a project")?,
            slug: slug.unwrap_or_default(),
        },
        other => bail!("token {id} has an unknown kind {other:?}"),
    };
    Ok(Some((actor, elsewhere)))
}

/// Creates a one-time link secret, valid for `minutes`.
pub fn create_login_link(
    conn: &Connection,
    purpose: &str,
    person: Option<i64>,
    made_by: Option<i64>,
    minutes: i64,
) -> anyhow::Result<String> {
    // The prefix lets the log's redaction recognise it anywhere.
    let secret = new_secret("af_lnk_");
    let now = now_ms();
    conn.execute(
        "INSERT INTO login_links (hash, purpose, created_at, expires_at, person_id, made_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![hash_secret(&secret), purpose, now, now + minutes * 60_000, person, made_by],
    )?;
    Ok(secret)
}

/// A link that still works, without using it up.
pub fn peek_login_link(conn: &Connection, secret: &str) -> anyhow::Result<Option<Link>> {
    Ok(conn
        .query_row(
            "SELECT purpose, person_id, made_by, expires_at FROM login_links
             WHERE hash = ?1 AND used_at IS NULL AND expires_at > ?2",
            params![hash_secret(secret), now_ms()],
            link_row,
        )
        .optional()?)
}

/// Uses up a link. None if it's unknown, expired or already used.
pub fn consume_login_link(conn: &Connection, secret: &str) -> anyhow::Result<Option<Link>> {
    let now = now_ms();
    Ok(conn
        .query_row(
            "UPDATE login_links SET used_at = ?1 WHERE hash = ?2 AND used_at IS NULL AND expires_at > ?1
             RETURNING purpose, person_id, made_by, expires_at",
            params![now, hash_secret(secret)],
            link_row,
        )
        .optional()?)
}

/// Starts a person's browser session and returns the cookie secret.
pub fn create_session(
    conn: &Connection,
    person: i64,
    method: &str,
    limits: &SessionLimits,
    user_agent: Option<&str>,
    ip: Option<&str>,
) -> anyhow::Result<String> {
    let secret = new_secret("af_ses_");
    let now = now_ms();
    conn.execute(
        "INSERT INTO web_sessions (hash, method, created_at, last_seen_at, expires_at, user_agent, ip, person_id)
         VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6, ?7)",
        params![hash_secret(&secret), method, now, now + limits.max_ms, user_agent, ip, person],
    )?;
    Ok(secret)
}

/// Looks up a session cookie. Ends sessions that were idle too long.
pub fn session_actor(conn: &Connection, secret: &str, limits: &SessionLimits) -> anyhow::Result<Option<Actor>> {
    let now = now_ms();
    let row = conn
        .query_row(
            "SELECT s.id, s.method, s.last_seen_at, p.id, p.admin, p.username IS NOT NULL AND p.icon != '',
                    COALESCE(p.username, CASE WHEN p.admin THEN 'the admin' ELSE 'person ' || p.id END)
             FROM web_sessions s
             JOIN people p ON p.id = s.person_id AND p.removed_at IS NULL
             WHERE s.hash = ?1 AND s.revoked_at IS NULL AND s.expires_at > ?2",
            params![hash_secret(secret), now],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, bool>(5)?,
                    r.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((id, method, last_seen, person, admin, ready, name)) = row else { return Ok(None) };
    if now - last_seen > limits.idle_ms {
        conn.execute("UPDATE web_sessions SET revoked_at = ?1 WHERE id = ?2", params![now, id])?;
        return Ok(None);
    }
    // One write a minute is enough to keep the idle clock honest.
    if now - last_seen > 60_000 {
        conn.execute("UPDATE web_sessions SET last_seen_at = ?1 WHERE id = ?2", params![now, id])?;
    }
    Ok(Some(Actor::Owner { session_id: id, method, person, admin: admin != 0, ready, name }))
}

/// Whether a session still stands: not signed out, not expired, not idle for too long, its person
/// not removed. For what outlives the request that checked the cookie (the Log's live stream);
/// asking doesn't count as being there, so a tab left open ends with the idle limit.
pub fn session_alive(conn: &Connection, session_id: i64, limits: &SessionLimits) -> anyhow::Result<bool> {
    let now = now_ms();
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM web_sessions s JOIN people p ON p.id = s.person_id AND p.removed_at IS NULL
                        WHERE s.id = ?1 AND s.revoked_at IS NULL AND s.expires_at > ?2 AND s.last_seen_at >= ?3)",
        params![session_id, now, now - limits.idle_ms],
        |r| r.get(0),
    )?)
}

/// [`create_login_link`] for a link a person makes in Settings (a device link, an invite), with
/// its row id. A link is a way in without a passkey, so none is made for someone removed, signed
/// out or set up again while they asked (see [`require_standing`]).
pub fn create_login_link_as(
    conn: &Connection,
    purpose: &str,
    person: Option<i64>,
    by: &Actor,
    minutes: i64,
) -> anyhow::Result<(String, i64)> {
    let secret = create_login_link(conn, purpose, person, by.person(), minutes)?;
    let id = conn.last_insert_rowid();
    if let Err(e) = require_standing(conn, by) {
        // The table's key is the hash: the row id is its rowid.
        conn.execute("DELETE FROM login_links WHERE rowid = ?1", [id])?;
        return Err(e);
    }
    Ok((secret, id))
}

/// Refuses what a person in a browser started when they were removed, signed out or set up again
/// since their cookie was checked. The cookie is checked when a request comes in, and what the
/// request makes for them (a token, a setup code, a link) is written later: a removal in between has
/// already revoked everything it found. Call it after that write, in the same database call: a
/// removal that came first is seen here, and a later one finds what was written. Anyone else (a
/// token, the server itself) passes.
pub fn require_standing(conn: &Connection, by: &Actor) -> anyhow::Result<()> {
    let Actor::Owner { session_id, person, .. } = by else { return Ok(()) };
    let stands: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM web_sessions s JOIN people p ON p.id = s.person_id AND p.removed_at IS NULL
                        WHERE s.id = ?1 AND s.person_id = ?2 AND s.revoked_at IS NULL)",
        params![session_id, person],
        |r| r.get(0),
    )?;
    if !stands {
        bail!("you were signed out or removed while this was under way; nothing was made");
    }
    Ok(())
}

pub fn end_session(conn: &Connection, session_id: i64) -> anyhow::Result<()> {
    conn.execute(
        "UPDATE web_sessions SET revoked_at = ?1 WHERE id = ?2 AND revoked_at IS NULL",
        params![now_ms(), session_id],
    )?;
    Ok(())
}
