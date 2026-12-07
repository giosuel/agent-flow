//! Every project as a Markdown file, readable without AgentFlow: `agentflow export` writes
//! `<data_dir>/export/<slug>.md` (or another folder). Not a backup: backing up is the server
//! admin's job (the owner, 2026-12-07: "if users use agentflow by themselves, they are responsible
//! for backing up"); our own instance's backup script runs it after each copy.

use std::fmt::Write as _;
use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::records::{self, Kind, Record};
use crate::sql::Conn;
use crate::util::fmt_utc;

pub mod sync;

/// Exports from the database at `db_path`, opened read-only: the program that runs it never
/// migrates it, so it can run beside the server, and during an install before the old server stops.
pub fn export_from(db_path: &Path, dir: &Path) -> anyhow::Result<usize> {
    let conn =
        Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    sync::export(&conn, dir)
}

fn record_md(out: &mut String, r: &Record) {
    let _ = writeln!(out, "### {} {} ({})\n", r.short_id(), r.title, r.state);
    let _ = writeln!(out, "_{} · {}_\n", r.author, fmt_utc(r.created_at));
    if !r.body.trim().is_empty() {
        let _ = writeln!(out, "{}\n", r.body.trim());
    }
    for (key, label) in [
        ("owner_words", "Owner's words"),
        ("answer_option_title", "Chosen"),
        ("answer", "Answer"),
        ("url", "Link"),
        ("tag", "Tag"),
        ("name", "Build"),
        ("estimate", "Estimate"),
    ] {
        let v = r.str(key);
        if !v.is_empty() {
            let _ = writeln!(out, "- {label}: {v}");
        }
    }
    if let Some(Value::Array(features)) = r.data.get("features") {
        for f in features {
            let _ = writeln!(out, "- Try: {}", f.get("title").and_then(Value::as_str).unwrap_or(""));
        }
    }
    out.push('\n');
}

/// One project as Markdown: its details, milestones and every record by kind.
pub async fn project_md(conn: &mut Conn, p: &crate::projects::Project) -> anyhow::Result<String> {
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
    let ms = crate::projects::milestones(conn, p.id).await?;
    if !ms.is_empty() {
        out.push_str("## Milestones\n\n");
        for m in &ms {
            let indent = if m.parent_id.is_some() { "  " } else { "" };
            let _ = writeln!(out, "{indent}- {} {} ({})", m.name, m.title, m.state);
        }
        out.push('\n');
    }
    let all = records::query(conn, &records::Query { project_id: Some(p.id), limit: 0, ..Default::default() }).await?;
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
pub async fn export(conn: &mut Conn, dir: &Path) -> anyhow::Result<usize> {
    std::fs::create_dir_all(dir)?;
    let list = crate::projects::list(conn).await?;
    for p in &list {
        let tmp = dir.join(format!(".{}.md.tmp", p.slug));
        std::fs::write(&tmp, project_md(conn, p).await?)?;
        std::fs::rename(&tmp, dir.join(format!("{}.md", p.slug)))?;
    }
    Ok(list.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_project_becomes_a_markdown_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flow.db");
        let db = crate::db::Db::open(&path).unwrap();
        db.call_blocking(|c| {
            let p = crate::projects::sync::create(c, "vinculum", "Vinculum", "t")?;
            records::sync::create(
                c,
                p.id,
                "vinculum",
                records::NewRecord {
                    kind: Some(Kind::Decision),
                    title: "Tabs on the left".into(),
                    body: "Fits 11 categories.".into(),
                    ..Default::default()
                },
            )?;
            Ok(())
        })
        .unwrap();
        let out = dir.path().join("export");
        assert_eq!(export_from(&path, &out).unwrap(), 1);
        let md = std::fs::read_to_string(out.join("vinculum.md")).unwrap();
        assert!(md.starts_with("# Vinculum") && md.contains("Tabs on the left (current)") && md.contains("Fits 11"));
        assert!(std::fs::read_dir(&out).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with('.')));
    }
}
