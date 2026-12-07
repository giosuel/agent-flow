//! Markdown to HTML for record bodies and the handbook. Agents write the text, so it's treated as
//! untrusted: raw HTML is shown as text, and links and images keep only http(s), mailto and
//! relative targets.
//!
//! Record ids written in a text (D-258, N-22, lituus/T-88) become links to their records when they
//! exist (D-271): `Ids` collects a page's ids, `Mentions` looks them all up in one query when the
//! page is shown, and nothing is stored. Ids in code, in links and in URLs stay as they are, and so
//! do longer words that only contain one (ABC-12, T-12a, x/T-1/y). A link's text is the id as
//! written, escaped like any other text.

use std::ops::Range;

use pulldown_cmark::{CowStr, Event, LinkType, Options, Parser, Tag, TagEnd, TextMergeStream, html};

use crate::records::{self, Kind, Record, RecordRef};

/// Markdown as HTML, without looking up ids.
pub fn to_html(md: &str) -> String {
    render(md, &mut |_| None)
}

/// Finds an id's record: (its page, its title) for the link, or None to leave it as text.
type Linker<'l> = dyn FnMut(&RecordRef) -> Option<(String, String)> + 'l;

fn render(md: &str, link: &mut Linker) -> String {
    let mut out = String::new();
    html::push_html(&mut out, events(md, link).into_iter());
    out
}

fn events<'a>(md: &'a str, link: &mut Linker) -> Vec<Event<'a>> {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut out = Vec::new();
    // Inside a link or an image's text, or a code block, ids stay as they are.
    let (mut in_link, mut in_code) = (0usize, false);
    // Merged, so a word the parser splits ("a_T-1" at the "_") is still seen whole.
    for e in TextMergeStream::new(Parser::new_ext(md, opts)) {
        match e {
            Event::Html(s) | Event::InlineHtml(s) => out.push(Event::Text(s)),
            Event::Start(Tag::Link { link_type, dest_url, title, id }) => {
                in_link += 1;
                out.push(Event::Start(Tag::Link { link_type, dest_url: safe_url(dest_url), title, id }));
            }
            Event::Start(Tag::Image { link_type, dest_url, title, id }) => {
                in_link += 1;
                out.push(Event::Start(Tag::Image { link_type, dest_url: safe_url(dest_url), title, id }));
            }
            e @ Event::End(TagEnd::Link | TagEnd::Image) => {
                in_link = in_link.saturating_sub(1);
                out.push(e);
            }
            e @ Event::Start(Tag::CodeBlock(_)) => {
                in_code = true;
                out.push(e);
            }
            e @ Event::End(TagEnd::CodeBlock) => {
                in_code = false;
                out.push(e);
            }
            Event::Text(t) if in_link == 0 && !in_code => linked(t, link, &mut out),
            other => out.push(other),
        }
    }
    out
}

/// A piece of text, with the ids `link` finds made links.
fn linked<'a>(text: CowStr<'a>, link: &mut Linker, out: &mut Vec<Event<'a>>) {
    let mut at = 0;
    for (range, r) in ids_in(&text) {
        let Some((url, title)) = link(&r) else { continue };
        if range.start > at {
            out.push(Event::Text(text[at..range.start].to_owned().into()));
        }
        out.push(Event::Start(Tag::Link {
            link_type: LinkType::Inline,
            dest_url: url.into(),
            title: title.into(),
            id: CowStr::Borrowed(""),
        }));
        out.push(Event::Text(text[range.clone()].to_owned().into()));
        out.push(Event::End(TagEnd::Link));
        at = range.end;
    }
    match at {
        0 => out.push(Event::Text(text)),
        _ if at < text.len() => out.push(Event::Text(text[at..].to_owned().into())),
        _ => {}
    }
}

/// The record ids in a piece of text, with where they are. URLs (anything with "://", or
/// starting "www.") are left alone up to the next space.
fn ids_in(text: &str) -> Vec<(Range<usize>, RecordRef)> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let end = b[i..].iter().position(u8::is_ascii_whitespace).map_or(b.len(), |n| i + n);
        let word = &text[i..end];
        if !word.contains("://") && !word.starts_with("www.") {
            out.extend(ids_in_word(word).into_iter().map(|(r, id)| (i + r.start..i + r.end, id)));
        }
        i = end;
    }
    out
}

