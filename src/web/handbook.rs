//! The Handbook page (once Guides): the handbook's pages, read like the project document (contents
//! beside the text) and edited the same way, the whole file as Markdown with a preview (the owner,
//! 2026-11-18: "make the handbook the same as the project document, not have each section edited
//! manually, but in the markdown editor instead with the preview. reuse the components"). Every
//! save is a revision kept in the database (and so in its backups), no git; a save over the consultant's newer
//! edit merges by section. `GET /api/handbook` hands every file to `flow` for each machine's copy.

use askama::Template;
use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Form, Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::editor::MdEditor;
use super::log::enc;
use super::pages::{Nav, nav, render};
use super::{AppError, AppResult, AppState, ClientIp};
use crate::activity::{self, Action, Entry, Via};
use crate::auth::Actor;
use crate::tz::Tz;
use crate::{handbook, markdown};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/handbook", get(page).post(save))
        .route("/handbook/preview", post(preview))
        .route("/handbook/rev", get(rev))
        .route("/api/handbook", get(api_bundle))
}

struct FileRow {
    name: String,
    blurb: String,
    selected: bool,
}

struct SectionView {
    index: usize,
    title: String,
    /// Its heading's id, as GitHub makes it, so "OWNER.md#how-they-like-work-done" lands on it.
    anchor: String,
    /// The text before the first heading has no heading of its own.
    intro: bool,
    html: String,
}

struct RevRow {
    rev: i64,
    when: String,
    who: String,
    what: String,
}

#[derive(Template)]
#[template(path = "handbook.html")]
struct HandbookPage {
    nav: Nav,
    files: Vec<FileRow>,
    /// The file shown; on the phone, a file picked (not just the first shown).
    file: Option<String>,
    picked: bool,
    line: String,
    sections: Vec<SectionView>,
    editor: Option<MdEditor>,
    history: Vec<RevRow>,
    /// An older revision being looked at: (rev, its sections).
    old: Option<(i64, Vec<SectionView>)>,
    rev: i64,
    notice: Option<(bool, String)>,
}

#[derive(Deserialize)]
struct PageQuery {
    f: Option<String>,
    edit: Option<u8>,
    history: Option<u8>,
    rev: Option<i64>,
    saved: Option<i64>,
    taken: Option<String>,
    error: Option<String>,
}

