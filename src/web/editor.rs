//! The Markdown editor the project document and the handbook share (the owner, 2026-11-18: "make
//! the handbook the same as the project document … in the markdown editor instead with the
//! preview. reuse the components"): the whole file as Markdown, a live preview beside it (Markdown
//! or Preview on the phone), Ctrl+S, closing asks before dropping edits, a banner when a newer
//! version was saved meanwhile, and the other side's version of a section both changed, to pick.
//! The template is `md_editor.html`; the script and styles go by `form[data-md-editor]`.

/// A section both changed, offered to pick: its title, the other side's version (Markdown, for the
/// editor, and rendered), and whether the editor's text still has it.
pub struct Conflict {
    pub title: String,
    pub theirs: String,
    pub theirs_html: String,
    pub mine_kept: bool,
}

pub struct MdEditor {
    /// Where Save posts.
    pub action: String,
    /// Fields the save needs besides `base_rev` and `text` (e.g. the file's name).
    pub hidden: Vec<(&'static str, String)>,
    /// The revision the text started from.
    pub base_rev: i64,
    pub text: String,
    pub preview_html: String,
    /// Posts `text` and answers the preview's HTML.
    pub preview_url: String,
    /// Answers `{rev, author, changed}` for `since=<rev>`, for the banner; empty: no banner.
    pub rev_url: String,
    pub conflicts: Vec<Conflict>,
    /// Who saved the version merged in, for the conflict banner.
    pub other: String,
    pub cancel_href: String,
    /// Cancel stays in the page's dialog.
    pub cancel_dlg: bool,
    /// What the text box holds, for screen readers.
    pub label: String,
    /// The footer's line on the right, e.g. who hears of the edit.
    pub note: String,
    /// The text is the owner's and saved nowhere: a save given back (too big, or saved meanwhile).
    /// Closing or leaving asks before it's dropped, though the page came with it (06-7).
    pub unsaved: bool,
}

impl MdEditor {
    /// The conflicts of a merge, ready to show.
    pub fn conflicts_of(list: Vec<crate::projectdoc::Conflict>) -> Vec<Conflict> {
        list.into_iter()
            .map(|c| {
                let body = c.theirs.split_once('\n').map(|x| x.1).unwrap_or("");
                Conflict {
                    theirs_html: crate::markdown::to_html(body),
                    title: c.title,
                    theirs: c.theirs.trim_end().to_owned(),
                    mine_kept: c.mine_kept,
                }
            })
            .collect()
    }
}

/// The sections a save took from the newer version, as the address names them (`taken`), when
/// they're all sections of the document now: the notice shows only the document's own titles,
/// never other text from the address (03-3). Titles are joined with ", " and may hold one too.
pub fn known_sections<'a>(taken: &str, titles: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let titles: Vec<&str> = titles.into_iter().collect();
    let mut rest = taken;
    loop {
        // The longest title that starts what's left and ends there or at the next ", ".
        let t = titles
            .iter()
            .filter(|t| !t.is_empty() && rest.strip_prefix(**t).is_some_and(|r| r.is_empty() || r.starts_with(", ")))
            .max_by_key(|t| t.len())?;
        rest = &rest[t.len()..];
        if rest.is_empty() {
            return Some(taken.to_owned());
        }
        rest = &rest[2..];
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_the_documents_own_titles_come_from_the_address() {
        let titles = ["Introduction", "Roadmap", "Build, test and release"];
        let known = |t: &str| super::known_sections(t, titles);
        assert_eq!(known("Roadmap").as_deref(), Some("Roadmap"));
        assert_eq!(known("Roadmap, Build, test and release").as_deref(), Some("Roadmap, Build, test and release"));
        assert_eq!(known("Build, test and release, Roadmap").as_deref(), Some("Build, test and release, Roadmap"));
        assert_eq!(known(""), None);
        assert_eq!(known("Roadmap, our new bank details"), None);
        assert_eq!(known("Roadmapx"), None);
        assert_eq!(known("Roadmap, "), None);
    }
}
