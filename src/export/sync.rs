//! The rusqlite versions of export's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::records::{self, Kind, Record};
use crate::util::fmt_utc;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde_json::Value;
use std::fmt::Write as _;
use std::path::Path;

use super::*;

/// One project as Markdown: its details, milestones and every record by kind.
pub fn project_md(conn: &Connection, p: &crate::projects::Project) -> anyhow::Result<String> {
    let mut out = String::new();
    let _ = writeln!(out, "# {}\n", p.name);
    if !p.description.is_empty() {
        let _ = writeln!(out, "{}\n", p.description);
    }
    for (label, v) in [("Repository", &p.repo), ("Checkout", &p.checkout), ("Status", &p.status)] {
        if !v.is_empty() {
            let _ = writeln!(out, "- {label}: {v}");
        }
    }
    out.push('\n');
    let ms = crate::projects::sync::milestones(conn, p.id)?;
    if !ms.is_empty() {
        out.push_str("## Milestones\n\n");
        for m in &ms {
            let indent = if m.parent_id.is_some() { "  " } else { "" };
            let _ = writeln!(out, "{indent}- {} {} ({})", m.name, m.title, m.state);
        }
        out.push('\n');
    }
    let all = records::sync::query(conn, &records::Query { project_id: Some(p.id), limit: 0, ..Default::default() })?;
    for kind in Kind::ALL {
        let mut list: Vec<&Record> = all.iter().filter(|r| r.kind == kind).collect();
        if list.is_empty() {
            continue;
        }
        list.sort_by_key(|r| r.number);
        let _ = writeln!(out, "## {}\n", kind.label());
        for r in list {
            record_md(&mut out, r);
        }
    }
    Ok(out)
}

/// Writes every project's Markdown; returns how many.
pub fn export(conn: &Connection, dir: &Path) -> anyhow::Result<usize> {
    std::fs::create_dir_all(dir)?;
    let list = crate::projects::sync::list(conn)?;
    for p in &list {
        let tmp = dir.join(format!(".{}.md.tmp", p.slug));
        std::fs::write(&tmp, project_md(conn, p)?)?;
        std::fs::rename(&tmp, dir.join(format!("{}.md", p.slug)))?;
    }
    Ok(list.len())
}
