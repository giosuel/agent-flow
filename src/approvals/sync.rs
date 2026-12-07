//! The rusqlite versions of approvals's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::auth::{self, Actor, TokenKind};
use crate::util::{hash_secret, new_secret, now_ms};
use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::*;

pub fn row(r: &rusqlite::Row) -> rusqlite::Result<Approval> {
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
pub fn with_whose(c: &Connection, mut a: Approval) -> anyhow::Result<Approval> {
    if !matches!(a.action.as_str(), "token_revoke" | "token_rotate") {
        return Ok(a);
    }
    let id = a.args.get("id").and_then(Value::as_i64).unwrap_or(0);
    let found: Option<(String, String, Option<String>)> = c
        .query_row(
            "SELECT t.kind, t.name, p.slug FROM tokens t LEFT JOIN projects p ON p.id = t.project_id WHERE t.id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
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

/// Requests past their time are expired, and results nobody fetched are dropped.
pub fn expire(c: &Connection) -> anyhow::Result<()> {
    let now = now_ms();
    c.execute("UPDATE approvals SET state = 'expired' WHERE state = 'pending' AND expires_at <= ?1", [now])?;
    // A result waits 10 minutes from the owner's decision for flow to fetch it, then goes.
    c.execute(
        "UPDATE approvals SET result = NULL WHERE result IS NOT NULL AND coalesce(decided_at, expires_at) + ?2 <= ?1",
        params![now, MINUTES * 60_000],
    )?;
    // Nothing else removes them, and anyone may ask to connect.
    c.execute(
        "DELETE FROM approvals WHERE state != 'pending' AND coalesce(decided_at, expires_at) + ?2 <= ?1",
        params![now, KEEP_MS],
    )?;
    Ok(())
}

pub fn by_code(c: &Connection, code: &str) -> anyhow::Result<Option<Approval>> {
    expire(c)?;
    let code = code.trim().to_uppercase();
    let found = c.query_row(&format!("SELECT {COLUMNS} FROM approvals WHERE code = ?1"), [code], row).optional()?;
    found.map(|a| with_whose(c, a)).transpose()
}

/// The requests waiting now, newest first (the owner's list).
pub fn pending(c: &Connection) -> anyhow::Result<Vec<Approval>> {
    expire(c)?;
    let mut st =
        c.prepare(&format!("SELECT {COLUMNS} FROM approvals WHERE state = 'pending' ORDER BY created_at DESC"))?;
    let all = st.query_map([], row)?.collect::<Result<Vec<_>, _>>()?;
    all.into_iter().map(|a| with_whose(c, a)).collect()
}

/// A person's answer, kept with who gave it. Only a pending request can be decided; the caller
/// then does it (see [`execute`]) and records the outcome with [`finish`].
pub fn decide(c: &Connection, code: &str, approve: bool, by: Option<i64>) -> anyhow::Result<Approval> {
    let a = by_code(c, code)?.context("no such request")?;
    if a.state != "pending" {
        bail!("this request is {} already", a.state);
    }
    let state = if approve { "approved" } else { "denied" };
    // One decision: a second press (a double click) finds it decided and does nothing.
    let n = c.execute(
        "UPDATE approvals SET state = ?1, decided_at = ?2, decided_by = ?4 WHERE id = ?3 AND state = 'pending'",
        params![state, now_ms(), a.id, by],
    )?;
    if n != 1 {
        bail!("this request was decided a moment ago");
    }
    Ok(Approval { state: state.into(), ..a })
}

/// Records what came of an approved request: its result for the poller, or why it failed.
pub fn finish(c: &Connection, id: i64, outcome: &anyhow::Result<Value>) -> anyhow::Result<()> {
    match outcome {
        Ok(v) => c.execute("UPDATE approvals SET result = ?1 WHERE id = ?2", params![v.to_string(), id])?,
        Err(e) => {
            c.execute("UPDATE approvals SET state = 'failed', error = ?1 WHERE id = ?2", params![format!("{e:#}"), id])?
        }
    };
    Ok(())
}

/// What flow sees when it polls: the state, and once approved, the result (handed out once).
pub fn poll(c: &Connection, secret: &str) -> anyhow::Result<Option<Value>> {
    expire(c)?;
    type Polled = (i64, String, Option<String>, Option<String>, Option<i64>);
    let found: Option<Polled> = c
        .query_row(
            "SELECT id, state, result, error, fetched_at FROM approvals WHERE poll_hash = ?1",
            [hash_secret(secret)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((id, state, result, error, fetched)) = found else { return Ok(None) };
    match (state.as_str(), result) {
        ("approved", Some(result)) => {
            c.execute(
                "UPDATE approvals SET state = 'done', result = NULL, fetched_at = ?1 WHERE id = ?2",
                params![now_ms(), id],
            )?;
            let result: Value = serde_json::from_str(&result).unwrap_or(Value::Null);
            Ok(Some(json!({"state": "approved", "result": result})))
        }
        // Approved, and the server is still doing it: flow keeps waiting.
        ("approved", None) => Ok(Some(json!({"state": "pending"}))),
        ("done", _) if fetched.is_some() => Ok(Some(json!({"state": "done"}))),
        (state, _) => Ok(Some(json!({"state": state, "error": error}))),
    }
}

/// Checks a request's arguments before anyone is asked, so the owner only sees things that can
/// be done.
pub fn check_args(c: &Connection, action: &str, args: &Value) -> anyhow::Result<()> {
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
                    crate::projects::sync::require(c, &s("project"))?;
                }
                TokenKind::Admin => {}
                TokenKind::Device => bail!("a machine's token comes from flow connect"),
                TokenKind::Builder => bail!("a builder's token comes from flow builder add"),
            }
            if s("name").is_empty() && kind != TokenKind::Project {
                bail!("give the token a name");
            }
            // An admin token writes under its name: not a person's (the second review).
            if kind == TokenKind::Admin && crate::people::sync::name_owner(c, &s("name"))?.is_some() {
                bail!("{:?} is a person's name here; give the token another name", s("name"));
            }
            Ok(())
        }
        "token_revoke" | "token_rotate" => {
            let id = n("id").context("which token (its id, from flow token list)")?;
            let active: bool = c
                .query_row("SELECT revoked_at IS NULL FROM tokens WHERE id = ?1", [id], |r| r.get(0))
                .optional()?
                .unwrap_or(false);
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
            if crate::projects::sync::get(c, &s("slug"))?.is_some() {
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
                if let Some(slug) = crate::projects::sync::repo_taken(c, &repo, 0)? {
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
            let name = crate::remote::sync::same_name(c, &name)?.unwrap_or(name);
            if crate::remote::sync::has_token(c, &name)? {
                bail!("a builder called {name} exists already");
            }
            Ok(())
        }
        "builder_remove" => {
            let name = s("name");
            let known: bool =
                c.query_row("SELECT EXISTS (SELECT 1 FROM build_servers WHERE name = ?1)", [&name], |r| r.get(0))?;
            if !known {
                bail!("no builder called {name}");
            }
            Ok(())
        }
        "import_prs" => {
            let p = crate::projects::sync::require(c, &s("project"))?;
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
pub fn create(
    c: &Connection,
    action: &str,
    args: &Value,
    machine: &str,
    requested_by: &str,
    ip: Option<&str>,
) -> anyhow::Result<(String, String)> {
    sync::expire(c)?;
    // Anyone may ask to connect: those requests have their own limits, overall and per address,
    // so they can't crowd out the owner's own requests (from connected machines, per machine).
    let count = |sql: &str, p: &dyn rusqlite::ToSql| -> rusqlite::Result<i64> { c.query_row(sql, [p], |r| r.get(0)) };
    let full = if requested_by.is_empty() {
        count("SELECT count(*) FROM approvals WHERE state = 'pending' AND requested_by = ?1", &"")? >= MAX_PENDING
            || count("SELECT count(*) FROM approvals WHERE state = 'pending' AND requested_by = '' AND ip IS ?1", &ip)?
                >= MAX_PENDING_PER_IP
    } else {
        count("SELECT count(*) FROM approvals WHERE state = 'pending' AND requested_by = ?1", &requested_by)?
            >= MAX_PENDING_PER_IP
    };
    if full {
        bail!("too many requests are waiting for approval; try again in a few minutes");
    }
    check_args(c, action, args)?;
    let machine = check_machine(machine)?;
    // A connected machine's token is named after it, and writes under that name.
    if action == "connect" && crate::people::sync::name_owner(c, &machine)?.is_some() {
        bail!("{machine:?} is a person's name here; name the machine like viber@mothman");
    }
    let poll = new_secret("af_apv_");
    let now = now_ms();
    // A clash of six characters is unlikely but possible: try a few.
    for _ in 0..5 {
        let code = new_code();
        let done = c.execute(
            "INSERT OR IGNORE INTO approvals (code, poll_hash, action, args, machine, requested_by, ip, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![code, hash_secret(&poll), action, args.to_string(), machine, requested_by, ip, now, now + MINUTES * 60_000],
        )?;
        if done == 1 {
            return Ok((code, poll));
        }
    }
    bail!("couldn't make a code; try again")
}

/// Does an approved request that needs only the database: everything but importing PRs, which
/// asks GitHub first (see the web handler). `by` approved it, so it's done as them: what it
/// writes carries their name, and the tokens it makes are theirs to answer for (they go when the
/// person is removed). Approving and doing are two database calls: a token isn't made for someone
/// removed or set up again between them (`auth::create_token_as`).
pub fn execute(c: &mut Connection, a: &Approval, by: &Actor) -> anyhow::Result<Value> {
    let who = by.name();
    let s = |k: &str| a.args.get(k).and_then(Value::as_str).unwrap_or("").trim().to_owned();
    let n = |k: &str| a.args.get(k).and_then(Value::as_i64).unwrap_or(0);
    match a.action.as_str() {
        "connect" => {
            let (id, secret) = auth::sync::create_token_as(c, TokenKind::Device, &a.machine, None, by)?;
            Ok(json!({"token": secret, "id": id, "name": a.machine}))
        }
        "token_create" => {
            let kind: TokenKind = s("kind").parse()?;
            let project = (kind == TokenKind::Project).then(|| s("project"));
            let name = if s("name").is_empty() { format!("{} agent", s("project")) } else { s("name") };
            let (id, secret) = auth::sync::create_token_as(c, kind, &name, project.as_deref(), by)?;
            Ok(json!({"token": secret, "id": id, "name": name}))
        }
        "token_revoke" => {
            if !auth::sync::revoke_token(c, n("id"))? {
                bail!("no active token {}", n("id"));
            }
            Ok(json!({"revoked": n("id")}))
        }
        "token_rotate" => {
            let tx = c.transaction()?;
            let (kind, name, project): (String, String, Option<String>) = tx
                .query_row(
                    "SELECT t.kind, t.name, p.slug FROM tokens t LEFT JOIN projects p ON p.id = t.project_id
                     WHERE t.id = ?1 AND t.revoked_at IS NULL",
                    [n("id")],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
                .with_context(|| format!("no active token {}", n("id")))?;
            let (id, secret) = auth::sync::create_token_as(&tx, kind.parse()?, &name, project.as_deref(), by)?;
            auth::sync::revoke_token(&tx, n("id"))?;
            tx.commit()?;
            Ok(json!({"token": secret, "id": id, "name": name, "replaces": n("id")}))
        }
        "project_add" => {
            let p = crate::projects::sync::create(c, &s("slug"), &s("name"), &who)?;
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
            let secret = crate::db::atomic(c, |c| {
                let (id, secret) = crate::onboard::sync::create_records(c, &new, Some(&folder), Some(&host), true, by)?;
                if !s("repo").is_empty() {
                    let patch = crate::projects::ProjectPatch { repo: Some(s("repo")), ..Default::default() };
                    crate::projects::sync::update(c, id, &patch, &who)?;
                }
                anyhow::Ok(secret)
            })?;
            Ok(json!({"project": new.slug, "name": new.name, "token": secret}))
        }
        // `flow builder add`: the builder and a token that can only connect as it.
        "builder_create" => {
            let tx = c.transaction()?;
            let threads = a.args.get("threads").and_then(Value::as_f64).unwrap_or(8.0);
            let memory = a.args.get("memory_gb").and_then(Value::as_f64).unwrap_or(16.0);
            let name = s("name");
            let b = crate::config::BuildServer {
                name: crate::remote::sync::same_name(&tx, &name)?.unwrap_or(name),
                // Starting limits from the machine: a quarter of its threads and memory free
                // before another job starts, an eighth of its memory kept for its user.
                min_threads: (threads / 4.0).round().max(1.0),
                min_memory_gb: (memory / 4.0).round().max(2.0),
                reserve_memory_gb: (memory / 8.0).round().max(1.0),
                ..Default::default()
            };
            crate::remote::sync::add_daemon(&tx, &b)?;
            let (id, secret) = auth::sync::create_token_as(&tx, TokenKind::Builder, &b.name, None, by)?;
            tx.commit()?;
            Ok(
                json!({"token": secret, "id": id, "name": b.name, "min_threads": b.min_threads, "min_memory_gb": b.min_memory_gb, "reserve_memory_gb": b.reserve_memory_gb}),
            )
        }
        "builder_remove" => {
            crate::remote::sync::remove_server(c, &s("name"))?;
            crate::builders::hub().drop_builder(&s("name"));
            Ok(json!({"removed": s("name")}))
        }
        other => bail!("{other} isn't done here"),
    }
}
