//! The people who sign in (the owner, 2026-11-25: D-270, D-272, D-273, D-274). The first is the
//! admin, made by `sudo flow server setup`; only the admin invites others, and everyone has the
//! same rights otherwise. Passkeys, browsers and push subscriptions belong to a person; projects
//! and records stay shared, and what each person does is recorded with their username.

use anyhow::{Context, bail};
use serde::Serialize;
use webauthn_rs::prelude::Uuid;

use crate::q;
use crate::sql::Conn;
use crate::sql::Row;
use crate::util::now_ms;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Person {
    pub id: i64,
    /// Picked at the first sign-in; None until then.
    pub username: Option<String>,
    pub email: String,
    /// One of the profile icons by name, or "".
    pub icon: String,
    pub admin: bool,
    pub invited_by: Option<i64>,
    pub created_at: i64,
}

impl Person {
    /// How the person is named on pages and in History: their username, or a stand-in until
    /// they've picked one.
    pub fn name(&self) -> String {
        match &self.username {
            Some(u) => u.clone(),
            None if self.admin => "the admin".into(),
            None => format!("person {}", self.id),
        }
    }

    /// Their username, email and icon are set (the first sign-in's step 2).
    pub fn has_profile(&self) -> bool {
        self.username.is_some() && !self.icon.is_empty()
    }
}

const COLUMNS: &str = "id, username, email, icon, admin, invited_by, created_at";

fn row(r: &Row) -> anyhow::Result<Person> {
    Ok(Person {
        id: r.get(0)?,
        username: r.get(1)?,
        email: r.get(2)?,
        icon: r.get(3)?,
        admin: r.get::<i64>(4)? != 0,
        invited_by: r.get(5)?,
        created_at: r.get(6)?,
    })
}

/// A person who hasn't been removed.
pub async fn get(conn: &mut Conn, id: i64) -> anyhow::Result<Option<Person>> {
    q!(format!("SELECT {COLUMNS} FROM people WHERE id = ?1 AND removed_at IS NULL"), id)
        .opt(conn)
        .await
        .and_then(|o| o.map(|r| row(&r)).transpose())
}

pub async fn by_username(conn: &mut Conn, username: &str) -> anyhow::Result<Option<Person>> {
    q!(format!("SELECT {COLUMNS} FROM people WHERE username = ?1 AND removed_at IS NULL"), username.trim())
        .opt(conn)
        .await
        .and_then(|o| o.map(|r| row(&r)).transpose())
}

/// Everyone on this AgentFlow, the admin first.
pub async fn list(conn: &mut Conn) -> anyhow::Result<Vec<Person>> {
    let rows = q!(format!("SELECT {COLUMNS} FROM people WHERE removed_at IS NULL ORDER BY admin DESC, id"))
        .rows(conn)
        .await
        .map(|v| v.into_iter().map(|r| row(&r)))?;
    rows.collect::<Result<_, _>>()
}

pub async fn admin(conn: &mut Conn) -> anyhow::Result<Option<Person>> {
    q!(format!("SELECT {COLUMNS} FROM people WHERE admin = 1 AND removed_at IS NULL"))
        .opt(conn)
        .await
        .and_then(|o| o.map(|r| row(&r)).transpose())
}

/// Adds a person: the admin (only while there's none) or someone the admin invited.
pub async fn create(conn: &mut Conn, admin: bool, invited_by: Option<i64>, webauthn_id: Uuid) -> anyhow::Result<i64> {
    if admin && self::admin(conn).await?.is_some() {
        bail!("this AgentFlow already has an admin");
    }
    let new_id = q!(
        "INSERT INTO people (admin, webauthn_id, invited_by, created_at) VALUES (?1, ?2, ?3, ?4)",
        admin as i64,
        webauthn_id.to_string(),
        invited_by,
        now_ms()
    )
    .insert(conn)
    .await?;
    Ok(new_id)
}

/// The person's WebAuthn user handle; made the first time it's needed.
pub async fn webauthn_id(conn: &mut Conn, id: i64) -> anyhow::Result<Uuid> {
    let stored: String =
        q!("SELECT webauthn_id FROM people WHERE id = ?1", id).opt_one(conn).await?.context("no such person")?;
    if let Ok(u) = Uuid::parse_str(&stored) {
        return Ok(u);
    }
    let u = Uuid::new_v4();
    q!("UPDATE people SET webauthn_id = ?1 WHERE id = ?2", u.to_string(), id).exec(conn).await?;
    Ok(u)
}

