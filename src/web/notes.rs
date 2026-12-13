//! Notes over HTTP: agents upload files (`flow note`), pages offer them for download.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{AppState, json_error};
use crate::activity::{self, Action, Entry, Via};
use crate::auth::Actor;
use crate::notes;
use crate::records::{self, Kind, NewRecord, Patch, RecordRef};
use crate::sql::Conn;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/notes", post(upload).layer(DefaultBodyLimit::max(notes::MAX_BYTES + 1)))
        .route("/p/{slug}/{id}/file", get(file))
}

#[derive(Deserialize)]
struct UploadQuery {
    name: String,
    category: String,
    /// The file's own name, for its extension and the download.
    filename: String,
    #[serde(default)]
    description: String,
    /// A record of the project it belongs to, e.g. T-12 or a step's name isn't a record: use the
    /// description for those.
    #[serde(default)]
    record: String,
    #[serde(default)]
    resurface: String,
    /// A new version of this note's file, e.g. N-6.
    #[serde(default)]
    replaces: String,
    /// The project it's for: needed from people's machines (device tokens), which hand files in
    /// to any project; a project's token may name only its own.
    project: Option<String>,
}

async fn upload(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<UploadQuery>,
    body: Bytes,
) -> Response {
    // A project's token naming another project: refused as that, before the file is looked at.
    if let (Actor::Project { slug, .. }, Some(p)) = (&actor, q.project.as_deref().map(str::trim))
        && !p.is_empty()
        && p != slug
    {
        return json_error(StatusCode::FORBIDDEN, format!("your token can change only {slug}"));
    }
    let name = q.name.split_whitespace().collect::<Vec<_>>().join(" ");
    if q.replaces.trim().is_empty() && (name.is_empty() || name.chars().count() > 120) {
        return json_error(StatusCode::BAD_REQUEST, "give it a name (up to 120 characters)");
    }
    if body.len() > notes::MAX_BYTES {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "a note's file can be 25 MB at most");
    }
    if body.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "the file is empty");
    }
    let category = if q.replaces.trim().is_empty() || !q.category.trim().is_empty() {
        match crate::screenshots::category(&q.category) {
            Ok(c) => Some(c),
            Err(_) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "give it a category, e.g. morning report, estimate, known issue",
                );
            }
        }
    } else {
        None
    };
    let resurface = match q.resurface.trim() {
        "" => None,
        r => match notes::resurface(r) {
            Ok(x) => Some(x),
            Err(e) => return json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
        },
    };
    let data_dir = state.config.data_dir();
    let free = rustix::fs::statvfs(&data_dir).map(|s| s.f_bavail.saturating_mul(s.f_frsize)).unwrap_or(0);
    if free < (state.config.build_free_gb << 30) + body.len() as u64 {
        return json_error(StatusCode::INSUFFICIENT_STORAGE, "the server's disk is nearly full; not storing it");
    }
    let ext = notes::ext_of(&q.filename);
    let incoming = notes::dir(&data_dir).join(".incoming");
    let tmp = incoming.join(format!("{}.{ext}", crate::util::new_secret("")));
    let written = async {
        tokio::fs::create_dir_all(&incoming).await?;
        tokio::fs::write(&tmp, &body).await
    }
    .await;
    if let Err(e) = written {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}"));
    }
    let (a, size, tmp2, dd) = (actor.clone(), body.len(), tmp.clone(), data_dir.clone());
    let filename: String = q.filename.chars().filter(|c| !c.is_control()).take(120).collect();
    let created = state
        .db
        .run(async move |c| {
            let project = crate::mcp::handin_project(c, &a, q.project.as_deref()).await?;
            let mut data = Map::new();
            if let Some(cat) = &category {
                data.insert("category".into(), cat.clone().into());
            }
            data.insert("ext".into(), ext.clone().into());
            data.insert("size".into(), size.into());
            data.insert("filename".into(), filename.clone().into());
            if let Some((at, text)) = &resurface {
                data.insert("resurface".into(), text.clone().into());
                data.insert("resurface_at".into(), at.map(Value::from).unwrap_or(Value::Null));
            }
            // A new version: the old file is kept beside it, numbered. In one transaction, which
            // takes the write lock as it begins: a second new version of the same note at once
            // waits, and reads the number this one took (NEW-2, 07-4).
            if !q.replaces.trim().is_empty() {
                let mut tx = crate::sql::tx(c).await?;
                let old = records::find_str(&mut tx, q.replaces.trim(), Some(&project.slug)).await?;
                if old.kind != Kind::Note || old.project_id != project.id {
                    anyhow::bail!("{} isn't a note of {}", old.short_id(), project.slug);
                }
                let old_ext = old.str("ext").to_owned();
                if old_ext.is_empty() {
                    anyhow::bail!("{} is a text note; change it with update_note", old.short_id());
                }
                let current = notes::path(&dd, &project.slug, old.number, &old_ext, 0);
                // The file now gets the version's name as a hard link, which never replaces a file
                // that is there (one kept by an upload that broke off): then the next number.
                let mut version = old.data.get("versions").and_then(Value::as_i64).unwrap_or(0) + 1;
                let kept = loop {
                    let to = notes::path(&dd, &project.slug, old.number, &old_ext, version);
                    match std::fs::hard_link(&current, &to) {
                        Ok(()) => break to,
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && version < 1000 => version += 1,
                        Err(e) => return Err(anyhow::Error::from(e).context("keeping the file it replaces")),
                    }
                };
                // Each version keeps its extension and name, so it opens after a new file with
                // another extension (T-177).
                let mut older = old.data.get("older").and_then(Value::as_object).cloned().unwrap_or_default();
                older.insert(version.to_string(), json!({"ext": old_ext, "filename": old.str("filename")}));
                data.insert("older".into(), older.into());
                data.insert("versions".into(), version.into());
                let new_path = notes::path(&dd, &project.slug, old.number, &ext, 0);
                let title = if name.is_empty() { None } else { Some(name.clone()) };
                let patch =
                    Patch { title, data, note: format!("new version of the file ({filename})"), ..Default::default() };
                // The record first, then the file: a refused update leaves both as they were.
                let updated = records::update(&mut tx, &old, &a.name(), patch).await.and_then(|(r, _)| {
                    std::fs::rename(&tmp2, &new_path)?;
                    Ok(r)
                });
                let r = match updated {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = std::fs::remove_file(&kept);
                        return Err(e);
                    }
                };
                if let Err(e) = tx.commit().await {
                    // Back as it was: the old file in its place, the new one gone.
                    if new_path == current {
                        let _ = std::fs::rename(&kept, &current);
                    } else {
                        let _ = std::fs::remove_file(&new_path);
                        let _ = std::fs::remove_file(&kept);
                    }
                    return Err(e.into());
                }
                if new_path != current {
                    // Kept as the version now.
                    let _ = std::fs::remove_file(&current);
                }
                return Ok(r);
            }
            // A record (T-12) or a step (P9.R): a note can belong to either.
            let (shows, step) = crate::notes::target(c, &project, q.record.trim()).await?;
            let r = records::create(
                c,
                project.id,
                &a.name(),
                NewRecord {
                    kind: Some(Kind::Note),
                    title: name,
                    body: q.description.trim().to_owned(),
                    milestone_id: step,
                    data,
                    ..Default::default()
                },
            )
            .await?;
            let to = notes::path(&dd, &project.slug, r.number, &ext, 0);
            std::fs::create_dir_all(to.parent().unwrap_or(&dd))?;
            if let Err(e) = std::fs::rename(&tmp2, &to) {
                let patch = Patch {
                    state: Some("resolved".into()),
                    note: "the file couldn't be stored".into(),
                    ..Default::default()
                };
                records::update(c, &r, &a.name(), patch).await?;
                return Err(e.into());
            }
            if let Some(target) = &shows {
                records::link(c, &r, target, "relates", &a.name()).await?;
            }
            // A subagent's upload: its `flow note` call may have come in already (D-229).
            if let Err(e) = crate::sessionlog::tag_subagent_notes(c).await {
                tracing::warn!("tagging subagents' notes: {e:#}");
            }
            Ok(r)
        })
        .await;
    let r = match created {
        Ok(r) => r,
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            return json_error(StatusCode::BAD_REQUEST, format!("{e:#}"));
        }
    };
    let e = Entry::new(&actor, Via::Api, Action::Write, format!("note {}: {}", r.short_id(), r.title))
        .project(r.project.clone())
        .target(r.ref_id.clone());
    activity::write(&state.db, e).await;
    let url = format!("{}{}", state.config.public_url.trim_end_matches('/'), r.url());
    Json(json!({"id": r.ref_id, "number": r.number, "url": url})).into_response()
}

