//! Approvals: what `flow` asks for and the owner approves on the page, signed in with their
//! passkey (the owner, 2026-11-13). Connecting a machine (`flow connect`) and the owner's admin
//! jobs (tokens, projects, importing PRs): a token on disk is never enough for those,
//! because agents running as the same Unix user could read it.
//!
//! `flow` sends a request and gets a short code, shown on both sides so the owner can tell it's
//! theirs, and a poll secret only it knows (stored hashed). The owner opens `/approve/<code>`,
//! sees what is asked, from which machine and address, and approves or denies. On approval the
//! server does it; a result such as a new token is handed to the poller once, then cleared.

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::{self, Actor, TokenKind};
use crate::q;
use crate::sql::{Conn, Row};
use crate::util::{hash_secret, new_secret, now_ms};

/// How long a request waits for the owner.
pub const MINUTES: i64 = 10;
/// At most this many requests wait at once: anyone may ask to connect, so a flood is cut off.
pub const MAX_PENDING: i64 = 30;
/// Requests waiting from one address (anonymous) or one connected machine.
pub const MAX_PENDING_PER_IP: i64 = 5;

/// A request's arguments are a few short fields; anyone may send a connect request.
pub const MAX_ARGS_BYTES: usize = 2000;
/// Decided and expired requests are kept this long (for the terminal that asked and the page),
/// then deleted: the Log has what was asked and decided.
const KEEP_MS: i64 = 86_400_000;

/// What can be asked for.
pub const ACTIONS: &[&str] = &[
    "connect",
    "token_create",
    "token_revoke",
    "token_rotate",
    "project_add",
    "project_create",
    "builder_create",
    "builder_remove",
    "import_prs",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Approval {
    pub id: i64,
    pub code: String,
    pub action: String,
    pub args: Value,
    pub machine: String,
    pub requested_by: String,
    pub ip: Option<String>,
    pub state: String,
    pub error: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
    /// For `token_revoke` and `token_rotate`: whose token it is, as the server knows it ("the
    /// admin token "AgentFlow Consultant""), so the owner sees what they'd give away.
    #[serde(default)]
    pub whose: String,
}

/// A code people compare at a glance: six characters without look-alikes (no 0/O, 1/I/L).
fn new_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
    // The poll secret carries the real security; the code only has to be unlikely to repeat.
    let raw = crate::util::random_bytes::<6>();
    let c: String = raw.iter().map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char).collect();
    format!("{}-{}", &c[..3], &c[3..])
}

/// A machine's name as flow reports it ("viber@mothman"): short and printable.
pub fn check_machine(machine: &str) -> anyhow::Result<String> {
    let m = machine.trim();
    if m.is_empty() || m.chars().count() > 80 || m.chars().any(|c| c.is_control()) {
        bail!("say which machine this is, e.g. viber@mothman (one line, up to 80 characters)");
    }
    Ok(m.to_owned())
}