/// The first plain line of a file, for the list, with Markdown marks and links' targets removed.
fn blurb(text: &str) -> String {
    let line =
        text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('@')).unwrap_or("");
    let mut out = String::new();
    let mut rest = line;
    // "[OWNER.md](OWNER.md)" → "OWNER.md"
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match (after.find("]("), after.find(')')) {
            (Some(close), Some(end)) if close < end => {
                out.push_str(&after[..close]);
                rest = &after[end + 1..];
            }
            _ => {
                out.push('[');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    crate::activity::clip(&out.replace(['*', '`'], ""), 90)
}

/// A section's text without its heading line: the card shows the title already.
fn without_heading(text: &str) -> &str {
    match text.split_once('\n') {
        Some((first, rest)) if first.starts_with('#') => rest,
        None if text.starts_with('#') => "",
        _ => text,
    }
}

/// The file's sections; ids that name their project (agentflow/D-294) link to the record (D-271).
fn section_views(f: &handbook::File, mentions: &markdown::Mentions) -> Vec<SectionView> {
    let mut seen = Seen::new();
    f.sections
        .iter()
        .enumerate()
        .map(|(i, s)| {
            // In the page's order, so the numbers of repeated titles come out as on GitHub: the
            // section's own heading, then the smaller ones inside it.
            let anchor = if s.level < 2 { String::new() } else { unique(&mut seen, anchor(&s.title)) };
            let html = mentions.html(if s.level < 2 { &s.text } else { without_heading(&s.text) });
            SectionView {
                index: i,
                title: s.title.clone(),
                anchor,
                intro: s.level < 2,
                html: local_links(&heading_ids(&html, &mut seen)),
            }
        })
        .collect()
}

/// How often each anchor was given out on this page.
type Seen = std::collections::HashMap<String, usize>;

/// A second heading with the same title gets "-1", as on GitHub.
fn unique(seen: &mut Seen, anchor: String) -> String {
    let n = seen.entry(anchor.clone()).or_default();
    *n += 1;
    if *n == 1 { anchor } else { format!("{anchor}-{}", *n - 1) }
}

/// Gives the headings inside a section's HTML (`###` and smaller) GitHub's anchors too: the
/// handbook links to them like to any section ("#contributions-sent-before-agentflow").
fn heading_ids(html: &str, seen: &mut Seen) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    // The renderer writes headings as a bare "<h3>"; one written in the text is escaped.
    while let Some(i) = ["<h3>", "<h4>", "<h5>", "<h6>"].iter().filter_map(|t| rest.find(t)).min() {
        let tag = &rest[i + 1..i + 3];
        let body = &rest[i + 4..];
        let Some(len) = body.find(&format!("</{tag}>")) else { break };
        // The heading's text: without its tags (code, links) and escaped characters, none of
        // which an anchor keeps.
        let mut text = String::new();
        let mut in_tag = false;
        for c in body[..len].chars() {
            match c {
                '<' => in_tag = true,
                '>' => in_tag = false,
                c if !in_tag => text.push(c),
                _ => {}
            }
        }
        for entity in ["&amp;", "&lt;", "&gt;", "&quot;", "&#39;"] {
            text = text.replace(entity, "");
        }
        let id = unique(seen, anchor(&text));
        out.push_str(&rest[..i]);
        // Only letters, digits, "-" and "_": nothing to escape.
        out.push_str(&format!("<{tag} id=\"{id}\">"));
        rest = body;
    }
    out.push_str(rest);
    out
}

/// GitHub's anchor for a heading ("How they like work done" → "how-they-like-work-done"): the
/// handbook's links to a section of another page are written that way.
fn anchor(title: &str) -> String {
    title
        .trim()
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            c if c.is_alphanumeric() || c == '-' || c == '_' => Some(c),
            _ => None,
        })
        .collect()
}