/// Setting AgentFlow up again when the admin lost their passkeys (D-274): the admin's passkeys go,
/// their browsers are signed out, and whatever someone holding one of those browsers could have
/// left behind goes too: their unused links (device links, invites), their devices' push
/// subscriptions (the security review) and the tokens they approved (the second review). Their
/// profile, projects, records and the other people stay. Returns how many passkeys and browsers
/// went.
pub async fn reset_admin(conn: &mut Conn, admin_id: i64) -> anyhow::Result<(usize, usize)> {
    let keys = q!("DELETE FROM passkeys WHERE person_id = ?1", admin_id).exec(conn).await?;
    let browsers = cut_off(conn, admin_id).await?;
    Ok((keys as usize, browsers))
}

/// Which of the tokens a person approved go with them. All of them, until the owner answers
/// Q-46; the other choice there is `&["device", "admin"]`, with project and builder tokens only
/// listed for the admin to revoke.
pub const CUT_OFF_KINDS: &[&str] = &["device", "admin", "project", "builder"];

/// The working tokens a person approved that stop when they're removed or set up again: what the
/// Remove confirmation and `flow server setup` name.
pub async fn tokens_to_cut(conn: &mut Conn, id: i64) -> anyhow::Result<Vec<crate::auth::TokenInfo>> {
    let ids: Vec<i64> = q!("SELECT id FROM tokens WHERE approved_by = ?1 AND revoked_at IS NULL", id)
        .col(conn)
        .await
        .map(|v| v.into_iter().map(anyhow::Ok))?
        .collect::<Result<_, _>>()?;
    let all = crate::auth::list_tokens(conn).await?;
    Ok(all.into_iter().filter(|t| ids.contains(&t.id) && CUT_OFF_KINDS.contains(&t.kind.as_str())).collect())
}

/// [`tokens_to_cut`] as a sentence for a confirmation ("" when there are none).
pub fn cut_line(tokens: &[crate::auth::TokenInfo]) -> String {
    if tokens.is_empty() {
        return String::new();
    }
    let names: Vec<String> = tokens.iter().map(|t| t.whose()).collect();
    format!("What they approved stops working and has to be connected again: {}.", names.join(", "))
}

/// Signs a person out everywhere and voids what could bring them back without a passkey: their
/// sessions, their unused links (for them or made by them), their push subscriptions, and what
/// they approved (the second review): the tokens, the requests still waiting from the machines
/// they connected, results not fetched yet, and their unused setup codes.
async fn cut_off(conn: &mut Conn, id: i64) -> anyhow::Result<usize> {
    let now = now_ms();
    let tokens = tokens_to_cut(conn, id).await?;
    for t in &tokens {
        // Through revoke_token: a builder's open connection ends with its token.
        crate::auth::revoke_token(conn, t.id).await?;
    }
    let why = "the person who approved it was removed or set up again";
    for t in tokens.iter().filter(|t| t.kind == "device") {
        q!(
            "UPDATE approvals SET state = 'denied', error = ?1, decided_at = ?2
             WHERE state = 'pending' AND requested_by = ?3",
            why,
            now,
            t.name
        )
        .exec(conn)
        .await?;
    }
    // Only results that hold a token: an import or a project they added is done,
    // and saying "failed" to the terminal that asked would be wrong.
    q!(
        "UPDATE approvals SET state = 'failed', error = ?1, result = NULL
         WHERE decided_by = ?2 AND result IS NOT NULL
           AND action IN ('connect', 'token_create', 'token_rotate', 'project_create', 'builder_create')",
        why,
        id
    )
    .exec(conn)
    .await?;
    q!(
        "UPDATE setup_codes SET used_at = ?1, used_by = 'nobody: its maker was removed'
         WHERE made_by = ?2 AND used_at IS NULL",
        now,
        id
    )
    .exec(conn)
    .await?;
    let browsers = q!("UPDATE web_sessions SET revoked_at = ?1 WHERE person_id = ?2 AND revoked_at IS NULL", now, id)
        .exec(conn)
        .await?;
    q!("UPDATE login_links SET used_at = ?1 WHERE used_at IS NULL AND (person_id = ?2 OR made_by = ?2)", now, id)
        .exec(conn)
        .await?;
    q!("DELETE FROM push_subscriptions WHERE person_id = ?1", id).exec(conn).await?;
    Ok(browsers as usize)
}