#[derive(Deserialize)]
struct FileQuery {
    /// An older version.
    v: Option<i64>,
}

/// A note's file, always as a download (text types as plain text), never as a page.
async fn file(
    State(state): State<AppState>,
    Path((slug, id)): Path<(String, String)>,
    Query(q): Query<FileQuery>,
) -> Response {
    let s = slug.clone();
    let found = state
        .db
        .run(async move |c| {
            let Ok(rref) = RecordRef::parse(&format!("{s}/{id}")) else { return Ok(None) };
            Ok(records::try_find(c, &rref, None).await?.filter(|r| r.kind == Kind::Note))
        })
        .await;
    let Ok(Some(r)) = found else { return StatusCode::NOT_FOUND.into_response() };
    let ext = r.str("ext").to_owned();
    // A text note downloads as a Markdown file of its text (D-267).
    let (bytes, ext, name) = if ext.is_empty() {
        (r.body.clone().into_bytes(), "md".to_owned(), format!("N-{}.md", r.number))
    } else {
        let v = q.v.unwrap_or(0).max(0);
        let dd = state.config.data_dir();
        // An older version opens with its own extension and name, which may not be the note's now.
        let found = if v == 0 {
            Some((notes::path(&dd, &slug, r.number, &ext, 0), ext, r.str("filename").to_owned()))
        } else {
            notes::version_file(&dd, &slug, r.number, &r.data, v)
        };
        let Some((path, ext, name)) = found else { return StatusCode::NOT_FOUND.into_response() };
        let Ok(bytes) = tokio::fs::read(&path).await else { return StatusCode::NOT_FOUND.into_response() };
        let name: String = name.chars().filter(|c| c.is_ascii_alphanumeric() || "-_. ".contains(*c)).collect();
        let name = match (name.trim().is_empty(), v) {
            (false, _) => name,
            (true, 0) => format!("N-{}.{ext}", r.number),
            (true, v) => format!("N-{}.v{v}.{ext}", r.number),
        };
        (bytes, ext, name)
    };
    let mime = if notes::readable(&ext) { "text/plain; charset=utf-8" } else { "application/octet-stream" };
    let mut res = bytes.into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox; default-src 'none'"));
    res
}