/// Links from one page to another ("[OWNER.md](OWNER.md)", "MACHINE.md#ports") open it here. A
/// link to one of the other files ("templates/x/README.md"), which have no page, becomes plain text
/// that says where the file is, instead of a link that leads nowhere.
fn local_links(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find("href=\"") {
        let (head, tail) = rest.split_at(i + 6);
        out.push_str(head);
        let end = tail.find('"').unwrap_or(tail.len());
        let target = &tail[..end];
        let (file, anchor) = target.split_once('#').unwrap_or((target, ""));
        if handbook::is_page(file) && handbook::check_path(file).is_ok() {
            out.push_str(&format!("/handbook?f={file}"));
            if !anchor.is_empty() {
                out.push('#');
                out.push_str(anchor);
            }
        } else if out.ends_with("<a href=\"")
            && !handbook::is_page(file)
            && handbook::check_path(file.trim_end_matches('/')).is_ok()
            && let Some(open) = tail[end..].find('>')
            && let Some(close) = tail[end + open + 1..].find("</a>")
        {
            // check_path allows only letters, digits and -_./, so the path is safe in the title.
            out.truncate(out.len() - "<a href=\"".len());
            let text = &tail[end + open + 1..end + open + 1 + close];
            out.push_str(&format!(
                "<span title=\"In the handbook's copy on every machine: ~/.local/share/agentflow/handbook/{file}\">{text}</span>"
            ));
            rest = &tail[end + open + 1 + close + "</a>".len()..];
            continue;
        } else {
            out.push_str(target);
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// The handbook file's editor (`base_rev`: the revision the text goes over; `unsaved`: the text
/// came back from a save that didn't happen).
fn file_editor(
    name: &str,
    text: String,
    base_rev: i64,
    conflicts: Vec<super::editor::Conflict>,
    other: String,
    unsaved: bool,
) -> MdEditor {
    MdEditor {
        action: "/handbook".into(),
        hidden: vec![("f", name.to_owned())],
        base_rev,
        preview_html: local_links(&markdown::to_html(&text)),
        text,
        preview_url: "/handbook/preview".into(),
        rev_url: format!("/handbook/rev?f={}", enc(name)),
        conflicts,
        other,
        cancel_href: format!("/handbook?f={}", enc(name)),
        cancel_dlg: false,
        label: format!("{name}, in Markdown"),
        note: "Agents read it right away; every machine's copy follows at its next session start".into(),
        unsaved,
    }
}

async fn page(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<PageQuery>,
    tz: Tz,
) -> AppResult<Response> {
    actor.require_owner()?;
    let picked = q.f.as_deref().is_some_and(handbook::is_page);
    let want = q.f.clone().filter(|f| handbook::is_page(f));
    let (rows, file, history, old, sections) = state
        .db
        .run(async move |c| {
            let names = handbook::pages(c).await?;
            let mut rows: Vec<(String, String)> = Vec::new();
            for n in &names {
                rows.push((n.clone(), handbook::read(c, n).await.map(|g| blurb(&g.text)).unwrap_or_default()));
            }
            // On the desktop, the first page shows when none is picked.
            let name = want.or_else(|| names.first().cloned());
            let file = match &name {
                Some(n) => handbook::read(c, n).await.ok(),
                None => None,
            };
            let history = match (&file, q.history) {
                (Some(f), Some(1)) => handbook::revisions(c, &f.name, 50).await?,
                _ => Vec::new(),
            };
            let old = match (&file, q.rev) {
                (Some(f), Some(r)) if r > 0 && r < f.rev => {
                    handbook::revision_text(c, &f.name, r).await?.map(|t| handbook::File {
                        name: f.name.clone(),
                        sections: handbook::split(&t),
                        text: t,
                        rev: r,
                        updated_at: 0,
                        author: String::new(),
                    })
                }
                _ => None,
            };
            // The handbook is no project's: only ids that name theirs, of both versions shown.
            let mentions = markdown::Mentions::load(
                c,
                None,
                &[file.as_ref().map_or("", |f| f.text.as_str()), old.as_ref().map_or("", |g| g.text.as_str())],
            )
            .await?;
            let old = old.map(|g| (g.rev, section_views(&g, &mentions)));
            let sections = file.as_ref().map(|f| section_views(f, &mentions)).unwrap_or_default();
            Ok((rows, file, history, old, sections))
        })
        .await?;
    let editor = match (&file, q.edit) {
        (Some(f), Some(1)) => Some(file_editor(&f.name, f.text.clone(), f.rev, Vec::new(), String::new(), false)),
        _ => None,
    };
    let now = crate::util::now_ms();
    // `taken` comes from the address: only the file's own section titles are shown (03-3).
    let taken = q.taken.as_deref().and_then(|t| {
        super::editor::known_sections(t, file.iter().flat_map(|f| f.sections.iter().map(|s| s.title.as_str())))
    });
    let notice = match (q.saved, q.error.as_deref()) {
        (Some(r), _) => Some((
            true,
            match taken.as_deref() {
                Some(t) => {
                    format!("Saved as rev {r}, with the newer version of {t} merged in. Agents read it from now on.")
                }
                None => format!("Saved as rev {r}. Agents read it from now on."),
            },
        )),
        (None, Some("same")) => Some((true, "Nothing changed.".to_owned())),
        (None, Some(_)) => Some((false, "That didn't work; nothing was saved. See the log.".to_owned())),
        _ => None,
    };
    let page_nav = nav(&state, &actor, "/handbook").await;
    render(HandbookPage {
        nav: if picked { page_nav.back_to("/handbook", "Handbook") } else { page_nav },
        files: rows
            .into_iter()
            .map(|(n, b)| FileRow { selected: file.as_ref().is_some_and(|f| f.name == n), name: n, blurb: b })
            .collect(),
        picked,
        line: file
            .as_ref()
            .map(|f| format!("rev {} · edited {} by {}", f.rev, crate::util::ago(f.updated_at, now), f.author))
            .unwrap_or_default(),
        sections,
        rev: file.as_ref().map(|f| f.rev).unwrap_or(0),
        file: file.map(|f| f.name),
        editor,
        history: history
            .into_iter()
            .map(|r| RevRow { rev: r.rev, when: tz.short(r.at), who: r.author, what: r.what })
            .collect(),
        old,
        notice,
    })
}

#[derive(Deserialize)]
struct SaveForm {
    f: String,
    /// The revision the owner started from.
    base_rev: i64,
    text: String,
}

enum Saved {
    Done(i64, String, String),
    Same,
    Conflicts(handbook::File, crate::projectdoc::Merged),
    /// Not saved (too big): the file as it is, the text that was to be saved, and why.
    Refused(handbook::File, String, String),
}

/// A save that failed partway: an error, so `db.write` rolls back what it had written (a revision
/// without its file), carrying the file as it is and the text that was to be saved, for the editor.
#[derive(Debug)]
struct NotSaved(handbook::File, String);

impl std::fmt::Display for NotSaved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} wasn't saved", self.0.name)
    }
}

