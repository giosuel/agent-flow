//! The rusqlite versions of people's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::util::now_ms;
use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use webauthn_rs::prelude::Uuid;

use super::*;

/// Whose name this is or was: every username a person ever had stays theirs, renamed or removed
/// (the second review), since authors are kept as text.
pub fn name_owner(conn: &Connection, name: &str) -> anyhow::Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT person_id FROM people_names WHERE name = ?1
             UNION SELECT id FROM people WHERE username = ?1 COLLATE NOCASE LIMIT 1",
            [name.trim()],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn row(r: &rusqlite::Row) -> rusqlite::Result<Person> {
    Ok(Person {
        id: r.get(0)?,
        username: r.get(1)?,
        email: r.get(2)?,
        icon: r.get(3)?,
        admin: r.get::<_, i64>(4)? != 0,
        invited_by: r.get(5)?,
        created_at: r.get(6)?,
    })
}

/// A person who hasn't been removed.
pub fn get(conn: &Connection, id: i64) -> anyhow::Result<Option<Person>> {
    Ok(conn
        .query_row(&format!("SELECT {COLUMNS} FROM people WHERE id = ?1 AND removed_at IS NULL"), [id], row)
        .optional()?)
}

pub fn by_username(conn: &Connection, username: &str) -> anyhow::Result<Option<Person>> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM people WHERE username = ?1 COLLATE NOCASE AND removed_at IS NULL"),
            [username.trim()],
            row,
        )
        .optional()?)
}