/// A note's text for its page: a text note's body, or a readable file (up to 1 MB).
pub fn text_of(data_dir: &std::path::Path, r: &records::Record) -> Option<(String, bool)> {
    let ext = r.str("ext");
    if ext.is_empty() {
        return Some((r.body.clone(), true));
    }
    if !notes::readable(ext) || r.data.get("size").and_then(Value::as_i64).unwrap_or(0) > 1024 * 1024 {
        return None;
    }
    let bytes = std::fs::read(notes::path(data_dir, &r.project, r.number, ext, 0)).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    Some((text, matches!(ext, "md" | "markdown")))
}

/// The Notes tab's search and filters (the owner, 2026-11-18: "an option to better filter and
/// search for files, similar to how logs look"), from the address: `nq` (words, `category:…`,
/// `is:file|note|resolved|current`, `ext:…`), `ncat` (categories, `|` between them), `nkind`
/// (file, note), `nstate` (current by default, resolved, all) and `nrange` (24h, 7d, 30d; all by
/// default). The table sorts by a click on its headers, in the page (templates/table.html);
/// newest first by default.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filter {
    pub q: String,
    pub cats: Vec<String>,
    pub kind: String,
    pub state: String,
    pub range: String,
}

/// The table's headers that sort: (label, kind, default order). The rows come newest first.
const HEADS: [(&str, &str, &str); 5] = [
    ("Title", "text", ""),
    ("Category", "text", ""),
    ("Comes back to the agent", "text", ""),
    ("Type", "text", ""),
    ("Added", "num", "descending"),
];

impl Filter {
    pub fn new(
        q: Option<&str>,
        cats: Option<&str>,
        kind: Option<&str>,
        state: Option<&str>,
        range: Option<&str>,
    ) -> Self {
        let pick = |v: Option<&str>, ok: &[&str]| v.filter(|v| ok.contains(v)).unwrap_or("").to_owned();
        Filter {
            q: q.unwrap_or("").trim().chars().take(200).collect(),
            cats: cats.unwrap_or("").split('|').map(str::trim).filter(|c| !c.is_empty()).map(str::to_owned).collect(),
            kind: pick(kind, &["file", "note"]),
            state: pick(state, &["resolved", "all"]),
            range: pick(range, &["24h", "7d", "30d"]),
        }
    }