impl std::error::Error for NotSaved {}

/// Saves the whole file. Over a newer revision (the consultant's), it merges by section like the
/// project document: the owner's edits stay, the other sections take the newer text; where both
/// changed one, the editor comes back with the other version to pick.
async fn save(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Extension(ip): Extension<ClientIp>,
    Form(form): Form<SaveForm>,
) -> AppResult<Response> {
    actor.require_owner()?;
    if !handbook::is_page(&form.f) {
        return Err(AppError::NotFound);
    }
    let f = form.f.clone();
    let data = state.config.data_dir();
    let mine = form.text.replace("\r\n", "\n");
    // The revision is theirs (it said "owner" for everyone).
    let who = actor.name();
    let res = state
        .db
        // One write: the file is merged against the version that the save then replaces.
        .run_write(async move |c| {
            let cur = handbook::read(c, &form.f).await?;
            let (text, taken) = if form.base_rev == cur.rev {
                (mine, Vec::new())
            } else {
                let base = handbook::revision_text(c, &form.f, form.base_rev).await?.unwrap_or_default();
                let m = crate::projectdoc::merge(&base, &cur.text, &mine);
                if !m.conflicts.is_empty() {
                    return Ok(Saved::Conflicts(cur, m));
                }
                (m.text, m.taken)
            };
            if text.len() > handbook::MAX_FILE {
                let why = format!(
                    "That would make it bigger than {} KB, the most a handbook file can be. Nothing was saved; shorten it, or move parts into another file.",
                    handbook::MAX_FILE / 1024
                );
                return Ok(Saved::Refused(cur, text, why));
            }
            let what = match crate::projectdoc::changed_sections(&cur.text, &text) {
                w if w.is_empty() => "the whole file".to_owned(),
                w => w,
            };
            match handbook::save(c, &form.f, &cur.version(), &text, &who, &what).await {
                Ok(rev) => {
                    // Every project's agent hears of the owner's edit (D-320).
                    let everyone = handbook::audience(c, &[]).await?;
                    handbook::announce(c, &everyone, &form.f, rev, &what, &who, &[]).await?;
                    Ok(Saved::Done(rev, what, taken.join(", ")))
                }
                Err(handbook::SaveError::Unchanged) => Ok(Saved::Same),
                Err(e) => {
                    tracing::warn!("saving {}: {e:#}", form.f);
                    Err(NotSaved(cur, text).into())
                }
            }
        })
        .await;
    match res {
        Ok(Saved::Done(rev, what, taken)) => {
            // The files on disk follow the committed text, written after the commit: never ahead of
            // the database, and not while every other writer waits on the write lock.
            if let Err(e) = state.db.run(async move |c| handbook::mirror(c, &data).await).await {
                tracing::warn!("writing out the handbook: {e:#}");
            }
            let e = Entry::new(&actor, Via::Page, Action::Write, format!("handbook: edited {f}, {what} (rev {rev})"))
                .ip(Some(ip.0));
            activity::write(&state.db, e).await;
            let taken = if taken.is_empty() { String::new() } else { format!("&taken={}", enc(&taken)) };
            Ok(Redirect::to(&format!("/handbook?f={}&saved={rev}{taken}", enc(&f))).into_response())
        }
        Ok(Saved::Same) => Ok(Redirect::to(&format!("/handbook?f={}&error=same", enc(&f))).into_response()),
        Ok(Saved::Conflicts(cur, m)) => editor_again(&state, &actor, cur, m.text, m.conflicts, None).await,
        // The page was posted, so a redirect would lose the text (NEW-1): the editor again, with it.
        Ok(Saved::Refused(cur, text, why)) => editor_again(&state, &actor, cur, text, Vec::new(), Some(why)).await,
        Err(e) => match e.downcast::<NotSaved>() {
            Ok(NotSaved(cur, text)) => {
                let why = "That didn't work; nothing was saved. See the log.".to_owned();
                editor_again(&state, &actor, cur, text, Vec::new(), Some(why)).await
            }
            Err(e) => {
                tracing::warn!("saving {f}: {e:#}");
                Ok(Redirect::to(&format!("/handbook?f={}&error=failed", enc(&f))).into_response())
            }
        },
    }
}