/// The admin removes someone (the security review: there was no way to): they can't sign in any
/// more, everything that could let them back in goes, and their name stays on what they did (it
/// isn't given to anyone else). The admin can't be removed; `setup` makes them anew instead.
pub async fn remove(conn: &mut Conn, id: i64) -> anyhow::Result<()> {
    let p = get(conn, id).await?.context("no such person")?;
    if p.admin {
        bail!(
            "the admin can't be removed; `{} server setup` makes the admin anew",
            crate::web::admin_socket::sudo_flow()
        );
    }
    q!("DELETE FROM passkeys WHERE person_id = ?1", id).exec(conn).await?;
    cut_off(conn, id).await?;
    q!("UPDATE people SET removed_at = ?1 WHERE id = ?2", now_ms(), id).exec(conn).await?;
    Ok(())
}

/// How many passkeys and signed-in browsers a person has, for the setup command's warning.
pub async fn counts(conn: &mut Conn, id: i64) -> anyhow::Result<(i64, i64)> {
    let keys = q!("SELECT count(*) FROM passkeys WHERE person_id = ?1", id).one(conn).await?;
    let browsers = q!(
        "SELECT count(*) FROM web_sessions WHERE person_id = ?1 AND revoked_at IS NULL AND expires_at > ?2",
        id,
        now_ms()
    )
    .one(conn)
    .await?;
    Ok((keys, browsers))
}

pub async fn name_owner(c: &mut Conn, name: &str) -> anyhow::Result<Option<i64>> {
    q!(
        "SELECT person_id FROM people_names WHERE name = ?1
         UNION SELECT id FROM people WHERE username = ?1 LIMIT 1",
        name.trim()
    )
    .opt_one(c)
    .await
}

/// How authors read for the person looking (D-269, D-272): "you" for themselves, a person's
/// username otherwise; "owner", written before there were people, is the admin. A name someone
/// had before they renamed themselves or were removed is still theirs.
pub struct Names {
    me: Option<i64>,
    admin: String,
    /// Every name a person has or had: whose it is, and their icon.
    people: std::collections::HashMap<String, (i64, String)>,
}

impl Names {
    pub async fn load(conn: &mut Conn, me: Option<i64>) -> anyhow::Result<Names> {
        let everyone = list(conn).await?;
        let admin = everyone.iter().find(|p| p.admin).map(|p| p.name()).unwrap_or_else(|| "the admin".into());
        let mut people: std::collections::HashMap<String, (i64, String)> = std::collections::HashMap::new();
        for r in q!("SELECT n.name, p.id, p.icon FROM people_names n JOIN people p ON p.id = n.person_id
             UNION SELECT username, id, icon FROM people WHERE username IS NOT NULL")
        .rows(conn)
        .await?
        {
            people.insert(r.get::<String>(0)?, (r.get(1)?, r.get(2)?));
        }
        // The stand-ins of people who haven't picked a name yet.
        for p in everyone {
            people.entry(p.name()).or_insert((p.id, p.icon));
        }
        if let Some(a) = people.get(&admin).cloned() {
            people.insert("owner".into(), a);
        }
        Ok(Names { me, admin, people })
    }

    /// The person an author names: "owner" is the admin.
    fn person<'a>(&'a self, author: &'a str) -> &'a str {
        if author == "owner" { &self.admin } else { author }
    }

    /// Whether the author is a person (not an agent or AgentFlow).
    pub fn is_person(&self, author: &str) -> bool {
        self.people.contains_key(author) || author == "owner"
    }

    /// "you" for the person looking, their name for anyone else.
    pub fn who(&self, author: &str) -> String {
        let p = self.person(author);
        match self.people.get(p) {
            Some((id, _)) if self.me == Some(*id) => "you".into(),
            _ => p.to_owned(),
        }
    }

    /// A person's icon ("" for anyone else).
    pub fn icon(&self, author: &str) -> String {
        self.people.get(author).map(|(_, icon)| icon.clone()).unwrap_or_default()
    }
}

/// Names a person can't take: words pages use for someone else.
const RESERVED: &[&str] = &[
    "owner",
    "you",
    "me",
    "admin",
    "the-admin",
    "system",
    "github",
    "agentflow",
    "consultant",
    "anonymous",
    "root",
    "flow",
    "agent",
    "all",
    "everyone",
    "nobody",
    "unknown",
];

/// A username as kept: lowercase letters, digits and dashes, 2 to 32 of them, starting and ending
/// with a letter or digit.
pub fn check_username(raw: &str) -> anyhow::Result<String> {
    let u = raw.trim().to_lowercase();
    if !(2..=32).contains(&u.chars().count()) {
        bail!("a username has 2 to 32 characters");
    }
    if !u.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
        bail!("a username has only lowercase letters, digits and dashes");
    }
    if u.starts_with('-') || u.ends_with('-') {
        bail!("a username starts and ends with a letter or digit");
    }
    // "person-3" would read like the stand-in for someone without a name yet.
    let stand_in = u.strip_prefix("person-").is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
    if RESERVED.contains(&u.as_str()) || stand_in {
        bail!("{u:?} is taken by AgentFlow itself; pick another");
    }
    Ok(u)
}