    /// The tab's address with these filters.
    pub fn href(&self, slug: &str) -> String {
        use super::log::enc;
        let mut u = format!("/p/{slug}?tab=notes");
        if !self.q.is_empty() {
            u += &format!("&nq={}", enc(&self.q));
        }
        if !self.cats.is_empty() {
            u += &format!("&ncat={}", enc(&self.cats.join("|")));
        }
        for (k, v) in [("nkind", &self.kind), ("nstate", &self.state), ("nrange", &self.range)] {
            if !v.is_empty() {
                u += &format!("&{k}={v}");
            }
        }
        u
    }

    fn with(&self, f: impl FnOnce(&mut Filter)) -> Filter {
        let mut x = self.clone();
        f(&mut x);
        x
    }

    fn range_ms(&self) -> Option<i64> {
        match self.range.as_str() {
            "24h" => Some(86_400_000),
            "7d" => Some(7 * 86_400_000),
            "30d" => Some(30 * 86_400_000),
            _ => None,
        }
    }
}

/// What a file's type looks like: an icon and a tint (the owner, 2026-11-18: "since the
/// categories can be freely chosen, lets make the icon dependent on the file type").
pub fn type_icon(ext: &str) -> (&'static str, &'static str) {
    match ext.to_ascii_lowercase().as_str() {
        "" => ("note", "teal"),
        "md" | "markdown" => ("ftext", "violet"),
        "txt" | "log" | "rst" | "adoc" => ("ftext", "gray"),
        "gz" | "tgz" | "zip" | "tar" | "xz" | "zst" | "bz2" | "7z" => ("archive", "orange"),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "avif" => ("image", "blue"),
        "csv" | "tsv" | "xlsx" | "ods" | "json" | "toml" | "yaml" | "yml" => ("table", "green"),
        "pdf" => ("pdf", "red"),
        "rs" | "py" | "js" | "ts" | "sh" | "html" | "css" | "patch" | "diff" => ("code", "blue"),
        _ => ("file", "gray"),
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// `text`, escaped, with every search word marked.
pub(super) fn marked(text: &str, words: &[String]) -> String {
    let lower = text.to_lowercase();
    // Lowercasing can change byte lengths (rare letters); then nothing is marked.
    if lower.len() != text.len() || words.is_empty() {
        return esc(text);
    }
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for w in words.iter().filter(|w| !w.is_empty()) {
        let mut from = 0;
        while let Some(i) = lower[from..].find(w.as_str()) {
            let a = from + i;
            spans.push((a, a + w.len()));
            from = a + w.len();
        }
    }
    spans.sort();
    let mut out = String::new();
    let mut at = 0;
    for (a, b) in spans {
        if a < at || !text.is_char_boundary(a) || !text.is_char_boundary(b) {
            continue;
        }
        out += &esc(&text[at..a]);
        out += &format!("<mark>{}</mark>", esc(&text[a..b]));
        at = b;
    }
    out += &esc(&text[at..]);
    out
}

/// A line of a note's text: Markdown marks left out, on one line; around the first search word
/// when it's further in.
pub(super) fn snippet(body: &str, words: &[String]) -> String {
    let flat: String = body
        .lines()
        .map(|l| l.trim().trim_start_matches(['#', '>', '-', '*', ' ']).trim())
        .filter(|l| !l.is_empty() && !l.starts_with("```"))
        .collect::<Vec<_>>()
        .join(" ")
        .replace(['`', '*'], "");
    let lower = flat.to_lowercase();
    let hit = words.iter().filter_map(|w| lower.find(w.as_str())).min().filter(|_| lower.len() == flat.len());
    let start = match hit {
        Some(i) if i > 90 => {
            let mut s = i - 50;
            while !flat.is_char_boundary(s) {
                s -= 1;
            }
            s
        }
        _ => 0,
    };
    let rest: String = flat[start..].chars().take(220).collect();
    if start > 0 { format!("…{rest}") } else { rest }
}

/// A note in the Notes tab's table.
pub struct NoteRow {
    pub short: String,
    pub url: String,
    /// The title and the line under it, escaped, with the search words marked.
    pub title_html: String,
    pub snippet_html: String,
    pub category: String,
    pub icon: &'static str,
    pub tint: &'static str,
    /// "md · 5 KB", or "note".
    pub kind: String,
    pub resurface: String,
    pub added: String,
    /// To sort by: the title, and when it was added.
    pub title: String,
    pub at: i64,
    pub resolved: bool,
    pub download: String,
    /// "code-review · Fable 5.2" when a subagent wrote it (D-229), else "".
    pub subagent: String,
}

/// One choice of a filter's menu: (label, count or "", href, picked).
pub type Choice = (String, String, String, bool);

pub struct NotesView {
    pub q: String,
    /// Hidden fields that keep the other filters when searching.
    pub keep: Vec<(&'static str, String)>,
    pub cat_label: String,
    pub cats: Vec<Choice>,
    pub cats_clear: String,
    pub kind_label: String,
    pub kinds: Vec<Choice>,
    pub state_label: String,
    pub states: Vec<Choice>,
    pub ranges: Vec<Choice>,
    /// The table's headers: (label, kind, default order).
    pub heads: &'static [(&'static str, &'static str, &'static str)],
    pub reset: Option<String>,
    pub rows: Vec<NoteRow>,
    /// "37 · 6 files to download", or "3 found".
    pub summary: String,
    /// Under the table: what's hidden.
    pub foot: String,
    /// The project has no notes at all.
    pub none: bool,
}

/// Does a note match the search words and `key:value` terms?
fn matches(r: &records::Record, terms: &[(String, String)]) -> bool {
    let hay =
        format!("{} {} {} {} {}", r.short_id(), r.title, r.body, r.str("category"), r.str("filename")).to_lowercase();
    terms.iter().all(|(k, v)| match k.as_str() {
        "category" | "cat" => r.str("category").to_lowercase().contains(v.as_str()),
        "ext" | "type" => r.str("ext").eq_ignore_ascii_case(v),
        "is" => match v.as_str() {
            "file" => !r.str("ext").is_empty(),
            "note" => r.str("ext").is_empty(),
            "resolved" => r.state != "current",
            "current" | "open" => r.state == "current",
            _ => true,
        },
        _ => hay.contains(v.as_str()),
    })
}

fn terms_of(q: &str) -> Vec<(String, String)> {
    q.split_whitespace()
        .map(|t| {
            let t = t.to_lowercase();
            match t.split_once(':') {
                Some((k, v)) if ["category", "cat", "ext", "type", "is"].contains(&k) && !v.is_empty() => {
                    (k.to_owned(), v.trim_start_matches('.').to_owned())
                }
                _ => (String::new(), t),
            }
        })
        .collect()
}

pub async fn view(c: &mut Conn, slug: &str, project_id: i64, f: &Filter, now: i64) -> anyhow::Result<NotesView> {
    let all = records::query(
        c,
        &records::Query { project_id: Some(project_id), kinds: vec![Kind::Note], limit: 0, ..Default::default() },
    )
    .await?;
    let terms = terms_of(&f.q);
    let words: Vec<String> = terms.iter().filter(|(k, _)| k.is_empty()).map(|(_, v)| v.clone()).collect();
    // The State filter is set by the search too ("is:resolved").
    let state_in_q = terms.iter().any(|(k, v)| k == "is" && ["resolved", "current", "open"].contains(&v.as_str()));
    let since = f.range_ms().map(|ms| now - ms);
    let kind_ok = |r: &records::Record| match f.kind.as_str() {
        "file" => !r.str("ext").is_empty(),
        "note" => r.str("ext").is_empty(),
        _ => true,
    };
    let state_ok = |r: &records::Record| {
        state_in_q
            || match f.state.as_str() {
                "all" => true,
                "resolved" => r.state != "current",
                _ => r.state == "current",
            }
    };
    let cat_ok = |r: &records::Record| f.cats.is_empty() || f.cats.iter().any(|c| c == r.str("category"));
    let time_ok = |r: &records::Record| since.is_none_or(|s| r.created_at >= s);
    let search_ok = |r: &records::Record| matches(r, &terms);

    // Each menu counts what its own choices would show, with the other filters as they are.
    let mut cat_n: Vec<(String, usize)> = Vec::new();
    for r in all.iter().filter(|r| kind_ok(r) && state_ok(r) && time_ok(r) && search_ok(r)) {
        let cat = r.str("category").to_owned();
        match cat_n.iter_mut().find(|x| x.0 == cat) {
            Some(x) => x.1 += 1,
            None => cat_n.push((cat, 1)),
        }
    }
    // A picked category stays in the menu even when nothing else matches it.
    for c in &f.cats {
        if !cat_n.iter().any(|x| &x.0 == c) {
            cat_n.push((c.clone(), 0));
        }
    }
    cat_n.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let cats = cat_n
        .into_iter()
        .map(|(cat, n)| {
            let on = f.cats.contains(&cat);
            let next = f.with(|x| {
                if on {
                    x.cats.retain(|c| c != &cat);
                } else {
                    x.cats.push(cat.clone());
                }
            });
            (cat, n.to_string(), next.href(slug), on)
        })
        .collect();
    let count = |pred: &dyn Fn(&records::Record) -> bool| all.iter().filter(|r| pred(r)).count().to_string();
    let kinds = [("", "Files and notes"), ("file", "Files"), ("note", "Notes")]
        .into_iter()
        .map(|(k, label)| {
            let n = count(&|r| {
                cat_ok(r)
                    && state_ok(r)
                    && time_ok(r)
                    && search_ok(r)
                    && match k {
                        "file" => !r.str("ext").is_empty(),
                        "note" => r.str("ext").is_empty(),
                        _ => true,
                    }
            });
            (label.to_owned(), n, f.with(|x| x.kind = k.into()).href(slug), f.kind == k)
        })
        .collect();
    let states = [("", "Current"), ("resolved", "Resolved"), ("all", "All")]
        .into_iter()
        .map(|(k, label)| {
            let n = count(&|r| {
                cat_ok(r)
                    && kind_ok(r)
                    && time_ok(r)
                    && search_ok(r)
                    && match k {
                        "all" => true,
                        "resolved" => r.state != "current",
                        _ => r.state == "current",
                    }
            });
            (label.to_owned(), n, f.with(|x| x.state = k.into()).href(slug), f.state == k)
        })
        .collect();
    let ranges = [("24h", "24 h"), ("7d", "7 d"), ("30d", "30 d"), ("", "All")]
        .into_iter()
        .map(|(k, label)| (label.to_owned(), String::new(), f.with(|x| x.range = k.into()).href(slug), f.range == k))
        .collect();

    let mut shown: Vec<&records::Record> =
        all.iter().filter(|r| cat_ok(r) && kind_ok(r) && state_ok(r) && time_ok(r) && search_ok(r)).collect();
    // Newest first; a click on a header sorts in the page.
    shown.sort_by_key(|r| std::cmp::Reverse(r.created_at));
    let mut rows = Vec::new();
    for r in &shown {
        let ext = r.str("ext").to_owned();
        let (icon, tint) = type_icon(&ext);
        let size = r.data.get("size").and_then(Value::as_i64).map(notes::size);
        rows.push(NoteRow {
            subagent: subagent_line(r),
            short: r.short_id(),
            url: r.url(),
            title_html: marked(&r.title, &words),
            snippet_html: marked(&snippet(&r.body, &words), &words),
            category: r.str("category").to_owned(),
            icon,
            tint,
            kind: match (&ext[..], size) {
                ("", _) => "note".into(),
                (e, Some(s)) => format!("{e} · {s}"),
                (e, None) => e.to_owned(),
            },
            resurface: match (r.str("resurface"), r.data.get("resurface_at").and_then(Value::as_i64)) {
                ("", _) => String::new(),
                (_, Some(at)) => {
                    format!("Comes back {}", crate::tz::Tz::named("UTC").map(|t| t.date(at)).unwrap_or_default())
                }
                (w, None) => format!("Comes back {w}"),
            },
            added: crate::util::ago(r.created_at, now),
            title: r.title.clone(),
            at: r.created_at,
            resolved: r.state != "current",
            download: if ext.is_empty() { String::new() } else { format!("{}/file", r.url()) },
        });
    }
    let filtered = !f.q.is_empty() || !f.cats.is_empty() || !f.kind.is_empty() || !f.range.is_empty();
    let files = rows.iter().filter(|r| !r.download.is_empty()).count();
    let summary = if filtered {
        format!("{} found", rows.len())
    } else if files > 0 {
        format!("{} · {files} file{} to download", rows.len(), if files == 1 { "" } else { "s" })
    } else {
        rows.len().to_string()
    };
    let hidden_resolved = if f.state.is_empty() && !state_in_q {
        all.iter().filter(|r| r.state != "current" && cat_ok(r) && kind_ok(r) && time_ok(r) && search_ok(r)).count()
    } else {
        0
    };
    let foot = match (rows.is_empty(), hidden_resolved) {
        (_, 0) if all.is_empty() => String::new(),
        (true, 0) => "Nothing matches.".into(),
        (true, n) => format!("Nothing current matches; {n} resolved hidden (State)."),
        (false, 0) => String::new(),
        (false, n) => format!("{n} resolved hidden (State)."),
    };
    let label = |picked: Vec<&str>| if picked.is_empty() { "All".to_owned() } else { picked.join(", ") };
    let mut keep = Vec::new();
    for (k, v) in [
        ("ncat", f.cats.join("|")),
        ("nkind", f.kind.clone()),
        ("nstate", f.state.clone()),
        ("nrange", f.range.clone()),
    ] {
        if !v.is_empty() {
            keep.push((k, v));
        }
    }
    Ok(NotesView {
        q: f.q.clone(),
        keep,
        cat_label: if f.cats.len() > 2 {
            format!("{} picked", f.cats.len())
        } else {
            label(f.cats.iter().map(String::as_str).collect())
        },
        cats,
        cats_clear: f.with(|x| x.cats.clear()).href(slug),
        kind_label: match f.kind.as_str() {
            "file" => "Files".into(),
            "note" => "Notes".into(),
            _ => "Files and notes".into(),
        },
        kinds,
        state_label: match f.state.as_str() {
            "resolved" => "Resolved".into(),
            "all" => "All".into(),
            _ => "Current".into(),
        },
        states,
        ranges,
        heads: &HEADS,
        reset: (filtered || !f.state.is_empty()).then(|| format!("/p/{slug}?tab=notes")),
        rows,
        summary,
        foot,
        none: all.is_empty(),
    })
}

/// A note on its own page: its text (a text note, or a readable file), and the file to download.
pub struct NotePage {
    /// "code-review · Fable 5.2" when a subagent wrote it (D-229), else "".
    pub subagent: String,
    /// A Markdown file's text, or a text note's (shown like a Markdown file, D-267).
    pub text_html: String,
    /// A file note's description (`flow note --description`), as Markdown; a text note's text is
    /// `text_html` instead.
    pub description_html: String,
    /// A plain text file's lines, numbered, a log's level picked out.
    pub lines: Vec<CodeLine>,
    /// Lines past `lines` (the rest is in the download).
    pub more: usize,
    /// The text as it is, for Copy; empty when the page doesn't show it.
    pub raw: String,
    pub download: String,
    /// The file's name; a text note's is N-12.md.
    pub filename: String,
    pub size: String,
    pub category: String,
    pub resurface: String,
    /// The file's version now: 1 for the first. Older ones open from History (D-265).
    pub version: i64,
    /// Its icon and tint, as in the Notes tab.
    pub icon: &'static str,
    pub tint: &'static str,
    /// Who wrote it (D-269): (an agent, "Lituus' project agent").
    /// (an agent, the name, a person's icon).
    pub by: (bool, String, String),
    /// "23 Nov 22:12".
    pub added: String,
    /// The milestone or step it belongs to: (name, title, its place in Plan).
    pub milestone: Option<(String, String, String)>,
}

/// One line of a text file: its number, and the text around a log level ("WARN") if it has one.
pub struct CodeLine {
    pub n: usize,
    pub head: String,
    /// "warn", "error", "info", or "" for a line without a level.
    pub level: &'static str,
    pub word: String,
    pub tail: String,
}

/// Most lines a page shows of a text file; the rest is in the download.
const MAX_LINES: usize = 5000;

/// A line split around its log level: the first of ERROR, WARN, INFO, DEBUG, TRACE standing as a
/// word of its own.
fn code_line(n: usize, line: &str) -> CodeLine {
    const LEVELS: [(&str, &str); 7] = [
        ("ERROR", "error"),
        ("ERR", "error"),
        ("WARNING", "warn"),
        ("WARN", "warn"),
        ("INFO", "info"),
        ("DEBUG", "info"),
        ("TRACE", "info"),
    ];
    let word_at = |i: usize, w: &str| {
        let before = line[..i].chars().next_back().is_none_or(|c| !c.is_alphanumeric());
        let after = line[i + w.len()..].chars().next().is_none_or(|c| !c.is_alphanumeric());
        before && after
    };
    let found = LEVELS
        .iter()
        .filter_map(|(w, lv)| line.match_indices(w).map(|(i, _)| i).find(|&i| word_at(i, w)).map(|i| (i, *w, *lv)))
        .min_by_key(|(i, w, _)| (*i, std::cmp::Reverse(w.len())));
    match found {
        Some((i, w, lv)) => CodeLine {
            n,
            head: line[..i].to_owned(),
            level: lv,
            word: w.to_owned(),
            tail: line[i + w.len()..].to_owned(),
        },
        None => CodeLine { n, head: line.to_owned(), level: "", word: String::new(), tail: String::new() },
    }
}

/// Who of the subagents wrote a note, as shown: its type (or description) and model, e.g.
/// "code-review · Fable 5.2"; "subagent" when neither is known; "" when no subagent wrote it.
pub fn subagent_line(r: &records::Record) -> String {
    let Some(s) = r.data.get("subagent").filter(|s| s.is_object()) else { return String::new() };
    let get = |k: &str| s.get(k).and_then(Value::as_str).unwrap_or("").trim().to_owned();
    let who = match (get("type"), get("description")) {
        (t, _) if !t.is_empty() => t,
        (_, d) if !d.is_empty() => d.chars().take(40).collect(),
        _ => String::new(),
    };
    let parts: Vec<String> =
        [who, crate::sessionlog::model_label(&get("model"))].into_iter().filter(|x| !x.is_empty()).collect();
    if parts.is_empty() { "subagent".into() } else { parts.join(" · ") }
}

/// A note's page (D-264): its text (`text_of`) the way a file is shown, a text note as N-12.md
/// (D-267), the record ids in Markdown linked (D-271). Who wrote it, when and where it belongs are
/// filled in by the record page.
pub fn page(r: &records::Record, text: Option<(String, bool)>, mentions: &crate::markdown::Mentions) -> NotePage {
    let ext = r.str("ext");
    let (text_html, lines, more) = match &text {
        Some((t, true)) => (mentions.html(t), Vec::new(), 0),
        Some((t, false)) => {
            let all: Vec<&str> = t.strip_suffix('\n').unwrap_or(t).split('\n').collect();
            let lines = all
                .iter()
                .take(MAX_LINES)
                .enumerate()
                .map(|(i, l)| code_line(i + 1, l.trim_end_matches('\r')))
                .collect();
            (String::new(), lines, all.len().saturating_sub(MAX_LINES))
        }
        None => (String::new(), Vec::new(), 0),
    };
    let (icon, tint) = type_icon(if ext.is_empty() { "md" } else { ext });
    let text_note = ext.is_empty();
    NotePage {
        subagent: subagent_line(r),
        text_html,
        description_html: if text_note || r.body.trim().is_empty() {
            String::new()
        } else {
            crate::markdown::to_html(&r.body)
        },
        lines,
        more,
        raw: text.map(|(t, _)| t).unwrap_or_default(),
        download: format!("{}/file", r.url()),
        filename: if text_note { format!("N-{}.md", r.number) } else { r.str("filename").to_owned() },
        size: if text_note {
            notes::size(r.body.len() as i64)
        } else {
            r.data.get("size").and_then(Value::as_i64).map(notes::size).unwrap_or_default()
        },
        category: r.str("category").to_owned(),
        resurface: r.str("resurface").to_owned(),
        version: r.data.get("versions").and_then(Value::as_i64).unwrap_or(0) + 1,
        icon,
        tint,
        by: (true, r.author.clone(), String::new()),
        added: String::new(),
        milestone: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_round_trip_through_the_address_and_search_words_are_marked_safely() {
        let f = Filter::new(Some(" flaky "), Some("known issue|plan"), Some("file"), Some("bogus"), Some("7d"));
        assert_eq!(f.href("im"), "/p/im?tab=notes&nq=flaky&ncat=known+issue%7Cplan&nkind=file&nrange=7d");
        assert_eq!(f.state, "", "unknown values are left out");
        assert_eq!(marked("Flaky <b> test", &["flaky".into()]), "<mark>Flaky</mark> &lt;b&gt; test");
        assert_eq!(marked("a & b", &["&".into()]), "a <mark>&amp;</mark> b");
        let long = format!("{} the word flaky here", "x ".repeat(80));
        assert!(snippet(&long, &["flaky".into()]).starts_with('…'));
        assert_eq!(snippet("# Title\n\n- **bold** `code`", &[]), "Title bold code");
        assert_eq!(type_icon("MD"), ("ftext", "violet"));
        assert_eq!(type_icon(""), ("note", "teal"));
        assert_eq!(type_icon("tar"), ("archive", "orange"));
    }
}
