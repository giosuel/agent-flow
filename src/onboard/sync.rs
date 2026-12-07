//! The rusqlite versions of onboard's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::auth::{self, TokenKind};
use crate::projects::{self, NewMilestone, ProjectPatch};
use crate::util::expand_home;
use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use std::path::{Path, PathBuf};

use super::*;

/// The database part: project, details, M0, token. Returns the token's secret. Without a folder
/// (created on the page, set up later with `flow project setup`), the folder and machine come
/// when it's set up.
pub fn create_records(
    c: &Connection,
    p: &NewProject,
    folder: Option<&Path>,
    machine: Option<&str>,
    with_token: bool,
    by: &crate::auth::Actor,
) -> anyhow::Result<(i64, Option<String>)> {
    // All of it or none; inside a caller's transaction, what the caller adds belongs to it too.
    crate::db::atomic(c, |tx| create_records_in(tx, p, folder, machine, with_token, by))
}

pub fn create_records_in(
    tx: &Connection,
    p: &NewProject,
    folder: Option<&Path>,
    machine: Option<&str>,
    with_token: bool,
    by: &crate::auth::Actor,
) -> anyhow::Result<(i64, Option<String>)> {
    // The person who made it on the page or approved it: the author of its first records, and
    // the one who answers for its token.
    let who = by.name();
    let project = projects::sync::create(tx, &p.slug, p.name.trim(), &who)?;
    let patch = ProjectPatch {
        description: Some(p.description.clone()),
        checkout: folder.map(|f| f.display().to_string()),
        machine: machine.map(str::to_owned),
        model: Some(p.model.clone()),
        effort: Some(p.effort.clone()),
        ..Default::default()
    };
    projects::sync::update(tx, project.id, &patch, &who)?;
    // The stack and platform start the project document (the owner, 2026-11-12).
    let mut doc = String::new();
    if !p.stack.is_empty() {
        doc.push_str(&format!("## Tech stack\n\n{}\n\n", p.stack.join(" · ")));
    }
    if !p.platform.trim().is_empty() {
        doc.push_str(&format!("## Platform\n\n{}\n\n", p.platform.trim()));
    }
    if !doc.is_empty() {
        crate::projectdoc::sync::set(tx, project.id, &doc, &who, "started with the project")?;
    }
    projects::sync::add_milestone(
        tx,
        project.id,
        &NewMilestone { name: "M0", title: "Getting started", description: "", parent: None, before: None },
        &who,
    )?;
    let secret = match with_token {
        true => Some(auth::sync::create_token_as(tx, TokenKind::Project, p.name.trim(), Some(&p.slug), by)?.1),
        // Set up later: the setup code brings the token.
        false => None,
    };
    Ok((project.id, secret))
}

/// A setup code for a project: what the page shows for `flow project setup` on a machine (the
/// owner, 2026-11-13). It's traded once for the project's token, so it's long enough not to be
/// guessed: twelve characters without look-alikes, about 59 bits, valid 15 minutes.
/// `by` asked for it: the token it's traded for counts as approved by them, so no code is made
/// for someone removed or set up again while they asked (`auth::require_standing`).
pub fn new_setup_code(c: &Connection, project_id: i64, by: &auth::Actor) -> anyhow::Result<String> {
    const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
    let raw = crate::util::random_bytes::<12>();
    let s: String = raw.iter().map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char).collect();
    let code = format!("{}-{}-{}", &s[..4], &s[4..8], &s[8..]);
    let now = crate::util::now_ms();
    c.execute(
        "INSERT INTO setup_codes (hash, project_id, created_at, expires_at, made_by) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![
            crate::util::hash_secret(&code),
            project_id,
            now,
            now + SETUP_CODE_MINUTES * 60_000,
            by.person()
        ],
    )?;
    let id = c.last_insert_rowid();
    if let Err(e) = auth::sync::require_standing(c, by) {
        c.execute("DELETE FROM setup_codes WHERE id = ?1", [id])?;
        return Err(e);
    }
    Ok(code)
}

/// Trades a setup code for a new token of its project (once). Returns the project and the token.
pub fn redeem_setup_code(c: &mut Connection, code: &str, machine: &str) -> anyhow::Result<(projects::Project, String)> {
    let code = code.trim().to_uppercase();
    let tx = c.transaction()?;
    let now = crate::util::now_ms();
    let found: Option<(i64, Option<i64>)> = tx
        .query_row(
            "UPDATE setup_codes SET used_at = ?1, used_by = ?2 WHERE hash = ?3 AND used_at IS NULL AND expires_at > ?1
             RETURNING project_id, made_by",
            rusqlite::params![now, machine, crate::util::hash_secret(&code)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((project_id, made_by)) = found else {
        bail!("that setup code is unknown, used or expired; make a new one on the project's page")
    };
    let p = projects::sync::get_by_id(&tx, project_id)?;
    let name = format!("{} on {machine}", p.name);
    let (_, secret) = auth::sync::create_token_by(&tx, TokenKind::Project, &name, Some(&p.slug), made_by)?;
    tx.commit()?;
    Ok((p, secret))
}

/// The project is set up in this folder on this machine (what `flow project setup` reports).
pub fn mark_set_up(c: &Connection, project_id: i64, folder: &str, machine: &str) -> anyhow::Result<()> {
    let folder = folder.trim();
    if folder.is_empty() || !folder.starts_with('/') || folder.len() > 500 || folder.chars().any(char::is_control) {
        bail!("the folder must be an absolute path");
    }
    crate::approvals::check_machine(machine)?;
    let host = machine.rsplit('@').next().unwrap_or(machine);
    let patch =
        ProjectPatch { checkout: Some(folder.to_owned()), machine: Some(host.to_owned()), ..Default::default() };
    projects::sync::update(c, project_id, &patch, "flow project setup")?;
    Ok(())
}