/// Everyone on this AgentFlow, the admin first.
pub fn list(conn: &Connection) -> anyhow::Result<Vec<Person>> {
    let mut stmt =
        conn.prepare(&format!("SELECT {COLUMNS} FROM people WHERE removed_at IS NULL ORDER BY admin DESC, id"))?;
    let rows = stmt.query_map([], row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn admin(conn: &Connection) -> anyhow::Result<Option<Person>> {
    Ok(conn
        .query_row(&format!("SELECT {COLUMNS} FROM people WHERE admin = 1 AND removed_at IS NULL"), [], row)
        .optional()?)
}

/// Adds a person: the admin (only while there's none) or someone the admin invited.
pub fn create(conn: &Connection, admin: bool, invited_by: Option<i64>, webauthn_id: Uuid) -> anyhow::Result<i64> {
    if admin && self::admin(conn)?.is_some() {
        bail!("this AgentFlow already has an admin");
    }
    conn.execute(
        "INSERT INTO people (admin, webauthn_id, invited_by, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![admin as i64, webauthn_id.to_string(), invited_by, now_ms()],
    )?;
    Ok(conn.last_insert_rowid())
}

/// The person's WebAuthn user handle; made the first time it's needed.
pub fn webauthn_id(conn: &Connection, id: i64) -> anyhow::Result<Uuid> {
    let stored: String = conn
        .query_row("SELECT webauthn_id FROM people WHERE id = ?1", [id], |r| r.get(0))
        .optional()?
        .context("no such person")?;
    if let Ok(u) = Uuid::parse_str(&stored) {
        return Ok(u);
    }
    let u = Uuid::new_v4();
    conn.execute("UPDATE people SET webauthn_id = ?1 WHERE id = ?2", params![u.to_string(), id])?;
    Ok(u)
}

/// Setting AgentFlow up again when the admin lost their passkeys (D-274): the admin's passkeys go,
/// their browsers are signed out, and whatever someone holding one of those browsers could have
/// left behind goes too: their unused links (device links, invites), their devices' push
/// subscriptions (the security review) and the tokens they approved (the second review). Their
/// profile, projects, records and the other people stay. Returns how many passkeys and browsers
/// went.
pub fn reset_admin(conn: &Connection, admin_id: i64) -> anyhow::Result<(usize, usize)> {
    let keys = conn.execute("DELETE FROM passkeys WHERE person_id = ?1", [admin_id])?;
    let browsers = cut_off(conn, admin_id)?;
    Ok((keys, browsers))
}

/// The working tokens a person approved that stop when they're removed or set up again: what the
/// Remove confirmation and `flow server setup` name.
pub fn tokens_to_cut(conn: &Connection, id: i64) -> anyhow::Result<Vec<crate::auth::TokenInfo>> {
    let ids: Vec<i64> = conn
        .prepare("SELECT id FROM tokens WHERE approved_by = ?1 AND revoked_at IS NULL")?
        .query_map([id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let all = crate::auth::sync::list_tokens(conn)?;
    Ok(all.into_iter().filter(|t| ids.contains(&t.id) && CUT_OFF_KINDS.contains(&t.kind.as_str())).collect())
}

/// Signs a person out everywhere and voids what could bring them back without a passkey: their
/// sessions, their unused links (for them or made by them), their push subscriptions, and what
/// they approved (the second review): the tokens, the requests still waiting from the machines
/// they connected, results not fetched yet, and their unused setup codes.
pub fn cut_off(conn: &Connection, id: i64) -> anyhow::Result<usize> {
    let now = now_ms();
    let tokens = tokens_to_cut(conn, id)?;
    for t in &tokens {
        // Through revoke_token: a builder's open connection ends with its token.
        crate::auth::sync::revoke_token(conn, t.id)?;
    }
    let why = "the person who approved it was removed or set up again";
    for t in tokens.iter().filter(|t| t.kind == "device") {
        conn.execute(
            "UPDATE approvals SET state = 'denied', error = ?1, decided_at = ?2
             WHERE state = 'pending' AND requested_by = ?3",
            params![why, now, t.name],
        )?;
    }
    // Only results that hold a token: an import or a project they added is done,
    // and saying "failed" to the terminal that asked would be wrong.
    conn.execute(
        "UPDATE approvals SET state = 'failed', error = ?1, result = NULL
         WHERE decided_by = ?2 AND result IS NOT NULL
           AND action IN ('connect', 'token_create', 'token_rotate', 'project_create', 'builder_create')",
        params![why, id],
    )?;
    conn.execute(
        "UPDATE setup_codes SET used_at = ?1, used_by = 'nobody: its maker was removed'
         WHERE made_by = ?2 AND used_at IS NULL",
        params![now, id],
    )?;
    let browsers = conn.execute(
        "UPDATE web_sessions SET revoked_at = ?1 WHERE person_id = ?2 AND revoked_at IS NULL",
        params![now, id],
    )?;
    conn.execute(
        "UPDATE login_links SET used_at = ?1 WHERE used_at IS NULL AND (person_id = ?2 OR made_by = ?2)",
        params![now, id],
    )?;
    conn.execute("DELETE FROM push_subscriptions WHERE person_id = ?1", [id])?;
    Ok(browsers)
}

/// The admin removes someone (the security review: there was no way to): they can't sign in any
/// more, everything that could let them back in goes, and their name stays on what they did (it
/// isn't given to anyone else). The admin can't be removed; `setup` makes them anew instead.
pub fn remove(conn: &Connection, id: i64) -> anyhow::Result<()> {
    let p = get(conn, id)?.context("no such person")?;
    if p.admin {
        bail!("the admin can't be removed; `sudo flow server setup` makes the admin anew");
    }
    conn.execute("DELETE FROM passkeys WHERE person_id = ?1", [id])?;
    cut_off(conn, id)?;
    conn.execute("UPDATE people SET removed_at = ?1 WHERE id = ?2", params![now_ms(), id])?;
    Ok(())
}

/// How many passkeys and signed-in browsers a person has, for the setup command's warning.
pub fn counts(conn: &Connection, id: i64) -> anyhow::Result<(i64, i64)> {
    let keys = conn.query_row("SELECT count(*) FROM passkeys WHERE person_id = ?1", [id], |r| r.get(0))?;
    let browsers = conn.query_row(
        "SELECT count(*) FROM web_sessions WHERE person_id = ?1 AND revoked_at IS NULL AND expires_at > ?2",
        params![id, now_ms()],
        |r| r.get(0),
    )?;
    Ok((keys, browsers))
}

/// Sets a person's username, email and icon (the first sign-in, Settings › Profile).
pub fn set_profile(conn: &Connection, id: i64, username: &str, email: &str, icon: &str) -> anyhow::Result<()> {
    let username = check_username(username)?;
    let email = check_email(email)?;
    if !crate::web::avatars::is_avatar(icon) {
        bail!("pick one of the icons");
    }
    // Only a change of name is checked against projects and tokens: someone whose name clashes
    // already (from before these checks) still changes their icon or email.
    let current: Option<String> =
        conn.query_row("SELECT username FROM people WHERE id = ?1", [id], |r| r.get(0)).optional()?.flatten();
    let renamed = current.as_deref() != Some(username.as_str());
    // A project's agent signs with the project's slug: a person of the same name would be mistaken
    // for it.
    let project: Option<i64> = conn
        .query_row("SELECT id FROM projects WHERE slug = ?1 COLLATE NOCASE", [&username], |r| r.get(0))
        .optional()?;
    if renamed && project.is_some() {
        bail!("{username:?} is a project's name; pick another");
    }
    if by_username(conn, &username)?.is_some_and(|p| p.id != id) {
        bail!("someone here is already called {username:?}");
    }
    // A name someone had before (they renamed themselves, or were removed) is on what they did:
    // only they take it again.
    if sync::name_owner(conn, &username)?.is_some_and(|p| p != id) {
        bail!("{username:?} was someone's name here before; pick another");
    }
    // A machine, the consultant and a builder write under their token's name, and what they
    // wrote keeps it after the token is revoked: a revoked token's name isn't free either.
    let token: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM tokens WHERE kind IN ('device', 'admin', 'builder')
                        AND name = ?1 COLLATE NOCASE)",
        [&username],
        |r| r.get(0),
    )?;
    if renamed && token {
        bail!("{username:?} is a token's name; pick another");
    }
    let n = conn.execute(
        "UPDATE people SET username = ?1, email = ?2, icon = ?3 WHERE id = ?4 AND removed_at IS NULL",
        params![username, email, icon, id],
    )?;
    if n == 1 {
        conn.execute("INSERT OR IGNORE INTO people_names (name, person_id) VALUES (?1, ?2)", params![username, id])?;
    }
    Ok(())
}
