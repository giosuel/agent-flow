//! The rusqlite versions of notes's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use anyhow::bail;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use std::path::{Path, PathBuf};

use super::*;

/// What a note belongs to: a record of the project ("T-12") or a step or milestone ("P9.R").
pub fn target(
    c: &rusqlite::Connection,
    project: &crate::projects::Project,
    what: &str,
) -> anyhow::Result<(Option<crate::records::Record>, Option<i64>)> {
    if what.is_empty() {
        return Ok((None, None));
    }
    if let Ok(r) = crate::records::RecordRef::parse(what)
        && let Some(rec) = crate::records::sync::try_find(c, &r, Some(&project.slug))?
    {
        if rec.project_id != project.id {
            bail!("{} belongs to another project", rec.ref_id);
        }
        return Ok((Some(rec), None));
    }
    match crate::projects::sync::find_milestone(c, project.id, what) {
        Ok(m) => Ok((None, Some(m.id))),
        Err(_) => bail!("{} has no record or step {what:?}", project.slug),
    }
}
