//! Who is asking. Every request carries one identity: a person in a browser (the admin or someone
//! they invited; still called the owner in the code, since everyone has the owner's rights apart
//! from inviting, D-272), one of the owner's devices, a project's agent, or the consultant
//! (admin). There is no anonymous access to anything but the sign-in pages and static files.

use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::util::{hash_secret, new_secret, now_ms};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actor {
    /// A person in a browser. `method` is how the session started: `passkey` or `link`.
    Owner {
        session_id: i64,
        method: String,
        /// Who: a row of `people`.
        person: i64,
        /// The first person, who invites the others.
        admin: bool,
        /// Their username, email and icon are set (the first sign-in's step 2).
        ready: bool,
        /// Their username (or a stand-in until they pick one): what they do is recorded with it
        /// (D-272).
        name: String,
    },
    /// One of the owner's machines: the CLI, flow run.
    Device {
        token_id: i64,
        name: String,
    },
    /// A project's agent. It may change its own project and read everything else.
    Project {
        token_id: i64,
        project_id: i64,
        slug: String,
    },
    /// The consultant: may change anything, but never press the owner's buttons.
    Admin {
        token_id: i64,
        name: String,
    },
    /// A builder's daemon (`agentflow-builder`): connects as that builder and nothing else.
    Builder {
        token_id: i64,
        name: String,
    },
    /// AgentFlow itself: pollers, scheduled jobs, the local CLI working on the database.
    System(&'static str),
    Anonymous,
}

impl Actor {
    pub fn kind(&self) -> &'static str {
        match self {
            Actor::Owner { .. } => "owner",
            Actor::Device { .. } => "device",
            Actor::Project { .. } => "project",
            Actor::Admin { .. } => "admin",
            Actor::Builder { .. } => "builder",
            Actor::System(_) => "system",
            Actor::Anonymous => "anonymous",
        }
    }

    pub fn name(&self) -> String {
        match self {
            Actor::Owner { name, .. } => name.clone(),
            Actor::Device { name, .. } | Actor::Admin { name, .. } | Actor::Builder { name, .. } => name.clone(),
            Actor::Project { slug, .. } => slug.clone(),
            Actor::System(what) => (*what).into(),
            Actor::Anonymous => "anonymous".into(),
        }
    }

    /// The token behind a device, agent or consultant.
    pub fn token_id(&self) -> Option<i64> {
        match self {
            Actor::Device { token_id, .. }
            | Actor::Project { token_id, .. }
            | Actor::Admin { token_id, .. }
            | Actor::Builder { token_id, .. } => Some(*token_id),
            _ => None,
        }
    }

    pub fn project(&self) -> Option<&str> {
        match self {
            Actor::Project { slug, .. } => Some(slug),
            _ => None,
        }
    }

    pub fn is_owner(&self) -> bool {
        matches!(self, Actor::Owner { .. })
    }

    /// The person in the browser, if it's one.
    pub fn person(&self) -> Option<i64> {
        match self {
            Actor::Owner { person, .. } => Some(*person),
            _ => None,
        }
    }

    /// Only the admin invites people (D-273); everything else is the same for everyone (D-272).
    pub fn require_admin(&self) -> Result<(), Forbidden> {
        match self {
            Actor::Owner { admin: true, .. } => Ok(()),
            _ => Err(Forbidden("only the admin can do this")),
        }
    }

    /// Owner-only actions (merge, push a tag, new project, settings) need a real browser session.
    /// No token can do them, not even the consultant's.
    pub fn require_owner(&self) -> Result<(), Forbidden> {
        if self.is_owner() { Ok(()) } else { Err(Forbidden("only the owner can do this in the browser")) }
    }

    /// May this identity change records of `project_id` through MCP or the API? The one place
    /// that decides it. The owner works through the pages (answers, buttons, feedback), which
    /// check `require_owner` themselves; agents' records are read-only to them there.
    pub fn can_write_project(&self, project_id: i64) -> bool {
        match self {
            Actor::Admin { .. } | Actor::System(_) => true,
            Actor::Project { project_id: own, .. } => *own == project_id,
            Actor::Owner { .. } | Actor::Device { .. } | Actor::Builder { .. } | Actor::Anonymous => false,
        }
    }

    /// The owner's display line in the header, e.g. "giosuel · passkey".
    pub fn label(&self) -> String {
        match self {
            Actor::Owner { method, .. } => match method.as_str() {
                "passkey" => "signed in with a passkey".into(),
                _ => "signed in with a one-time link".into(),
            },
            other => format!("{} · {}", other.name(), other.kind()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Forbidden(pub &'static str);

impl std::fmt::Display for Forbidden {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Forbidden {}

// ---------------------------------------------------------------------------------------------
// API tokens

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Device,
    Project,
    Admin,
    Builder,
}

impl TokenKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TokenKind::Device => "device",
            TokenKind::Project => "project",
            TokenKind::Admin => "admin",
            TokenKind::Builder => "builder",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            TokenKind::Device => "af_dev_",
            TokenKind::Project => "af_prj_",
            TokenKind::Admin => "af_adm_",
            TokenKind::Builder => "af_bld_",
        }
    }
}

impl std::str::FromStr for TokenKind {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> anyhow::Result<Self> {
        Ok(match s {
            "device" => TokenKind::Device,
            "project" => TokenKind::Project,
            "admin" => TokenKind::Admin,
            "builder" => TokenKind::Builder,
            _ => bail!("token kind must be device, project, admin or builder"),
        })
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TokenInfo {
    pub id: i64,
    pub kind: String,
    pub name: String,
    pub project: Option<String>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub last_used_from: Option<String>,
    pub revoked_at: Option<i64>,
    /// Its last four characters ("" for tokens made before they were kept).
    pub hint: String,
    /// The person who approved it, by name; None for tokens from before that was kept, and for
    /// those made on the server itself.
    pub approved_by: Option<String>,
}

impl TokenInfo {
    /// "the machine viber@mothman", "the project vinculum": what stops working with it.
    pub fn whose(&self) -> String {
        match (self.kind.as_str(), &self.project) {
            ("project", Some(slug)) => format!("the project {slug}"),
            ("device", _) => format!("the machine {}", self.name),
            ("builder", _) => format!("the builder {}", self.name),
            (kind, _) => format!("the {kind} token \"{}\"", self.name),
        }
    }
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

/// A token used from two addresses within this long is in two places at once.
pub const TWO_PLACES_MS: i64 = 10 * 60_000;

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

// ---------------------------------------------------------------------------------------------
// One-time links and browser sessions

/// Setup, device and sign-in links work for 15 minutes; an invite for 7 days.
pub const LINK_MINUTES: i64 = 15;
pub const INVITE_MINUTES: i64 = 7 * 24 * 60;

/// What a one-time link does (D-273, D-274).
pub mod purpose {
    /// Makes the admin, or makes the admin anew when they lost their passkeys.
    pub const SETUP: &str = "setup";
    /// Someone new, invited by the admin.
    pub const INVITE: &str = "invite";
    /// A passkey for a new device, for the person the link names.
    pub const DEVICE: &str = "device";
    /// Signs the person it names in (tests, and links from before people).
    pub const SIGNIN: &str = "signin";
}

/// A one-time link, read without using it up (the page a link opens) or as it's used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub purpose: String,
    /// The person it signs in; None for someone new (setup without an admin, an invite).
    pub person: Option<i64>,
    pub made_by: Option<i64>,
    pub expires_at: i64,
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

fn link_row(r: &rusqlite::Row) -> rusqlite::Result<Link> {
    Ok(Link { purpose: r.get(0)?, person: r.get(1)?, made_by: r.get(2)?, expires_at: r.get(3)? })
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

pub struct SessionLimits {
    pub idle_ms: i64,
    pub max_ms: i64,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn limits() -> SessionLimits {
        SessionLimits { idle_ms: 60 * 60_000, max_ms: 24 * 60 * 60_000 }
    }

    #[test]
    fn token_lifecycle() {
        let db = Db::open_memory();
        db.call_blocking(|c| {
            c.execute("INSERT INTO projects (slug, name, created_at) VALUES ('vinculum', 'Vinculum', 0)", [])?;
            assert!(create_token(c, TokenKind::Project, "vinculum agent", None).is_err());
            assert!(create_token(c, TokenKind::Project, "x", Some("nope")).is_err());
            assert!(create_token(c, TokenKind::Device, "x", Some("vinculum")).is_err());

            let (id, secret) = create_token(c, TokenKind::Project, "vinculum agent", Some("vinculum"))?;
            let actor = token_actor(c, &secret, "10.0.8.2")?.unwrap();
            assert_eq!(actor.project(), Some("vinculum"));
            assert!(actor.can_write_project(1));
            assert!(!actor.can_write_project(2));
            assert!(actor.require_owner().is_err());
            assert!(token_actor(c, "af_prj_wrong", "x")?.is_none());

            let info = list_tokens(c)?;
            assert_eq!(info[0].last_used_from.as_deref(), Some("10.0.8.2"));
            assert!(revoke_token(c, id)?);
            assert!(token_actor(c, &secret, "x")?.is_none());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn login_links_work_once() {
        let db = Db::open_memory();
        db.call_blocking(|c| {
            let link = create_login_link(c, purpose::SIGNIN, None, None, LINK_MINUTES)?;
            assert_eq!(peek_login_link(c, &link)?.map(|l| l.purpose).as_deref(), Some("signin"), "peeking keeps it");
            assert_eq!(consume_login_link(c, &link)?.map(|l| l.purpose).as_deref(), Some("signin"));
            assert_eq!(consume_login_link(c, &link)?, None);
            assert_eq!(peek_login_link(c, &link)?, None, "used up");
            c.execute("UPDATE login_links SET used_at = NULL, expires_at = 0", [])?;
            assert_eq!(consume_login_link(c, &link)?, None, "expired");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn sessions_expire_when_idle() {
        let db = Db::open_memory();
        db.call_blocking(|c| {
            let p = crate::people::create(c, true, None, webauthn_rs::prelude::Uuid::new_v4())?;
            let s = create_session(c, p, "link", &limits(), Some("test"), None)?;
            assert!(matches!(session_actor(c, &s, &limits())?, Some(Actor::Owner { admin: true, .. })));
            let Some(Actor::Owner { session_id, .. }) = session_actor(c, &s, &limits())? else { unreachable!() };
            assert!(session_alive(c, session_id, &limits())?);
            c.execute("UPDATE web_sessions SET last_seen_at = 0", [])?;
            // What outlives a request (the Log's stream) ends with the idle limit too, before any
            // request has come to end the session.
            assert!(!session_alive(c, session_id, &limits())?, "idle for too long, and still alive");
            assert_eq!(session_actor(c, &s, &limits())?, None);
            Ok(())
        })
        .unwrap();
    }
}