/// Checks a request's arguments before anyone is asked, so the owner only sees things that can
/// be done.
pub async fn check_args(c: &mut Conn, action: &str, args: &Value) -> anyhow::Result<()> {
    // Only what the action reads: the page shows the arguments, so an extra one ("note": "your
    // laptop's own token") would be the requester's words next to the server's.
    let known: &[&str] = match action {
        "token_create" => &["kind", "project", "name"],
        "token_revoke" | "token_rotate" => &["id"],
        "project_add" => &["slug", "name"],
        "project_create" => &["name", "slug", "folder", "description", "repo"],
        "builder_create" => &["name", "threads", "memory_gb", "user"],
        "builder_remove" => &["name"],
        "import_prs" => &["project", "from", "to"],
        _ => &[],
    };
    let Some(given) = args.as_object() else { bail!("the arguments must be an object") };
    if let Some(k) = given.keys().find(|k| !known.contains(&k.as_str())) {
        bail!("{action} takes no argument {k:?}");
    }
    if args.to_string().len() > MAX_ARGS_BYTES {
        bail!("the arguments are too long");
    }
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").trim().to_owned();
    let n = |k: &str| args.get(k).and_then(Value::as_i64);
    match action {
        "connect" => Ok(()),
        "token_create" => {
            let kind: TokenKind = s("kind").parse()?;
            match kind {
                TokenKind::Project => {
                    crate::projects::require(c, &s("project")).await?;
                }
                TokenKind::Admin => {}
                TokenKind::Device => bail!("a machine's token comes from flow connect"),
                TokenKind::Builder => bail!("a builder's token comes from flow builder add"),
            }
            if s("name").is_empty() && kind != TokenKind::Project {
                bail!("give the token a name");
            }
            // An admin token writes under its name: not a person's (the second review).
            if kind == TokenKind::Admin && crate::people::name_owner(c, &s("name")).await?.is_some() {
                bail!("{:?} is a person's name here; give the token another name", s("name"));
            }
            Ok(())
        }
        "token_revoke" | "token_rotate" => {
            let id = n("id").context("which token (its id, from flow token list)")?;
            let active: bool =
                q!("SELECT revoked_at IS NULL FROM tokens WHERE id = ?1", id).opt_one(c).await?.unwrap_or(false);
            if !active {
                bail!("no active token {id}");
            }
            Ok(())
        }
        "project_add" | "project_create" => {
            crate::projects::check_slug(&s("slug"))?;
            if s("name").is_empty() || s("name").chars().count() > 60 {
                bail!("give the project a name (up to 60 characters)");
            }
            if crate::projects::get(c, &s("slug")).await?.is_some() {
                bail!("project {} exists already", s("slug"));
            }
            if action == "project_create" {
                let f = s("folder");
                if !f.starts_with('/') || f.len() > 500 || f.chars().any(char::is_control) {
                    bail!("the project's folder must be an absolute path");
                }
                let repo = s("repo");
                if !repo.is_empty() && !crate::projects::looks_like_repo(&repo) {
                    bail!("repo {repo:?} isn't owner/name");
                }
                // Said when asked, not after the owner approved it.
                if let Some(slug) = crate::projects::repo_taken(c, &repo, 0).await? {
                    bail!("{repo} is the repository of the project {slug} already");
                }
            }
            Ok(())
        }
        "builder_create" => {
            let name = s("name");
            let b = crate::config::BuildServer { name: name.clone(), ..Default::default() };
            crate::remote::check_server(&b)?;
            // One waiting for its machine (a former SSH builder) is taken over, whatever the case
            // of its name ("HEADQUARTERS" takes over "headquarters").
            let name = crate::remote::same_name(c, &name).await?.unwrap_or(name);
            if crate::remote::has_token(c, &name).await? {
                bail!("a builder called {name} exists already");
            }
            Ok(())
        }
        "builder_remove" => {
            let name = s("name");
            let known: bool = q!("SELECT EXISTS (SELECT 1 FROM build_servers WHERE name = ?1)", &name).one(c).await?;
            if !known {
                bail!("no builder called {name}");
            }
            Ok(())
        }
        "import_prs" => {
            let p = crate::projects::require(c, &s("project")).await?;
            if p.repo.trim().is_empty() {
                bail!("{} has no repository set", p.slug);
            }
            let (from, to) = (n("from").unwrap_or(0), n("to").unwrap_or(0));
            if from < 1 || to < from || to - from > 2000 {
                bail!("give a range of PR numbers, e.g. 300-374");
            }
            Ok(())
        }
        other => bail!("unknown request {other:?}"),
    }
}

