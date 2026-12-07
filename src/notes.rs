//! Notes: any file or a short text an agent hands in, with a name and a category (the owner,
//! 2026-11-12: "some generic upload "note" endpoint so agents can submit any kind of files, like
//! morning reports, estimates, etc."; technical notes and known issues "fit together with the notes").
//! Each is a record (N-4): title = name, body = the text of a text note; data = category, the file,
//! and when it should come back to the agent (a date, or a condition such as "when Loro updates").
//! Files are kept in `<data_dir>/notes/<project>/N-4.<ext>`, older versions beside it; they're only
//! ever downloaded, never shown as a page, except Markdown and plain text, which the page renders.

use std::path::{Path, PathBuf};

use crate::sql::Conn;
use anyhow::bail;

pub mod sync;

/// The largest file accepted.
pub const MAX_BYTES: usize = 25 * 1024 * 1024;

/// A file's extension, from its name: lowercase letters and digits, up to 8; "bin" otherwise.
pub fn ext_of(name: &str) -> String {
    let e = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    if !e.is_empty() && e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()) { e } else { "bin".into() }
}

/// Text the page may show: Markdown and plain text (not HTML or SVG: never served from our origin).
pub fn readable(ext: &str) -> bool {
    matches!(ext, "md" | "markdown" | "txt" | "log" | "csv" | "tsv" | "json" | "toml" | "yaml" | "yml")
}

pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("notes")
}

/// Where a note's file is kept (`version` > 0 for an older one). Slugs, numbers and extensions
/// are checked values, so the path stays inside the folder.
pub fn path(data_dir: &Path, slug: &str, number: i64, ext: &str, version: i64) -> PathBuf {
    let name = if version > 0 { format!("N-{number}.v{version}.{ext}") } else { format!("N-{number}.{ext}") };
    dir(data_dir).join(slug).join(name)
}

/// An older version's file: its path, extension and the name it was uploaded with ("" if not
/// known). Each version keeps its own extension in the note's data (`older`); a version kept
/// before that is the one file named `N-<n>.v<version>.*` (T-177).
pub fn version_file(
    data_dir: &Path,
    slug: &str,
    number: i64,
    data: &serde_json::Value,
    version: i64,
) -> Option<(PathBuf, String, String)> {
    let kept = data.get("older").and_then(|o| o.get(version.to_string()));
    let ext = match kept.and_then(|k| k.get("ext")).and_then(|e| e.as_str()) {
        Some(e) => e.to_owned(),
        None => {
            let prefix = format!("N-{number}.v{version}.");
            std::fs::read_dir(dir(data_dir).join(slug))
                .ok()?
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .find_map(|n| n.strip_prefix(&prefix).map(str::to_owned))?
        }
    };
    // Only an extension as uploads have them, so the path stays inside the folder.
    if ext_of(&format!("x.{ext}")) != ext {
        return None;
    }
    let current = data.get("filename").and_then(|f| f.as_str()).unwrap_or("");
    let name = match kept.and_then(|k| k.get("filename")).and_then(|f| f.as_str()) {
        Some(f) => f.to_owned(),
        // Kept before names were: the note's name now, if it has the same extension.
        None if ext_of(current) == ext => current.to_owned(),
        None => String::new(),
    };
    Some((path(data_dir, slug, number, &ext, version), ext, name))
}

/// A file note's file as text, for agents (get_record): the current one (`version` 0) or a kept
/// older one. None when it isn't text (not UTF-8, or with NUL bytes), whatever its extension.
pub fn file_text(
    data_dir: &Path,
    slug: &str,
    r: &crate::records::Record,
    version: i64,
) -> anyhow::Result<Option<String>> {
    let ext = r.str("ext");
    if ext.is_empty() {
        return Ok(Some(r.body.clone()));
    }
    let file = if version == 0 {
        path(data_dir, slug, r.number, ext, 0)
    } else {
        match version_file(data_dir, slug, r.number, &r.data, version) {
            Some((p, ..)) => p,
            None => anyhow::bail!("{} has no version {version}", r.short_id()),
        }
    };
    let bytes = std::fs::read(&file).map_err(|e| anyhow::anyhow!("{}'s file can't be read: {e}", r.short_id()))?;
    Ok(String::from_utf8(bytes).ok().filter(|t| !t.contains('\0')))
}

