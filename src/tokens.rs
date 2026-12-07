//! Token files for Claude Code's `headersHelper`: each project's token (and the consultant's) is
//! written to `~/.config/agentflow/tokens/<name>.token`, mode 600, and read when the agent connects.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

use crate::auth::{self, TokenKind};
use crate::q;
use crate::sql::Conn;

/// The file a project's or the consultant's token lives in.
pub fn token_path(dir: &Path, project: Option<&str>, name: &str) -> PathBuf {
    let stem = match project {
        Some(slug) => slug.to_owned(),
        None => file_stem(name),
    };
    dir.join(format!("{stem}.token"))
}

/// "Viber Consultant" → "viber-consultant"
fn file_stem(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_owned();
    if out.is_empty() { "token".into() } else { out }
}

/// Writes a token file atomically, readable only by the agents' user (see [`crate::hands`]).
pub fn write_token_file(path: &Path, secret: &str) -> anyhow::Result<()> {
    crate::hands::run(crate::hands::Job::WriteToken { path: path.to_owned(), secret: secret.to_owned() })
}

pub(crate) fn write_token_file_here(path: &Path, secret: &str) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let dir = path.parent().context("token path has no folder")?;
    std::fs::create_dir_all(dir)?;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    let tmp = dir.join(format!(".{}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("token")));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    writeln!(f, "{secret}")?;
    f.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Whether a token file holds this token (by its hash, as the database keeps it).
pub(crate) fn file_holds(path: &Path, hash: &[u8]) -> bool {
    std::fs::read_to_string(path).is_ok_and(|t| crate::util::hash_secret(t.trim()) == hash)
}

/// Whether [`rotate`] reaches a token's holder: only a token whose file in this machine's token
/// folder holds it, since that is where its holder reads it. Decided per token, by the file
/// (T-190): a project has a token for each machine it was set up on but one `machine`, the last
/// one set up (and free text besides), and an admin token handed to the machine that asked for it
/// has no file here. A machine's and a builder's token live on their own machines. A new token
/// written here for any of those would cut its holder off.
pub fn rotates_here(kind: TokenKind, file: &Path, hash: &[u8]) -> bool {
    match kind {
        TokenKind::Device | TokenKind::Builder => false,
        // The file is the agents' user's: on a system install only its helper reads it.
        TokenKind::Admin | TokenKind::Project => {
            crate::hands::run(crate::hands::Job::TokenHolds { path: file.to_owned(), hash: hash.to_vec() })
                .unwrap_or(false)
        }
    }
}

/// The active tokens [`rotate`] reaches (Settings offers Rotate for those).
pub async fn rotatable(conn: &mut Conn, dir: &Path) -> anyhow::Result<std::collections::HashSet<i64>> {
    let rows =
        q!("SELECT t.id, t.kind, t.name, p.slug, t.hash FROM tokens t LEFT JOIN projects p ON p.id = t.project_id
         WHERE t.revoked_at IS NULL AND t.kind IN ('project', 'admin')")
        .rows(conn)
        .await
        .map(|v| {
            v.into_iter().map(|r| -> anyhow::Result<_> {
                let r = &r;
                Ok((
                    r.get::<i64>(0)?,
                    r.get::<String>(1)?,
                    r.get::<String>(2)?,
                    r.get::<Option<String>>(3)?,
                    r.get::<Vec<u8>>(4)?,
                ))
            })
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
pub async fn rotate(conn: &mut Conn, id: i64, dir: &Path, by: &auth::Actor) -> anyhow::Result<(i64, PathBuf)> {
    let mut tx = crate::sql::tx(conn).await?;
    let row = q!(
        "SELECT t.kind, t.name, p.slug, t.hash FROM tokens t LEFT JOIN projects p ON p.id = t.project_id
             WHERE t.id = ?1 AND t.revoked_at IS NULL",
        id
    )
    .opt(&mut tx)
    .await
    .and_then(|o| {
        o.map(|r| -> anyhow::Result<_> {
            let r = &r;
            Ok((r.get::<String>(0)?, r.get::<String>(1)?, r.get::<Option<String>>(2)?, r.get::<Vec<u8>>(3)?))
        })
        .transpose()
    })?;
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
        let taken: bool = q!("SELECT EXISTS (SELECT 1 FROM projects WHERE slug = ?1)", &stem).one(&mut tx).await?;
        if taken {
            bail!("its file would be the project {stem}'s token file; revoke it and create one with another name");
        }
    }
    let (new_id, secret) = auth::create_token_as(&mut tx, kind, &name, project.as_deref(), by).await?;
    auth::revoke_token(&mut tx, id).await?;
    // Write the file before committing: if writing fails, the old token stays valid.
    write_token_file(&path, &secret)?;
    tx.commit().await?;
    Ok((new_id, path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[tokio::test]
    async fn rotate_writes_the_file_and_revokes() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_memory();
        db.run(async |c| {
            q!("INSERT INTO projects (slug, name, created_at) VALUES ('vinculum', 'Vinculum', 0)").exec(c).await?;
            let (old, old_secret) =
                auth::create_token(c, TokenKind::Project, "Vinculum agent", Some("vinculum")).await?;
            write_token_file_here(&dir.path().join("vinculum.token"), &old_secret)?;
            let (new, path) = rotate(c, old, dir.path(), &auth::Actor::System("test")).await?;
            assert_ne!(old, new);
            assert_eq!(path, dir.path().join("vinculum.token"));
            let secret = std::fs::read_to_string(&path)?.trim().to_owned();
            assert!(auth::token_actor(c, &old_secret, "x").await?.is_none());
            assert_eq!(auth::token_actor(c, &secret, "x").await?.unwrap().project(), Some("vinculum"));
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);

            let (dev, _) = auth::create_token(c, TokenKind::Device, "laptop", None).await?;
            assert!(rotate(c, dev, dir.path(), &auth::Actor::System("test")).await.is_err());
            let (adm, adm_secret) = auth::create_token(c, TokenKind::Admin, "Viber Consultant", None).await?;
            assert!(
                rotate(c, adm, dir.path(), &auth::Actor::System("test")).await.is_err(),
                "an admin token without its file here"
            );
            write_token_file_here(&dir.path().join("viber-consultant.token"), &adm_secret)?;
            assert_eq!(
                rotate(c, adm, dir.path(), &auth::Actor::System("test")).await?.1,
                dir.path().join("viber-consultant.token")
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rotate_only_where_the_file_is_the_holders() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_memory();
        db.run(async |c| {
            // A builder keeps its token on its own machine.
            let (b, b_secret) = auth::create_token(c, TokenKind::Builder, "headquarters", None).await?;
            assert!(rotate(c, b, dir.path(), &auth::Actor::System("test")).await.is_err(), "a builder's token");
            assert!(auth::token_actor(c, &b_secret, "x").await?.is_some(), "the builder's token still works");
            assert!(!dir.path().join("headquarters.token").exists());
            // So does a project set up on another machine.
            q!("INSERT INTO projects (slug, name, machine, created_at) VALUES ('faraway', 'Faraway', 'not-this-host', 0)").exec(c).await?;
            let (p, p_secret) = auth::create_token(c, TokenKind::Project, "Faraway agent", Some("faraway")).await?;
            assert!(rotate(c, p, dir.path(), &auth::Actor::System("test")).await.is_err(), "a project on another machine");
            assert!(auth::token_actor(c, &p_secret, "x").await?.is_some());
            assert!(!dir.path().join("faraway.token").exists());
            // An admin token named like a project would overwrite that project's file.
            let (a, _) = auth::create_token(c, TokenKind::Admin, "Faraway", None).await?;
            assert!(rotate(c, a, dir.path(), &auth::Actor::System("test")).await.is_err(), "an admin token named like a project");
            assert!(!dir.path().join("faraway.token").exists());
            Ok(())
        }).await
        .unwrap();
    }

    /// T-190: a project has one token per machine but one `machine`, the last one set up.
    #[tokio::test]
    async fn rotate_is_decided_per_token() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_memory();
        db.run(async |c| {
            let here = crate::machine::hostname();
            q!("INSERT INTO projects (slug, name, created_at) VALUES ('lituus', 'Lituus', 0)").exec(c).await?;
            let id: i64 = q!("SELECT id FROM projects WHERE slug = 'lituus'").one(c).await?;
            // Set up here, then on mothman (its own token, as redeem_setup_code names it), then
            // here again: `machine` is this host once more.
            let (local, local_secret) = auth::create_token(c, TokenKind::Project, "Lituus", Some("lituus")).await?;
            write_token_file_here(&dir.path().join("lituus.token"), &local_secret)?;
            let (far, far_secret) =
                auth::create_token(c, TokenKind::Project, "Lituus on viber@mothman", Some("lituus")).await?;
            crate::onboard::mark_set_up(c, id, "/home/viber/lituus", "viber@mothman").await?;
            crate::onboard::mark_set_up(c, id, "/home/viber/lituus", &format!("viber@{here}")).await?;
            // Rotating mothman's token here would overwrite the local agent's file and cut mothman
            // off.
            assert!(
                rotate(c, far, dir.path(), &auth::Actor::System("test")).await.is_err(),
                "mothman's token was rotated here"
            );
            assert!(auth::token_actor(c, &far_secret, "x").await?.is_some());
            assert_eq!(std::fs::read_to_string(dir.path().join("lituus.token"))?.trim(), local_secret);
            assert_eq!(
                rotatable(c, dir.path()).await?,
                std::collections::HashSet::from([local]),
                "Settings offers the local one"
            );
            // The label is free text ("e.g. giosuel.ch"); the token's file is here all the same.
            q!("UPDATE projects SET machine = 'giosuel.ch' WHERE id = ?1", id).exec(c).await?;
            assert!(
                rotate(c, local, dir.path(), &auth::Actor::System("test")).await.is_ok(),
                "the token's file is in this machine's token folder"
            );
            Ok(())
        })
        .await
        .unwrap();
    }
}