/// Records a request. Returns `(code, poll secret)`.
pub async fn create(
    c: &mut Conn,
    action: &str,
    args: &Value,
    machine: &str,
    requested_by: &str,
    ip: Option<&str>,
) -> anyhow::Result<(String, String)> {
    expire(c).await?;
    // Anyone may ask to connect: those requests have their own limits, overall and per address,
    // so they can't crowd out the owner's own requests (from connected machines, per machine).
    async fn count(c: &mut Conn, sql: &'static str, p: crate::sql::Arg) -> anyhow::Result<i64> {
        q!(sql, p).one(c).await
    }
    let full = if requested_by.is_empty() {
        count(c, "SELECT count(*) FROM approvals WHERE state = 'pending' AND requested_by = ?1", "".into()).await?
            >= MAX_PENDING
            || count(
                c,
                "SELECT count(*) FROM approvals WHERE state = 'pending' AND requested_by = '' AND ip IS NOT DISTINCT FROM ?1",
                ip.into(),
            )
            .await?
                >= MAX_PENDING_PER_IP
    } else {
        count(c, "SELECT count(*) FROM approvals WHERE state = 'pending' AND requested_by = ?1", requested_by.into())
            .await?
            >= MAX_PENDING_PER_IP
    };
    if full {
        bail!("too many requests are waiting for approval; try again in a few minutes");
    }
    check_args(c, action, args).await?;
    let machine = check_machine(machine)?;
    // A connected machine's token is named after it, and writes under that name.
    if action == "connect" && crate::people::name_owner(c, &machine).await?.is_some() {
        bail!("{machine:?} is a person's name here; name the machine like viber@mothman");
    }
    let poll = new_secret("af_apv_");
    let now = now_ms();
    // A clash of six characters is unlikely but possible: try a few.
    for _ in 0..5 {
        let code = new_code();
        let done = q!(
            "INSERT INTO approvals (code, poll_hash, action, args, machine, requested_by, ip, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) ON CONFLICT DO NOTHING",
            code,
            hash_secret(&poll),
            action,
            args.to_string(),
            machine,
            requested_by,
            ip,
            now,
            now + MINUTES * 60_000
        )
        .exec(c)
        .await?;
        if done == 1 {
            return Ok((code, poll));
        }
    }
    bail!("couldn't make a code; try again")
}

fn row(r: &Row) -> anyhow::Result<Approval> {
    let args: String = r.get(3)?;
    Ok(Approval {
        id: r.get(0)?,
        code: r.get(1)?,
        action: r.get(2)?,
        args: serde_json::from_str(&args).unwrap_or(Value::Null),
        machine: r.get(4)?,
        requested_by: r.get(5)?,
        ip: r.get(6)?,
        state: r.get(7)?,
        error: r.get(8)?,
        created_at: r.get(9)?,
        expires_at: r.get(10)?,
        whose: String::new(),
    })
}