/// The editor again after a save that didn't happen (both changed a section, too big, an error),
/// with the owner's text in it, marked unsaved so leaving asks before it's dropped (06-7).
async fn editor_again(
    state: &AppState,
    actor: &Actor,
    cur: handbook::File,
    text: String,
    conflicts: Vec<crate::projectdoc::Conflict>,
    why: Option<String>,
) -> AppResult<Response> {
    let names = state.db.run(async |c| handbook::pages(c).await).await.unwrap_or_default();
    let now = crate::util::now_ms();
    render(HandbookPage {
        nav: nav(state, actor, "/handbook").await.back_to("/handbook", "Handbook"),
        files: names.into_iter().map(|n| FileRow { selected: n == cur.name, name: n, blurb: String::new() }).collect(),
        picked: true,
        line: format!("rev {} · edited {} by {}", cur.rev, crate::util::ago(cur.updated_at, now), cur.author),
        sections: Vec::new(),
        rev: cur.rev,
        editor: Some(file_editor(
            &cur.name,
            text,
            cur.rev,
            MdEditor::conflicts_of(conflicts),
            cur.author.clone(),
            true,
        )),
        file: Some(cur.name),
        history: Vec::new(),
        old: None,
        notice: why.map(|w| (false, w)),
    })
}

#[derive(Deserialize)]
struct PreviewForm {
    text: String,
}

/// The editor's preview: the Markdown as the page shows it.
async fn preview(Extension(actor): Extension<Actor>, Form(f): Form<PreviewForm>) -> AppResult<Response> {
    actor.require_owner()?;
    let text: String = f.text.chars().take(handbook::MAX_FILE).collect();
    Ok(([(header::CONTENT_TYPE, "text/html; charset=utf-8")], local_links(&markdown::to_html(&text))).into_response())
}

#[derive(Deserialize)]
struct RevQuery {
    f: String,
    since: i64,
}

/// For the editor while it's open: a newer revision than the one it started from, by whom, and
/// which sections it changed.
async fn rev(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<RevQuery>,
) -> AppResult<Response> {
    actor.require_owner()?;
    let v = state
        .db
        .run(async move |c| {
            let cur = handbook::read(c, &q.f).await?;
            let changed = if cur.rev > q.since {
                let base = handbook::revision_text(c, &q.f, q.since).await?.unwrap_or_default();
                crate::projectdoc::changed_sections(&base, &cur.text)
            } else {
                String::new()
            };
            Ok(json!({"rev": cur.rev, "author": cur.author, "changed": changed}))
        })
        .await?;
    Ok(Json(v).into_response())
}

#[derive(Deserialize)]
struct BundleQuery {
    /// The version the machine has; nothing is sent when it's the current one.
    have: Option<String>,
}

