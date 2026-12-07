//! The rusqlite versions of tokens's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::auth::{self, TokenKind};
use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension};
use std::path::{Path, PathBuf};

use super::*;

/// The active tokens [`rotate`] reaches (Settings offers Rotate for those).
pub fn rotatable(conn: &Connection, dir: &Path) -> anyhow::Result<std::collections::HashSet<i64>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, t.kind, t.name, p.slug, t.hash FROM tokens t LEFT JOIN projects p ON p.id = t.project_id
         WHERE t.revoked_at IS NULL AND t.kind IN ('project', 'admin')",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Vec<u8>>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter(|(_, kind, name, project, hash)| {
            kind.parse().is_ok_and(|k| rotates_here(k, &token_path(dir, project.as_deref(), name), hash))
        })
        .map(|(id, ..)| id)
        .collect())
}

/// Replaces a project or admin token with a new one, writes it to its file and revokes the old
/// one. Tokens that live elsewhere (see [`rotates_here`]) are replaced from there instead.
/// The new one counts as approved by `by`, the person who pressed Rotate.
pub fn rotate(conn: &mut Connection, id: i64, dir: &Path, by: &auth::Actor) -> anyhow::Result<(i64, PathBuf)> {
    let tx = conn.transaction()?;
    let row = tx
        .query_row(
            "SELECT t.kind, t.name, p.slug, t.hash FROM tokens t LEFT JOIN projects p ON p.id = t.project_id
             WHERE t.id = ?1 AND t.revoked_at IS NULL",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((kind, name, project, hash)) = row else { bail!("no active token {id}") };
    let kind: TokenKind = kind.parse()?;
    if !rotates_here(kind, &token_path(dir, project.as_deref(), &name), &hash) {
        match kind {
            TokenKind::Device => bail!("device tokens can't be rotated here; revoke it and add a new one"),
            TokenKind::Builder => bail!("a builder's token is on its own machine; run flow builder add there again"),
            TokenKind::Project => bail!(
                "this token's file isn't in {} here: the project was set up with it on another machine; run flow project setup there for a new token",
                dir.display()
            ),
            TokenKind::Admin => bail!(
                "this token's file isn't in {} here: it was handed to the machine that asked for it; run flow token rotate {id} there",
                dir.display()
            ),
        }
    }
    let path = token_path(dir, project.as_deref(), &name);
    // An admin token's file is named after the token: never over a project's file.
    if project.is_none() {
        let stem = file_stem(&name);
        let taken: bool =
            tx.query_row("SELECT EXISTS (SELECT 1 FROM projects WHERE slug = ?1)", [&stem], |r| r.get(0))?;
        if taken {
            bail!("its file would be the project {stem}'s token file; revoke it and create one with another name");
        }
    }
    let (new_id, secret) = auth::sync::create_token_as(&tx, kind, &name, project.as_deref(), by)?;
    auth::sync::revoke_token(&tx, id)?;
    // Write the file before committing: if writing fails, the old token stays valid.
    write_token_file(&path, &secret)?;
    tx.commit()?;
    Ok((new_id, path))
}