/// Looks up whose token a request revokes or replaces (revoked ones too: the page is shown
/// again after the decision).
async fn with_whose(c: &mut Conn, mut a: Approval) -> anyhow::Result<Approval> {
    if !matches!(a.action.as_str(), "token_revoke" | "token_rotate") {
        return Ok(a);
    }
    let id = a.args.get("id").and_then(Value::as_i64).unwrap_or(0);
    let found: Option<(String, String, Option<String>)> = q!(
        "SELECT t.kind, t.name, p.slug FROM tokens t LEFT JOIN projects p ON p.id = t.project_id WHERE t.id = ?1",
        id
    )
    .opt(c)
    .await
    .and_then(|o| {
        o.map(|r| -> anyhow::Result<_> {
            let r = &r;
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .transpose()
    })?;
    a.whose = match found {
        Some((kind, name, project)) => match (kind.as_str(), project) {
            ("project", Some(slug)) => format!("the project {slug}'s token"),
            ("device", _) => format!("the machine {name}'s token"),
            ("builder", _) => format!("the builder {name}'s token"),
            (kind, _) => format!("the {kind} token \"{name}\""),
        },
        None => String::new(),
    };
    Ok(a)
}

const COLUMNS: &str = "id, code, action, args, machine, requested_by, ip, state, error, created_at, expires_at";

/// Requests past their time are expired, and results nobody fetched are dropped.
pub async fn expire(c: &mut Conn) -> anyhow::Result<()> {
    let now = now_ms();
    q!("UPDATE approvals SET state = 'expired' WHERE state = 'pending' AND expires_at <= ?1", now).exec(c).await?;
    // A result waits 10 minutes from the owner's decision for flow to fetch it, then goes.
    q!(
        "UPDATE approvals SET result = NULL WHERE result IS NOT NULL AND coalesce(decided_at, expires_at) + ?2 <= ?1",
        now,
        MINUTES * 60_000
    )
    .exec(c)
    .await?;
    // Nothing else removes them, and anyone may ask to connect.
    q!("DELETE FROM approvals WHERE state != 'pending' AND coalesce(decided_at, expires_at) + ?2 <= ?1", now, KEEP_MS)
        .exec(c)
        .await?;
    Ok(())
}

pub async fn by_code(c: &mut Conn, code: &str) -> anyhow::Result<Option<Approval>> {
    expire(c).await?;
    let code = code.trim().to_uppercase();
    let found = q!(format!("SELECT {COLUMNS} FROM approvals WHERE code = ?1"), code)
        .opt(c)
        .await
        .and_then(|o| o.map(|r| row(&r)).transpose())?;
    match found {
        Some(a) => Ok(Some(with_whose(c, a).await?)),
        None => Ok(None),
    }
}

/// The requests waiting now, newest first (the owner's list).
pub async fn pending(c: &mut Conn) -> anyhow::Result<Vec<Approval>> {
    expire(c).await?;
    let all = q!(format!("SELECT {COLUMNS} FROM approvals WHERE state = 'pending' ORDER BY created_at DESC"))
        .rows(c)
        .await
        .map(|v| v.into_iter().map(|r| row(&r)))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::with_capacity(all.len());
    for a in all {
        out.push(with_whose(c, a).await?);
    }
    Ok(out)
}

/// A person's answer, kept with who gave it. Only a pending request can be decided; the caller
/// then does it (see [`execute`]) and records the outcome with [`finish`].
pub async fn decide(c: &mut Conn, code: &str, approve: bool, by: Option<i64>) -> anyhow::Result<Approval> {
    let a = by_code(c, code).await?.context("no such request")?;
    if a.state != "pending" {
        bail!("this request is {} already", a.state);
    }
    let state = if approve { "approved" } else { "denied" };
    // One decision: a second press (a double click) finds it decided and does nothing.
    let n = q!(
        "UPDATE approvals SET state = ?1, decided_at = ?2, decided_by = ?4 WHERE id = ?3 AND state = 'pending'",
        state,
        now_ms(),
        a.id,
        by
    )
    .exec(c)
    .await?;
    if n != 1 {
        bail!("this request was decided a moment ago");
    }
    Ok(Approval { state: state.into(), ..a })
}

/// Records what came of an approved request: its result for the poller, or why it failed.
pub async fn finish(c: &mut Conn, id: i64, outcome: &anyhow::Result<Value>) -> anyhow::Result<()> {
    match outcome {
        Ok(v) => q!("UPDATE approvals SET result = ?1 WHERE id = ?2", v.to_string(), id).exec(c).await?,
        Err(e) => {
            q!("UPDATE approvals SET state = 'failed', error = ?1 WHERE id = ?2", format!("{e:#}"), id).exec(c).await?
        }
    };
    Ok(())
}

/// What flow sees when it polls: the state, and once approved, the result (handed out once).
pub async fn poll(c: &mut Conn, secret: &str) -> anyhow::Result<Option<Value>> {
    expire(c).await?;
    type Polled = (i64, String, Option<String>, Option<String>, Option<i64>);
    let found: Option<Polled> =
        q!("SELECT id, state, result, error, fetched_at FROM approvals WHERE poll_hash = ?1", hash_secret(secret))
            .opt(c)
            .await
            .and_then(|o| {
                o.map(|r| -> anyhow::Result<_> {
                    let r = &r;
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .transpose()
            })?;
    let Some((id, state, result, error, fetched)) = found else { return Ok(None) };
    match (state.as_str(), result) {
        ("approved", Some(result)) => {
            q!("UPDATE approvals SET state = 'done', result = NULL, fetched_at = ?1 WHERE id = ?2", now_ms(), id)
                .exec(c)
                .await?;
            let result: Value = serde_json::from_str(&result).unwrap_or(Value::Null);
            Ok(Some(json!({"state": "approved", "result": result})))
        }
        // Approved, and the server is still doing it: flow keeps waiting.
        ("approved", None) => Ok(Some(json!({"state": "pending"}))),
        ("done", _) if fetched.is_some() => Ok(Some(json!({"state": "done"}))),
        (state, _) => Ok(Some(json!({"state": state, "error": error}))),
    }
}

/// Does an approved request that needs only the database: everything but importing PRs, which
/// asks GitHub first (see the web handler). `by` approved it, so it's done as them: what it
/// writes carries their name, and the tokens it makes are theirs to answer for (they go when the
/// person is removed). Approving and doing are two database calls: a token isn't made for someone
/// removed or set up again between them (`auth::create_token_as`).
pub async fn execute(c: &mut Conn, a: &Approval, by: &Actor) -> anyhow::Result<Value> {
    let who = by.name();
    let s = |k: &str| a.args.get(k).and_then(Value::as_str).unwrap_or("").trim().to_owned();
    let n = |k: &str| a.args.get(k).and_then(Value::as_i64).unwrap_or(0);
    match a.action.as_str() {
        "connect" => {
            let (id, secret) = auth::create_token_as(c, TokenKind::Device, &a.machine, None, by).await?;
            Ok(json!({"token": secret, "id": id, "name": a.machine}))
        }
        "token_create" => {
            let kind: TokenKind = s("kind").parse()?;
            let project = (kind == TokenKind::Project).then(|| s("project"));
            let name = if s("name").is_empty() { format!("{} agent", s("project")) } else { s("name") };
            let (id, secret) = auth::create_token_as(c, kind, &name, project.as_deref(), by).await?;
            Ok(json!({"token": secret, "id": id, "name": name}))
        }
        "token_revoke" => {
            if !auth::revoke_token(c, n("id")).await? {
                bail!("no active token {}", n("id"));
            }
            Ok(json!({"revoked": n("id")}))
        }
        "token_rotate" => {
            let mut tx = crate::sql::tx(c).await?;
            let (kind, name, project): (String, String, Option<String>) = q!(
                "SELECT t.kind, t.name, p.slug FROM tokens t LEFT JOIN projects p ON p.id = t.project_id
                     WHERE t.id = ?1 AND t.revoked_at IS NULL",
                n("id")
            )
            .opt(&mut tx)
            .await
            .and_then(|o| {
                o.map(|r| -> anyhow::Result<_> {
                    let r = &r;
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .transpose()
            })?
            .with_context(|| format!("no active token {}", n("id")))?;
            let (id, secret) = auth::create_token_as(&mut tx, kind.parse()?, &name, project.as_deref(), by).await?;
            auth::revoke_token(&mut tx, n("id")).await?;
            tx.commit().await?;
            Ok(json!({"token": secret, "id": id, "name": name, "replaces": n("id")}))
        }
        "project_add" => {
            let p = crate::projects::create(c, &s("slug"), &s("name"), &who).await?;
            Ok(json!({"project": p.slug}))
        }
        // `flow project setup` in a folder without a code: the project with its M0 and token,
        // set up in that folder on the asking machine.
        "project_create" => {
            let new = crate::onboard::NewProject {
                name: s("name"),
                slug: s("slug"),
                folder: s("folder"),
                description: s("description"),
                ..Default::default()
            };
            let host = a.machine.rsplit('@').next().unwrap_or(&a.machine).to_owned();
            let folder = std::path::PathBuf::from(s("folder"));
            // The repository is set in the same transaction: refused (another project's by now),
            // nothing is made, where there used to be a project left with a token nobody had.
            let mut tx = crate::sql::tx(c).await?;
            let (id, secret) =
                crate::onboard::create_records(&mut tx, &new, Some(&folder), Some(&host), true, by).await?;
            if !s("repo").is_empty() {
                let patch = crate::projects::ProjectPatch { repo: Some(s("repo")), ..Default::default() };
                crate::projects::update(&mut tx, id, &patch, &who).await?;
            }
            tx.commit().await?;
            Ok(json!({"project": new.slug, "name": new.name, "token": secret}))
        }
        // `flow builder add`: the builder and a token that can only connect as it.
        "builder_create" => {
            let mut tx = crate::sql::tx(c).await?;
            let threads = a.args.get("threads").and_then(Value::as_f64).unwrap_or(8.0);
            let memory = a.args.get("memory_gb").and_then(Value::as_f64).unwrap_or(16.0);
            let name = s("name");
            let b = crate::config::BuildServer {
                name: crate::remote::same_name(&mut tx, &name).await?.unwrap_or(name),
                // Starting limits from the machine: a quarter of its threads and memory free
                // before another job starts, an eighth of its memory kept for its user.
                min_threads: (threads / 4.0).round().max(1.0),
                min_memory_gb: (memory / 4.0).round().max(2.0),
                reserve_memory_gb: (memory / 8.0).round().max(1.0),
                ..Default::default()
            };
            crate::remote::add_daemon(&mut tx, &b).await?;
            let (id, secret) = auth::create_token_as(&mut tx, TokenKind::Builder, &b.name, None, by).await?;
            tx.commit().await?;
            Ok(
                json!({"token": secret, "id": id, "name": b.name, "min_threads": b.min_threads, "min_memory_gb": b.min_memory_gb, "reserve_memory_gb": b.reserve_memory_gb}),
            )
        }
        "builder_remove" => {
            crate::remote::remove_server(c, &s("name")).await?;
            crate::builders::hub().drop_builder(&s("name"));
            Ok(json!({"removed": s("name")}))
        }
        other => bail!("{other} isn't done here"),
    }
}

/// One line on what a request does, for the page, the log and the push notification.
pub fn describe(a: &Approval) -> String {
    let s = |k: &str| a.args.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let n = |k: &str| a.args.get(k).and_then(Value::as_i64).unwrap_or(0);
    match a.action.as_str() {
        "connect" => format!("Connect {} to AgentFlow", a.machine),
        "token_create" if s("kind") == "project" => format!("Create a token for the project {}", s("project")),
        "token_create" => format!("Create a {} token \"{}\"", s("kind"), s("name")),
        // Whose token, from the server's own records: the id alone doesn't say that it's the
        // consultant's admin token, or that the new one goes to the machine that asks.
        "token_revoke" if !a.whose.is_empty() => format!("Revoke {} (id {})", a.whose, n("id")),
        // The new one goes to the machine that signed in (its token's name); what the request
        // says of itself only next to it (T-190).
        "token_rotate" if !a.whose.is_empty() => {
            let to = match a.requested_by.as_str() {
                "" => a.machine.clone(),
                by if by == a.machine => by.to_owned(),
                by => format!("{by} (it says it's {})", a.machine),
            };
            format!("Replace {} (id {}); the new one goes to {to}", a.whose, n("id"))
        }
        "token_revoke" => format!("Revoke token {}", n("id")),
        "token_rotate" => format!("Replace token {} with a new one", n("id")),
        "project_add" => format!("Add the project {} ({})", s("name"), s("slug")),
        "project_create" => format!("Create the project {} ({}) in {}", s("name"), s("slug"), s("folder")),
        "builder_create" => {
            format!("Add the builder {} on {} (it runs agents' builds and tests)", s("name"), a.machine)
        }
        "builder_remove" => format!("Remove the builder {}", s("name")),
        "import_prs" => format!("Import PRs #{}–#{} into {}", n("from"), n("to"), s("project")),
        other => other.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[tokio::test]
    async fn a_connect_goes_from_request_to_token_once() {
        let db = Db::open_memory();
        db.run(async |c| {
            let (code, poll) = super::create(c, "connect", &json!({}), "viber@mothman", "", Some("10.0.8.5")).await?;
            assert_eq!(code.len(), 7);
            assert_eq!(super::poll(c, &poll).await?.unwrap()["state"], "pending");
            assert!(super::poll(c, "af_apv_wrong").await?.is_none());
            let a = decide(c, &code.to_lowercase(), true, None).await?;
            // Approved but not done yet: flow keeps waiting instead of getting nothing.
            assert_eq!(super::poll(c, &poll).await?.unwrap()["state"], "pending");
            let out = super::execute(c, &a, &Actor::System("test")).await;
            finish(c, a.id, &out).await?;
            let got = super::poll(c, &poll).await?.unwrap();
            assert_eq!(got["state"], "approved");
            let token = got["result"]["token"].as_str().unwrap().to_owned();
            assert!(token.starts_with("af_dev_"), "{token}");
            assert!(auth::token_actor(c, &token, "x").await?.is_some());
            // Handed out once: the secret is gone from the database.
            assert_eq!(super::poll(c, &poll).await?.unwrap()["state"], "done");
            let left: Option<String> = q!("SELECT result FROM approvals WHERE id = ?1", a.id).one(c).await?;
            assert!(left.is_none());
            assert!(decide(c, &code, true, None).await.is_err(), "decided once");
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn requests_are_checked_denied_and_expire() {
        let db = Db::open_memory();
        db.run(async |c| {
            assert!(
                super::create(c, "token_create", &json!({"kind": "project", "project": "nope"}), "m", "d", None)
                    .await
                    .is_err()
            );
            assert!(
                super::create(c, "token_create", &json!({"kind": "device", "name": "x"}), "m", "d", None)
                    .await
                    .is_err()
            );
            assert!(super::create(c, "sudo", &json!({}), "m", "d", None).await.is_err());
            assert!(super::create(c, "connect", &json!({}), "", "", None).await.is_err(), "names the machine");
            let (code, poll) =
                super::create(c, "project_add", &json!({"slug": "newp", "name": "New"}), "viber@pc", "pc", None)
                    .await?;
            decide(c, &code, false, None).await?;
            assert_eq!(super::poll(c, &poll).await?.unwrap()["state"], "denied");
            let (_, poll) = super::create(c, "connect", &json!({}), "viber@pc", "", None).await?;
            q!("UPDATE approvals SET expires_at = ?1 WHERE state = 'pending'", now_ms() - 1).exec(c).await?;
            assert_eq!(super::poll(c, &poll).await?.unwrap()["state"], "expired");
            for i in 0..MAX_PENDING_PER_IP {
                super::create(c, "connect", &json!({}), &format!("m{i}"), "", Some("10.0.0.1")).await?;
            }
            assert!(
                super::create(c, "connect", &json!({}), "m", "", Some("10.0.0.1")).await.is_err(),
                "one address is cut off"
            );
            for i in MAX_PENDING_PER_IP..MAX_PENDING {
                super::create(c, "connect", &json!({}), &format!("m{i}"), "", Some(&format!("10.0.1.{i}"))).await?;
            }
            assert!(
                super::create(c, "connect", &json!({}), "m", "", Some("10.0.2.1")).await.is_err(),
                "a flood is cut off"
            );
            assert!(
                super::create(c, "project_add", &json!({"slug": "newp", "name": "New"}), "viber@pc", "pc", None)
                    .await
                    .is_ok(),
                "the owner still gets through"
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn token_requests_say_whose_token_it_is() {
        let db = Db::open_memory();
        db.run(async |c| {
            let (adm, _) = auth::create_token(c, TokenKind::Admin, "AgentFlow Consultant", None).await?;
            let (code, _) = super::create(c, "token_rotate", &json!({"id": adm}), "viber@pc", "viber@pc", None).await?;
            let what = describe(&by_code(c, &code).await?.unwrap());
            assert_eq!(
                what,
                format!("Replace the admin token \"AgentFlow Consultant\" (id {adm}); the new one goes to viber@pc")
            );
            // T-190: named by the machine that signed in, whatever the request says it is.
            let (code, _) =
                super::create(c, "token_rotate", &json!({"id": adm}), "viber@giosuelio", "viber@mothman", None).await?;
            let what = describe(&by_code(c, &code).await?.unwrap());
            assert!(what.ends_with("goes to viber@mothman (it says it's viber@giosuelio)"), "{what}");
            let (dev, _) = auth::create_token(c, TokenKind::Device, "viber@mothman", None).await?;
            let (code, _) = super::create(c, "token_revoke", &json!({"id": dev}), "viber@pc", "pc", None).await?;
            assert_eq!(pending(c).await?[0].code, code);
            assert_eq!(describe(&pending(c).await?[0]), format!("Revoke the machine viber@mothman's token (id {dev})"));
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn arguments_the_action_doesnt_know_are_refused() {
        let db = Db::open_memory();
        db.run(async |c| {
            let (adm, _) = auth::create_token(c, TokenKind::Admin, "x", None).await?;
            assert!(
                super::create(c, "token_rotate", &json!({"id": adm, "note": "your laptop's token"}), "m", "d", None)
                    .await
                    .is_err()
            );
            assert!(super::create(c, "connect", &json!({"note": "the owner's phone"}), "m", "", None).await.is_err());
            assert!(super::create(c, "project_add", &json!(["x"]), "m", "d", None).await.is_err(), "not an object");
            // What flow sends still goes through.
            let builder = json!({"name": "testbox", "threads": 16, "memory_gb": 64, "user": "builder"});
            super::create(c, "builder_create", &builder, "m", "d", None).await?;
            let long = json!({"slug": "x", "name": "x".repeat(MAX_ARGS_BYTES)});
            assert!(super::create(c, "project_add", &long, "m", "d", None).await.is_err(), "too long");
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn old_requests_are_deleted() {
        let db = Db::open_memory();
        db.run(async |c| {
            let left = async |c: &mut crate::sql::Conn| q!("SELECT count(*) FROM approvals").one::<i64>(c).await;
            let (_, poll) = super::create(c, "connect", &json!({}), "m", "", Some("1.2.3.4")).await?;
            let (code, _) = super::create(c, "connect", &json!({}), "m2", "", Some("1.2.3.4")).await?;
            decide(c, &code, false, None).await?;
            q!("UPDATE approvals SET expires_at = ?1 WHERE state = 'pending'", now_ms() - 1).exec(c).await?;
            // Expired or decided a moment ago: still there for the terminal that asked.
            assert_eq!(super::poll(c, &poll).await?.unwrap()["state"], "expired");
            assert_eq!(left(c).await?, 2);
            // A day later they're gone.
            q!("UPDATE approvals SET expires_at = ?1, decided_at = ?1", now_ms() - KEEP_MS).exec(c).await?;
            expire(c).await?;
            assert_eq!(left(c).await?, 0, "kept for ever");
            Ok(())
        })
        .await
        .unwrap();
    }

    /// `flow project setup` in a second clone: the repository is another project's. Refused when
    /// asked; and when it was taken only after the request, approving makes nothing, where it
    /// used to leave the project and a token nobody was given.
    #[tokio::test]
    async fn project_setup_with_a_taken_repository_makes_nothing() {
        let db = Db::open_memory();
        db.run(async |c| {
            let args = json!({"slug": "vinculum2", "name": "Vinculum 2", "folder": "/home/viber/vinculum2",
                              "repo": "giosuel/vinculum"});
            // Asked while the repository is free; another project takes it before the owner approves.
            let (code, _) = super::create(c, "project_create", &args, "viber@pc", "pc", None).await?;
            let a = crate::projects::create(c, "vinculum", "Vinculum", "t").await?;
            let repo = crate::projects::ProjectPatch { repo: Some("giosuel/vinculum".into()), ..Default::default() };
            crate::projects::update(c, a.id, &repo, "owner").await?;
            let ap = decide(c, &code, true, None).await?;
            let out = super::execute(c, &ap, &Actor::System("test"));
            assert!(format!("{:#}", out.await.unwrap_err()).contains("the repository of the project vinculum"));
            assert!(crate::projects::get(c, "vinculum2").await?.is_none(), "the failed setup left the project behind");
            let tokens: i64 = q!("SELECT count(*) FROM tokens").one(c).await?;
            assert_eq!(tokens, 0, "and a token nobody has");

            // Asked now, it's refused right away, whatever the case of the name.
            let args = json!({"slug": "vinculum3", "name": "Vinculum 3", "folder": "/home/viber/vinculum3",
                              "repo": "Giosuel/Vinculum"});
            let refused = super::create(c, "project_create", &args, "viber@pc", "pc", None).await.unwrap_err();
            assert!(format!("{refused:#}").contains("the repository of the project vinculum"), "{refused:#}");
            Ok(())
        })
        .await
        .unwrap();
    }
}