/// Every file of the handbook, for `flow` to keep a copy on its machine (the owner, 2026-11-18,
/// D-209). Any signed-in caller may read it, as agents read it through MCP.
async fn api_bundle(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<BundleQuery>,
) -> AppResult<Response> {
    if matches!(actor, Actor::Anonymous | Actor::Builder { .. }) {
        return Err(AppError::Forbidden("the handbook is for signed-in callers"));
    }
    let (version, files) = state.db.run(async |c| handbook::bundle(c).await).await?;
    if q.have.as_deref() == Some(version.as_str()) {
        return Ok(Json(json!({"version": version, "unchanged": true})).into_response());
    }
    use base64::Engine;
    // Text as it is; an image's bytes in base64.
    let files: Vec<serde_json::Value> = files
        .into_iter()
        .map(|(p, bytes)| match String::from_utf8(bytes) {
            Ok(t) => json!({"path": p, "text": t}),
            Err(e) => json!({"path": p, "b64": base64::engine::general_purpose::STANDARD.encode(e.as_bytes())}),
        })
        .collect();
    Ok(Json(json!({"version": version, "files": files})).into_response())
}

#[cfg(test)]
mod tests {
    #[test]
    fn links_between_pages_open_here() {
        assert_eq!(
            super::local_links(
                r#"<a href="OWNER.md">x</a> <a href="https://x.y/a.md">y</a> <a href="MACHINE.md#ports">z</a>"#
            ),
            r#"<a href="/handbook?f=OWNER.md">x</a> <a href="https://x.y/a.md">y</a> <a href="/handbook?f=MACHINE.md#ports">z</a>"#
        );
        // A file without a page of its own is named, not linked (it would be a 404); anchors stay.
        assert_eq!(
            super::local_links(
                r##"(<a href="templates/w/README.md" title="t"><code>templates/w/</code></a>) <a href="#ports">p</a>"##
            ),
            r##"(<span title="In the handbook's copy on every machine: ~/.local/share/agentflow/handbook/templates/w/README.md"><code>templates/w/</code></span>) <a href="#ports">p</a>"##
        );
    }

    #[test]
    fn sections_get_githubs_anchors() {
        assert_eq!(super::anchor("How they like work done"), "how-they-like-work-done");
        assert_eq!(super::anchor("`flow remote` and C#/.NET"), "flow-remote-and-cnet");
        let f = crate::handbook::File {
            name: "OWNER.md".into(),
            text: String::new(),
            sections: crate::handbook::split("# OWNER\n\nIntro.\n\n## Notes\n\na\n\n## Notes\n\nb\n"),
            rev: 1,
            updated_at: 0,
            author: String::new(),
        };
        let mentions = crate::markdown::Mentions::default();
        let anchors: Vec<String> = super::section_views(&f, &mentions).into_iter().map(|s| s.anchor).collect();
        assert_eq!(anchors, ["", "notes", "notes-1"]);
    }

    /// Review of #189, item 1: a link to a `###` (CONSULTANT.md has one) finds its heading.
    #[test]
    fn headings_inside_a_section_get_anchors_too() {
        let text = "# C\n\n## External\n\na\n\n### Contributions sent before AgentFlow\n\nb\n\n\
                    ### `flow` & [a link](OWNER.md)\n\nc\n\n## Notes\n\n#### Notes\n\nd\n";
        let f = crate::handbook::File {
            name: "CONSULTANT.md".into(),
            text: String::new(),
            sections: crate::handbook::split(text),
            rev: 1,
            updated_at: 0,
            author: String::new(),
        };
        let mentions = crate::markdown::Mentions::default();
        let views = super::section_views(&f, &mentions);
        let html = &views[1].html;
        assert!(html.contains(r#"<h3 id="contributions-sent-before-agentflow">Contributions sent"#), "{html}");
        assert!(html.contains(r#"<h3 id="flow--a-link">"#), "{html}");
        // Counted with the sections' own anchors.
        assert_eq!(views[2].anchor, "notes");
        assert!(views[2].html.contains(r#"<h4 id="notes-1">Notes</h4>"#), "{}", views[2].html);
    }
}