/// When a note comes back to the agent: a date ("2026-11-25") or a condition ("when Loro
/// updates"), as written. Returns (date in ms if it's one, the text).
pub fn resurface(raw: &str) -> anyhow::Result<(Option<i64>, String)> {
    let r = raw.trim();
    if r.chars().count() > 120 {
        bail!("say when it comes back in a few words, or as a date (2026-11-25)");
    }
    let f = time::macros::format_description!("[year]-[month]-[day]");
    Ok(match time::Date::parse(r, &f) {
        Ok(d) => (Some((d.midnight().assume_utc().unix_timestamp_nanos() / 1_000_000) as i64), r.to_owned()),
        Err(_) => (None, r.to_owned()),
    })
}

/// What a note belongs to: a record of the project ("T-12") or a step or milestone ("P9.R").
pub async fn target(
    c: &mut Conn,
    project: &crate::projects::Project,
    what: &str,
) -> anyhow::Result<(Option<crate::records::Record>, Option<i64>)> {
    if what.is_empty() {
        return Ok((None, None));
    }
    if let Ok(r) = crate::records::RecordRef::parse(what)
        && let Some(rec) = crate::records::try_find(c, &r, Some(&project.slug)).await?
    {
        if rec.project_id != project.id {
            bail!("{} belongs to another project", rec.ref_id);
        }
        return Ok((Some(rec), None));
    }
    match crate::projects::find_milestone(c, project.id, what).await {
        Ok(m) => Ok((None, Some(m.id))),
        Err(_) => bail!("{} has no record or step {what:?}", project.slug),
    }
}

/// Size as people read it.
pub fn size(bytes: i64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1048576.0)
    } else if bytes >= 1024 {
        format!("{} KB", bytes / 1024)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_resurfacing() {
        assert_eq!(ext_of("morning-report.md"), "md");
        assert_eq!(ext_of("Report.PDF"), "pdf");
        assert_eq!(ext_of("noext"), "bin");
        assert_eq!(ext_of("x.tar.gz"), "gz");
        assert_eq!(ext_of("evil.html "), "bin");
        assert!(readable("md") && !readable("html") && !readable("svg"));
        assert!(resurface("2026-11-25").unwrap().0.is_some());
        assert_eq!(resurface(" when Loro updates ").unwrap(), (None, "when Loro updates".into()));
        assert_eq!(size(2048), "2 KB");
    }

    #[test]
    fn an_older_version_is_found_with_its_own_extension() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("notes/im")).unwrap();
        for f in ["N-3.v1.md", "N-3.v2.csv", "N-3.v10.txt", "N-31.v1.log", "N-3.pdf"] {
            std::fs::write(d.path().join("notes/im").join(f), f).unwrap();
        }
        let data = serde_json::json!({"ext": "pdf", "filename": "report.pdf", "versions": 2,
            "older": {"2": {"ext": "csv", "filename": "rows.csv"}}});
        let at =
            |v| version_file(d.path(), "im", 3, &data, v).map(|(p, e, n)| (std::fs::read_to_string(p).unwrap(), e, n));
        assert_eq!(at(2), Some(("N-3.v2.csv".into(), "csv".into(), "rows.csv".into())), "kept in the data");
        assert_eq!(at(1), Some(("N-3.v1.md".into(), "md".into(), String::new())), "kept before: found by name");
        assert_eq!(at(10).unwrap().0, "N-3.v10.txt");
        assert_eq!(at(4), None);
        let bad = serde_json::json!({"older": {"1": {"ext": "../../x"}}});
        assert_eq!(version_file(d.path(), "im", 3, &bad, 1), None, "never outside the folder");
    }
}