fn ids_in_word(w: &str) -> Vec<(Range<usize>, RecordRef)> {
    let b = w.as_bytes();
    // What an id may not follow: it would be the end of a longer word or a path ("ABC-12",
    // "x/T-1", "a.T-1", "#T-1", "ÄT-1"). Other punctuation doesn't, ASCII or not: “D-3”, T-1–T-5.
    let joins = |c: char| c.is_alphanumeric() || "_-/.:#@=\\".contains(c);
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        // An id starts with an ASCII byte, so `i` is then a char boundary.
        if b[i].is_ascii()
            && !w[..i].chars().next_back().is_some_and(joins)
            && let Some((len, r)) = id_at(w, i)
        {
            out.push((i..i + len, r));
            i += len;
            continue;
        }
        i += 1;
    }
    out
}

/// An id at `i`: its length and what it names.
fn id_at(w: &str, i: usize) -> Option<(usize, RecordRef)> {
    let b = w.as_bytes();
    let mut j = i;
    let mut project = None;
    // A project first ("lituus/"): a slug, then a slash.
    if b[j].is_ascii_lowercase() || b[j].is_ascii_digit() {
        while j < b.len() && (b[j].is_ascii_lowercase() || b[j].is_ascii_digit() || b[j] == b'-') {
            j += 1;
        }
        if j - i > 40 || b.get(j) != Some(&b'/') {
            return None;
        }
        project = Some(w[i..j].to_owned());
        j += 1;
    }
    let kind = Kind::ALL.into_iter().find(|k| {
        let p = k.prefix().as_bytes();
        b[j..].starts_with(p) && b.get(j + p.len()) == Some(&b'-')
    })?;
    let from = j + kind.prefix().len() + 1;
    let mut k = from;
    while k < b.len() && b[k].is_ascii_digit() {
        k += 1;
    }
    // Numbers start at 1 and have no leading zero, so "T-012" isn't T-12.
    if k == from || b[from] == b'0' || k - from > 9 {
        return None;
    }
    // A longer word that starts with an id ("T-12a", "T-12-3", "x/T-1/y"), or a file's name
    // ("N-1.md").
    // `k` follows an ASCII digit: a char boundary.
    match w[k..].chars().next() {
        Some(c) if c.is_alphanumeric() || "_-/@".contains(c) => return None,
        Some('.' | ':') if b.get(k + 1).is_some_and(u8::is_ascii_alphanumeric) => return None,
        _ => {}
    }
    Some((k - i, RecordRef { project, kind, number: w[from..k].parse().ok()? }))
}

/// The record ids a Markdown text mentions, in order: not in code, links or URLs.
pub fn record_ids(md: &str) -> Vec<RecordRef> {
    let mut ids = Vec::new();
    events(md, &mut |r| {
        ids.push(r.clone());
        None
    });
    ids
}

/// Most ids a page looks up: three parameters each, under SQLite's old limit of 999. Further ids
/// stay text.
const MAX_IDS: usize = 300;

/// The record ids written in a page's texts, to look up together: `slug` is the project of an id
/// without one; without it (the handbook) only ids like lituus/T-88 count.
pub struct Ids {
    slug: Option<String>,
    want: Vec<(String, Kind, i64)>,
}

impl Ids {
    pub fn of(slug: Option<&str>, texts: &[&str]) -> Ids {
        let mut want = Vec::new();
        for t in texts {
            for r in record_ids(t) {
                if let Some(k) = key(&r, slug)
                    && !want.contains(&k)
                    && want.len() < MAX_IDS
                {
                    want.push(k);
                }
            }
        }
        Ids { slug: slug.map(str::to_owned), want }
    }

    /// The records that exist, in one query.
    pub async fn load(self, c: &mut crate::sql::Conn) -> anyhow::Result<Mentions> {
        Ok(Mentions { found: records::find_many(c, &self.want).await?, slug: self.slug })
    }
}

fn key(r: &RecordRef, slug: Option<&str>) -> Option<(String, Kind, i64)> {
    Some((r.project.as_deref().or(slug)?.to_owned(), r.kind, r.number))
}

/// The records a page's texts mention (D-271), looked up when the page is shown.
#[derive(Default)]
pub struct Mentions {
    slug: Option<String>,
    /// In the order the texts first mention them.
    pub found: Vec<Record>,
}