/// An email address's shape: something@something.something, nothing more is checked.
pub fn check_email(raw: &str) -> anyhow::Result<String> {
    let e = raw.trim();
    let ok = e.len() <= 200
        && !e.chars().any(char::is_whitespace)
        && e.split_once('@').is_some_and(|(a, b)| {
            !a.is_empty() && !b.contains('@') && b.contains('.') && !b.starts_with('.') && !b.ends_with('.')
        });
    if !ok {
        bail!("that doesn't look like an email address");
    }
    Ok(e.to_owned())
}

/// Sets a person's username, email and icon (the first sign-in, Settings › Profile).
pub async fn set_profile(conn: &mut Conn, id: i64, username: &str, email: &str, icon: &str) -> anyhow::Result<()> {
    let username = check_username(username)?;
    let email = check_email(email)?;
    if !crate::web::avatars::is_avatar(icon) {
        bail!("pick one of the icons");
    }
    // Only a change of name is checked against projects and tokens: someone whose name clashes
    // already (from before these checks) still changes their icon or email.
    let current: Option<String> = q!("SELECT username FROM people WHERE id = ?1", id).opt_one(conn).await?.flatten();
    let renamed = current.as_deref() != Some(username.as_str());
    // A project's agent signs with the project's slug: a person of the same name would be mistaken
    // for it.
    let project: Option<i64> =
        q!("SELECT id FROM projects WHERE lower(slug) = lower(?1)", &username).opt_one(conn).await?;
    if renamed && project.is_some() {
        bail!("{username:?} is a project's name; pick another");
    }
    if by_username(conn, &username).await?.is_some_and(|p| p.id != id) {
        bail!("someone here is already called {username:?}");
    }
    // A name someone had before (they renamed themselves, or were removed) is on what they did:
    // only they take it again.
    if name_owner(conn, &username).await?.is_some_and(|p| p != id) {
        bail!("{username:?} was someone's name here before; pick another");
    }
    // A machine, the consultant and a builder write under their token's name, and what they
    // wrote keeps it after the token is revoked: a revoked token's name isn't free either.
    let token: bool = q!(
        "SELECT EXISTS (SELECT 1 FROM tokens WHERE kind IN ('device', 'admin', 'builder')
                        AND lower(name) = lower(?1))",
        &username
    )
    .one(conn)
    .await?;
    if renamed && token {
        bail!("{username:?} is a token's name; pick another");
    }
    let n = q!(
        "UPDATE people SET username = ?1, email = ?2, icon = ?3 WHERE id = ?4 AND removed_at IS NULL",
        username,
        email,
        icon,
        id
    )
    .exec(conn)
    .await?;
    if n == 1 {
        q!("INSERT INTO people_names (name, person_id) VALUES (?1, ?2) ON CONFLICT DO NOTHING", username, id)
            .exec(conn)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[tokio::test]
    async fn one_admin_and_the_people_they_invite() -> anyhow::Result<()> {
        let db = Db::open_memory();
        let mut conn = db.conn().await?;
        let c = &mut *conn;
        assert!(admin(c).await?.is_none());
        let a = create(c, true, None, Uuid::new_v4()).await?;
        assert!(create(c, true, None, Uuid::new_v4()).await.is_err(), "only one admin");
        let m = create(c, false, Some(a), Uuid::new_v4()).await?;
        let everyone = list(c).await?;
        assert_eq!(everyone.iter().map(|p| p.id).collect::<Vec<_>>(), vec![a, m], "the admin first");
        assert_eq!(get(c, a).await?.unwrap().name(), "the admin");
        assert_eq!(get(c, m).await?.unwrap().name(), format!("person {m}"));
        assert!(!get(c, m).await?.unwrap().has_profile());
        let u = webauthn_id(c, a).await?;
        assert_eq!(webauthn_id(c, a).await?, u, "the same handle every time");
        // Profiles: a username of letters, digits and dashes, a plausible email, one of the icons.
        assert!(set_profile(c, a, "Gio Suel", "me@giosuel.ch", "owl").await.is_err());
        assert!(set_profile(c, a, "you", "me@giosuel.ch", "owl").await.is_err());
        assert!(set_profile(c, a, "giosuel", "me", "owl").await.is_err());
        assert!(set_profile(c, a, "giosuel", "me@giosuel.ch", "dragon").await.is_err());
        set_profile(c, a, "GioSuel", "me@giosuel.ch", "owl").await?;
        assert_eq!(get(c, a).await?.unwrap().username.as_deref(), Some("giosuel"));
        assert!(get(c, a).await?.unwrap().has_profile());
        assert!(set_profile(c, m, "giosuel", "m@x.org", "fox").await.is_err(), "taken");
        q!("INSERT INTO projects (slug, name, created_at) VALUES ('lituus', 'Lituus', 0)").exec(c).await?;
        assert!(set_profile(c, m, "lituus", "m@x.org", "fox").await.is_err(), "a project's name");
        set_profile(c, m, "mira", "m@x.org", "fox").await?;
        Ok(())
    }

    /// Setting the admin up again cuts off what they approved, like removing someone does (the
    /// second review); tokens nobody approved in a browser stay.
    #[tokio::test]
    async fn the_admin_set_up_again_loses_the_tokens_they_approved() {
        use super::{create, reset_admin, tokens_to_cut};
        use crate::auth::TokenKind;
        use crate::auth::{create_token, create_token_by, token_actor};
        let db = Db::open_memory();
        db.run(async |c| {
            let a = create(c, true, None, Uuid::new_v4()).await?;
            q!("INSERT INTO projects (slug, name, created_at) VALUES ('lituus', 'Lituus', 0)").exec(c).await?;
            let (_, machine) = create_token_by(c, TokenKind::Device, "viber@mothman", None, Some(a)).await?;
            let (_, agent) = create_token_by(c, TokenKind::Project, "Lituus", Some("lituus"), Some(a)).await?;
            let (_, old) = create_token(c, TokenKind::Device, "viber@old", None).await?;
            let cut: Vec<String> = tokens_to_cut(c, a).await?.iter().map(|t| t.whose()).collect();
            assert_eq!(cut, vec!["the machine viber@mothman", "the project lituus"]);
            // A request waiting from the machine they connected is void too.
            let (_, poll) =
                crate::approvals::create(c, "connect", &serde_json::json!({}), "m", "viber@mothman", None).await?;
            // Results the terminal hasn't fetched yet: a token goes, a project added stays done.
            let unfetched =
                async |c: &mut crate::sql::Conn, action: &str, args: serde_json::Value| -> anyhow::Result<String> {
                    let (code, poll) = crate::approvals::create(c, action, &args, "m", "viber@old", None).await?;
                    let ap = crate::approvals::decide(c, &code, true, Some(a)).await?;
                    crate::approvals::finish(c, ap.id, &Ok(serde_json::json!({"made": "x"}))).await?;
                    Ok(poll)
                };
            let token = unfetched(c, "token_create", serde_json::json!({"kind": "admin", "name": "helper"})).await?;
            let added = unfetched(c, "project_add", serde_json::json!({"slug": "newp", "name": "New"})).await?;
            reset_admin(c, a).await?;
            assert_eq!(crate::approvals::poll(c, &token).await?.unwrap()["state"], "failed");
            assert_eq!(crate::approvals::poll(c, &added).await?.unwrap()["result"]["made"], "x", "done, and said so");
            assert!(token_actor(c, &machine, "x").await?.is_none() && token_actor(c, &agent, "x").await?.is_none());
            assert!(token_actor(c, &old, "x").await?.is_some(), "from before approvers were kept");
            assert_eq!(crate::approvals::poll(c, &poll).await?.unwrap()["state"], "denied");
            assert!(tokens_to_cut(c, a).await?.is_empty());
            Ok(())
        })
        .await
        .unwrap();
    }
}