impl Mentions {
    pub async fn load(c: &mut crate::sql::Conn, slug: Option<&str>, texts: &[&str]) -> anyhow::Result<Mentions> {
        Ids::of(slug, texts).load(c).await
    }

    /// Markdown as HTML, with the ids of records that exist as links.
    pub fn html(&self, md: &str) -> String {
        render(md, &mut |r| self.link(r))
    }

    /// Plain text (the owner's words, an answer) as HTML: escaped, with the ids as links.
    pub fn text_html(&self, text: &str) -> String {
        let mut events = Vec::new();
        linked(CowStr::Borrowed(text), &mut |r| self.link(r), &mut events);
        let mut out = String::new();
        html::push_html(&mut out, events.into_iter());
        out
    }

    fn link(&self, r: &RecordRef) -> Option<(String, String)> {
        let (project, kind, number) = key(r, self.slug.as_deref())?;
        self.found
            .iter()
            .find(|f| f.project == project && f.kind == kind && f.number == number)
            .map(|f| (f.url(), f.title.clone()))
    }
}

fn safe_url(url: CowStr) -> CowStr {
    let lower = url.trim().to_ascii_lowercase();
    let scheme =
        lower.split_once(':').map(|(s, _)| s).filter(|s| !s.contains('/') && !s.contains('?') && !s.contains('#'));
    match scheme {
        None | Some("http") | Some("https") | Some("mailto") => url,
        Some(_) => CowStr::Borrowed("#"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_markdown_is_defused() {
        let html = to_html("Hi <script>alert(1)</script> [x](javascript:alert(1)) [y](https://a.b/c) [z](/p/v/T-1)");
        assert!(!html.contains("<script>"), "{html}");
        assert!(html.contains("&lt;script&gt;"));
        assert!(html.contains(r##"href="#""##));
        assert!(html.contains(r#"href="https://a.b/c""#));
        assert!(html.contains(r#"href="/p/v/T-1""#));
        assert!(to_html("![i](data:text/html,x)").contains(r##"src="#""##));
        assert!(to_html("- a\n- b").contains("<li>a</li>"));
        assert!(to_html("```\ncode\n```").contains("<pre><code>"));
    }

    /// Renders with these records existing (`project/T-1`), the page in project `im`.
    fn linked_html(md: &str, exist: &[&str]) -> String {
        let mut link = |r: &RecordRef| {
            let id = format!("{}/{}-{}", r.project.as_deref().unwrap_or("im"), r.kind.prefix(), r.number);
            exist.contains(&id.as_str()).then(|| (format!("/p/{id}"), format!("Title of {id}")))
        };
        render(md, &mut link)
    }

    /// D-271: ids of records that exist become links to them, the id as the link's text.
    #[test]
    fn record_ids_become_links() {
        let html = linked_html(
            "Handover in N-58, see (T-127) and D-3's why; ADR-2, PR-9, TT-4.",
            &["im/N-58", "im/T-127", "im/D-3", "im/ADR-2", "im/PR-9", "im/TT-4"],
        );
        for id in ["N-58", "T-127", "D-3", "ADR-2", "PR-9", "TT-4"] {
            assert!(
                html.contains(&format!(r#"<a href="/p/im/{id}" title="Title of im/{id}">{id}</a>"#)),
                "{id}: {html}"
            );
        }
        assert!(html.contains("Handover in <a") && html.contains("</a>, see (<a"), "{html}");
        assert!(html.contains("</a>'s why"), "{html}");
        // In a heading, a list and a table too.
        let html = linked_html("# About T-1\n\n- T-1\n\n| a |\n|---|\n| T-1 |", &["im/T-1"]);
        assert_eq!(html.matches(r#"<a href="/p/im/T-1""#).count(), 3, "{html}");
    }

    #[test]
    fn another_projects_ids_link_into_it() {
        let html = linked_html("Like lituus/T-88 and agent-flow/D-12.", &["lituus/T-88", "agent-flow/D-12"]);
        assert!(html.contains(r#"<a href="/p/lituus/T-88" title="Title of lituus/T-88">lituus/T-88</a>"#), "{html}");
        assert!(html.contains(r#"<a href="/p/agent-flow/D-12""#), "{html}");
        // Not there: plain text, and its bare part isn't taken for this project's T-88.
        let html = linked_html("Like nope/T-88.", &["im/T-88"]);
        assert_eq!(html, "<p>Like nope/T-88.</p>\n");
    }

    #[test]
    fn unknown_ids_ids_in_code_links_and_urls_and_longer_words_stay_text() {
        let all = &["im/T-1", "im/T-12", "im/N-1", "im/N-58", "x/T-1"];
        let same = |md: &str| {
            let html = linked_html(md, all);
            assert!(!html.contains("<a href=\"/p/im"), "{md:?} → {html}");
            html
        };
        assert_eq!(same("T-2 isn't there"), "<p>T-2 isn't there</p>\n");
        same("`T-1` and\n\n```\nT-1\n```\n\n    T-12 indented");
        // A link already made keeps its own target and text.
        let html = same("[T-1](https://example.com) and [see T-12](/p/x/N-1) and <https://x.y/T-1>");
        assert!(html.contains(r#"<a href="https://example.com">T-1</a>"#), "{html}");
        same("![T-1](/a.png)");
        same("https://flow.giosuel.io/p/im/T-1 and http://h/?q=T-12 and www.x.com/T-1");
        let html =
            same("ABC-12 SNT-1 T-12a T-12-3 T-12_ a_T-1 x/T-1/y /tmp/x/N-58 N-58.md T-012 #T-1 a.T-1 ÄT-1 T-1é t-1");
        assert!(!html.contains("<a"), "{html}");
        // HTML shown as text isn't linked into either.
        same("<div>T-1</div>");
    }

    /// Punctuation beside an id, ASCII or not, ends the word: curly quotes, an apostrophe, a dash
    /// between two ids, an ellipsis, a no-break space (review of #187).
    #[test]
    fn ids_beside_non_ascii_punctuation_link() {
        let html = linked_html("“D-3” and D-3’s, T-1–T-5, D-3… and\u{a0}T-5.", &["im/D-3", "im/T-1", "im/T-5"]);
        assert_eq!(html.matches(r#"<a href="/p/im/D-3""#).count(), 3, "{html}");
        assert_eq!(html.matches(r#"<a href="/p/im/T-1""#).count(), 1, "{html}");
        assert_eq!(html.matches(r#"<a href="/p/im/T-5""#).count(), 2, "{html}");
    }

    #[test]
    fn without_a_project_only_ids_that_name_one_link() {
        assert_eq!(
            key(&RecordRef { project: None, kind: Kind::Task, number: 1 }, None),
            None,
            "the handbook: T-1 is nobody's"
        );
        let ids = Ids::of(None, &["T-1 and lituus/T-88, lituus/T-88 again, `lituus/T-9`"]);
        assert_eq!(ids.want, [("lituus".to_owned(), Kind::Task, 88)]);
        let ids = Ids::of(Some("im"), &["T-1 and lituus/T-88", "im/T-1 once more"]);
        assert_eq!(ids.want, [("im".to_owned(), Kind::Task, 1), ("lituus".to_owned(), Kind::Task, 88)]);
    }

    /// The owner's words and answers are plain text: escaped, with the ids linked.
    #[test]
    fn plain_text_is_escaped_with_its_ids_linked() {
        let m = Mentions {
            slug: Some("im".into()),
            found: vec![Record {
                id: 1,
                ref_id: "im/D-3".into(),
                project: "im".into(),
                project_id: 1,
                kind: Kind::Decision,
                number: 3,
                title: "Say \"hi\" <b>".into(),
                body: String::new(),
                state: "current".into(),
                milestone: None,
                milestone_id: None,
                position: None,
                tags: Vec::new(),
                data: serde_json::json!({}),
                author: "im".into(),
                created_at: 0,
                updated_at: 0,
            }],
        };
        assert_eq!(
            m.text_html("Like D-3 & <i>D-4</i>"),
            r#"Like <a href="/p/im/D-3" title="Say &quot;hi&quot; &lt;b&gt;">D-3</a> &amp; &lt;i&gt;D-4&lt;/i&gt;"#
        );
        assert_eq!(m.text_html("*T-1*"), "*T-1*", "not Markdown");
        assert!(m.html("**D-3**").contains(r#"<strong><a href="/p/im/D-3""#));
    }
}
