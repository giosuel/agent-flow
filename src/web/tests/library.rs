//! The UI library: tokens, components and the catalogue.

use super::*;

/// The UI library (M15): pages load its stylesheet first and carry the icon sprite scripts draw
/// from, and the button and icon-button kinds it replaced are gone from templates and scripts.
/// The tokens are the only place for a colour or a size (M15.5, T-120; the owner, 2026-11-23,
/// D-245: "make sure that we reuse all these elements instead of writing new ones from scratch").
/// Outside ui.css's token block there's no hex colour and no font size in px, and an icon's size
/// is one of the four icon tokens. A new one-off value fails here; it goes into the tokens, or
/// uses one that's there.
#[test]
fn colours_and_sizes_come_from_the_tokens() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("static");
    let strip = |css: &str| {
        let mut out = String::new();
        let mut rest = css;
        while let Some(i) = rest.find("/*") {
            out.push_str(&rest[..i]);
            rest = rest[i..].find("*/").map_or("", |j| &rest[i + j + 2..]);
        }
        out + rest
    };
    let ui = std::fs::read_to_string(root.join("ui.css")).unwrap();
    let tokens_end =
        ui.find(":root").and_then(|i| ui[i..].find('}').map(|j| i + j)).expect("ui.css starts with its tokens");
    for (name, css) in [
        ("ui.css", strip(&ui[tokens_end..])),
        ("app.css", strip(&std::fs::read_to_string(root.join("app.css")).unwrap())),
    ] {
        for (n, line) in css.lines().enumerate() {
            let hex = line.match_indices('#').any(|(i, _)| {
                let h: String = line[i + 1..].chars().take_while(|c| c.is_ascii_hexdigit()).collect();
                matches!(h.len(), 3 | 4 | 6 | 8)
                    && !line[i + 1 + h.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-')
            });
            assert!(!hex, "{name}, line {} (comments stripped): a hex colour outside the tokens: {line}", n + 1);
            let px_font = line.split("font-size:").skip(1).any(|v| {
                let v = v.trim_start();
                v.starts_with(|c: char| c.is_ascii_digit())
                    && v.split([';', '}']).next().unwrap_or("").trim().ends_with("px")
            });
            assert!(!px_font, "{name}, line {}: a font size in px outside the tokens: {line}", n + 1);
            // An icon's size: a rule whose selector names .i sets width and height with the tokens.
            if let Some((sel, decls)) = line.split_once('{') {
                let icon = sel
                    .split(|c: char| c == ',' || c == '>' || c.is_whitespace())
                    .any(|t| t == ".i" || t.starts_with(".i:") || t.starts_with(".i."));
                for d in decls.split([';', '}']) {
                    let Some((k, v)) = d.split_once(':') else { continue };
                    let (k, v) = (k.trim(), v.trim());
                    let px = v.starts_with(|c: char| c.is_ascii_digit()) && v.ends_with("px");
                    assert!(
                        !(icon && (k == "width" || k == "height") && px),
                        "{name}, line {}: an icon size outside --ic-2xs/--ic-xs/--ic-sm/--ic/--ic-lg: {line}",
                        n + 1
                    );
                }
            }
        }
    }
}

/// A stray `}` at the top level of a stylesheet isn't an error the browser shows: it becomes part
/// of the next rule's selector, and that rule is dropped (06-1: the warning cards lost their amber
/// border to one left over from a removed media query). Every brace opens and closes in order.
#[test]
fn stylesheets_balance_their_braces() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("static");
    for name in ["ui.css", "app.css"] {
        let css = std::fs::read_to_string(root.join(name)).unwrap();
        let mut depth = 0i32;
        let mut rest = css.as_str();
        let mut line = 1;
        while let Some(c) = rest.chars().next() {
            if rest.starts_with("/*") {
                let end = rest.find("*/").map_or(rest.len(), |j| j + 2);
                line += rest[..end].matches('\n').count();
                rest = &rest[end..];
                continue;
            }
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                '\n' => line += 1,
                _ => {}
            }
            assert!(depth >= 0, "{name}, line {line}: a `}}` with no `{{` before it");
            rest = &rest[c.len_utf8()..];
        }
        assert_eq!(depth, 0, "{name}: a `{{` that isn't closed");
    }
}

#[test]
fn the_ui_library_replaced_the_old_buttons() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let base = std::fs::read_to_string(root.join("templates/base.html")).unwrap();
    let ui = base.find("/static/ui.css").expect("ui.css linked");
    assert!(ui < base.find("/static/app.css").unwrap(), "the library first, page layouts after");
    assert!(base.contains("icons::sprite()"));
    // A page's stylesheet lays pages out; it never redefines a library component (the library's
    // `.bare` once met the sign-in page's `.bare` and grew the copy button by 48 px).
    let app = std::fs::read_to_string(root.join("static/app.css")).unwrap();
    let ui = std::fs::read_to_string(root.join("static/ui.css")).unwrap();
    let class_of = |l: &str| -> Option<String> {
        let rest = l.trim_start().strip_prefix('.')?;
        Some(rest.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).next()?.to_owned())
    };
    // Every class a library rule names, not only its first: `.field .opt` met the answer cards' `.opt`.
    let roots: std::collections::BTreeSet<String> = ui
        .lines()
        .filter(|l| l.contains('{') && !l.trim_start().starts_with(['/', '@', '-']))
        .flat_map(|l| {
            let sel = l.split('{').next().unwrap_or("");
            sel.split('.')
                .skip(1)
                .map(|c| {
                    c.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
                        .next()
                        .unwrap_or("")
                        .to_owned()
                })
                .collect::<Vec<_>>()
        })
        .filter(|c| !c.is_empty())
        .collect();
    for line in app.lines() {
        if let Some(class) = class_of(line) {
            assert!(!roots.contains(&class), "app.css redefines the library's .{class}: {line}");
        }
    }
    // Every card's header is the one bar (the owner, 2026-11-25, D-276): no card opens with a title
    // inside its padding or an uppercase label instead.
    for f in std::fs::read_dir("templates").unwrap() {
        let path = f.unwrap().path();
        let t = std::fs::read_to_string(&path).unwrap();
        for open in ["<section class=\"card pad", "<div class=\"card pad", "<details class=\"card pad", "<form"] {
            for (i, _) in t.match_indices(open) {
                let tag_end = i + t[i..].find('>').unwrap() + 1;
                if open == "<form" && !t[i..tag_end].contains("class=\"card pad") {
                    continue;
                }
                let next = t[tag_end..].trim_start();
                // A heading only screen readers see (class vh) isn't a header.
                let bad =
                    ["<div class=\"sec", "<h2", "<h3", "<summary class=\"label"].iter().any(|h| next.starts_with(h))
                        && !next[..next.find('>').unwrap_or(0)].contains("class=\"vh\"");
                assert!(
                    !bad,
                    "{}: a card with its own kind of header; use .card-head: {}",
                    path.display(),
                    &t[i..tag_end]
                );
            }
        }
    }
    let gone = [
        "ghost",
        "lsearch",
        "\"mtag",
        "\"mstate",
        "class=\"imp",
        "class=\"plat",
        "class=\"lx",
        "addtag",
        "sevdot",
        "chip subagent",
        "state-done",
        "code-chip",
        "next-tag",
        "class=\"ranges",
        "class=\"rng",
        "seg3",
        "cv-chip",
        "class=\"pills",
        "sb-menu",
        "edit.g.",
        "<datalist",
        "solid-danger",
        "icon-only",
        "reload-btn",
        "qp-btn",
        "pg-btn",
        "copy-btn",
        "rdlg-btn",
        "link-btn",
        "class=\"dlb",
        // One dialog (PR 8): the five shells and their scroll locks.
        "rdlg-back",
        "rdlg-body",
        "rdlg-head",
        "rdlg-on",
        "cdlg-back",
        "cdlg-btns",
        "sdlg-back",
        "sdlg-head",
        "sdlg-body",
        "pdlg-body",
        "ntf-back",
        "ntf-head",
        "no-scroll",
        // One table, one list row, one key-value list, one timeline (PR 9).
        "class=\"timing\"",
        "class=\"cmp\"",
        "class=\"grp\"",
        "class=\"item\"",
        "class=\"item ",
        "info-dl",
        "hist-ev",
        "hist-pt",
        "hist-tl",
        // Notices, empty states, numbers, meters, legends (PR 10); icon tiles and glyphs (PR 11).
        "mp-bar",
        "mp-80",
        "class=\"tbar",
        "ntf-empty",
        "lempty",
        "plan-empty",
        "ovp-pad",
        "ml-nothing",
        "tip-sw",
        "class=\"key\"",
        "class=\"ico\"",
        "meta-ico",
        "‹ Newer",
        "Older: {{ t }} ›",
        "Usage ›",
    ];
    for dir in ["templates", "static"] {
        for entry in std::fs::read_dir(root.join(dir)).unwrap() {
            let path = entry.unwrap().path();
            if !matches!(path.extension().and_then(|e| e.to_str()), Some("html" | "js" | "css")) {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for old in gone {
                assert!(!text.contains(old), "{} still uses {old}", path.display());
            }
            if path.extension().is_some_and(|e| e == "js") {
                assert!(
                    !text.contains(">×<") && !text.contains(">‹<"),
                    "{}: icons come from the sprite",
                    path.display()
                );
                // Confirms are the app's dialog (afDialog), never the browser's.
                assert!(
                    !text.contains(" confirm(")
                        && !text.contains("(confirm(")
                        && !text.contains(" alert(")
                        && !text.contains(" prompt("),
                    "{}: the browser's own dialogs",
                    path.display()
                );
            }
        }
    }
}

/// Enter in a filter form's search field submits it (2026-12-01: on Questions, Notes, Builds and
/// Conversations it did nothing). A browser submits a form on Enter by itself only when the form
/// has one text field or a submit button, and a filter menu's "Find a …" box is a second text
/// field. So every GET form with a text field has a submit button, the library's search field
/// (`ui::search`) brings one, and no page writes the field by hand.
#[test]
fn enter_in_a_search_field_submits_its_form() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let ui = std::fs::read_to_string(root.join("templates/ui.html")).unwrap();
    let mac = &ui[ui.find("{% macro search(").expect("the search macro")..];
    let mac = &mac[..mac.find("{% endmacro %}").unwrap()];
    assert!(mac.contains(r#"<button type="submit" class="vh" tabindex="-1">"#), "{mac}");
    let mut forms = 0;
    for f in std::fs::read_dir(root.join("templates")).unwrap() {
        let path = f.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let t = std::fs::read_to_string(&path).unwrap();
        if name != "ui.html" && name != "uilib.html" {
            assert!(!t.contains(r#"<label class="search{%"#), "{name}: a search field by hand; use ui::search");
        }
        for (i, _) in t.match_indices("<form") {
            let tag = &t[i..i + t[i..].find('>').unwrap()];
            if !tag.contains(r#"method="get""#) {
                continue;
            }
            let body = &t[i..i + t[i..].find("</form>").expect("the form's end")];
            let text_field = body.match_indices("<input").any(|(j, _)| {
                let input = &body[j..j + body[j..].find('>').unwrap()];
                let kind = input.split("type=\"").nth(1).map(|k| &k[..k.find('"').unwrap()]);
                matches!(kind, None | Some("text" | "search"))
            }) || body.contains("ui::search(");
            if text_field {
                forms += 1;
                let submits = body.contains(r#"type="submit""#) || body.contains("ui::search(");
                assert!(submits, "{name}: a GET form with a text field and no submit button:\n{tag}");
            }
        }
    }
    assert!(forms >= 5, "the Log, Questions, Notes, Builds and Conversations filters: {forms}");
}

#[test]
fn two_column_pages_end_level() {
    // The owner, 2026-11-26 (D-293): on every two-column page both columns end level, the shorter
    // one's last card growing down; a record shown as a page puts its side beside the first card.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let ui = std::fs::read_to_string(root.join("static/ui.css")).unwrap();
    assert!(ui.contains(".level > * { align-self: stretch; }"), "the library's .level");
    assert!(ui.contains(".card > .card-foot { margin-top: auto; }"), "a grown card's foot at its bottom");
    let app = std::fs::read_to_string(root.join("static/app.css")).unwrap();
    assert!(app.contains(".page > .split.rec-lay { display: grid;"), "record pages in rows");
    let mut seen = std::collections::BTreeSet::new();
    for f in std::fs::read_dir(root.join("templates")).unwrap() {
        let path = f.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let t = std::fs::read_to_string(&path).unwrap();
        for (i, _) in t.match_indices("class=\"") {
            let class = &t[i + 7..i + 7 + t[i + 7..].find('"').unwrap()];
            let first = class.split([' ', '{']).next().unwrap_or("");
            // The dashboard's side holds no cards and the conversations fill the window already.
            let two_columns = matches!(first, "ov-lay" | "plan-lay" | "npage")
                || (first == "split" && !class.starts_with("split conv") && name != "dashboard.html");
            if two_columns {
                assert!(class.split([' ', '{']).any(|c| c == "level"), "{name}: class=\"{class}\" ends level");
                seen.insert(first.to_owned());
            }
        }
    }
    assert_eq!(seen.into_iter().collect::<Vec<_>>(), ["npage", "ov-lay", "plan-lay", "split"]);
    let record = std::fs::read_to_string(root.join("templates/record.html")).unwrap();
    assert!(record.contains(r#"<div class="split rec-lay level">"#));
}

/// Assets are linked with ?v=<version> and cached for good; the profile icons are linked without
/// one, so a browser asks again the next day and a redrawn icon reaches it (06-6).
#[tokio::test]
async fn profile_icons_are_cached_for_a_day() {
    let s = TestServer::start().await;
    let cache = |path: &'static str| {
        let s = &s;
        async move {
            let res = s.http.get(s.url(path)).send().await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{path}");
            res.headers()["cache-control"].to_str().unwrap().to_owned()
        }
    };
    assert_eq!(cache("/static/avatars/owl.svg").await, "public, max-age=86400");
    assert_eq!(cache("/static/app.css").await, "public, max-age=31536000, immutable");
}

/// What a press did is a toast in the corner, not a banner on the page (the owner, 2026-12-01,
/// D-305: "can we replace all these "notitification" alerts to popups that disappear"). A success
/// goes by itself, a failure stays and is read out at once, and each names the address's keys that
/// asked for it, which the script takes off so reloading doesn't show it again. What's true of a
/// page stays a notice.
#[tokio::test]
async fn what_a_press_did_is_a_toast() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let page = owner_page(&s, &cookie, "/settings?done=passkey-removed").await;
    assert!(
        page.contains(r#"<div class="toasts"><div class="toast ok" role="status" data-toast data-drop="done">"#)
            && page.contains("<span>Passkey removed.</span>"),
        "{page}"
    );
    let page = owner_page(&s, &cookie, "/settings?done=approve-failed").await;
    assert!(page.contains(r#"<div class="toast bad" role="alert" data-toast data-drop="done">"#), "it stays: {page}");
    let page = owner_page(&s, &cookie, "/settings?s=builders&bs=error-busy").await;
    assert!(
        page.contains(r#"<div class="toast bad" role="alert" data-toast data-drop="bs">"#)
            && page.contains("cancel them first"),
        "{page}"
    );
    // The one-time link's hint points at the section below it: it stays on the page.
    let page = owner_page(&s, &cookie, "/settings?add_passkey=1").await;
    assert!(
        page.contains(r#"<p class="notice info" role="status">"#)
            && page.contains("Add a passkey for this device below")
            && !page.contains("data-toast"),
        "{page}"
    );

    // The library has it, the script moves and times it, and no page writes an outcome as a
    // banner any more: the band on top of a pane or a dialog is gone.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = |f: &str| std::fs::read_to_string(root.join(f)).unwrap();
    assert!(read("static/ui.css").contains(".toasts { position: fixed;"));
    let js = read("static/app.js");
    assert!(js.contains(r#"querySelectorAll("[data-toast]")"#) && js.contains(r#"addEventListener("animationend""#));
    assert!(!read("static/app.css").contains("notice.flash"));
    for f in std::fs::read_dir(root.join("templates")).unwrap() {
        let path = f.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let t = std::fs::read_to_string(&path).unwrap();
        if name != "uilib.html" {
            assert!(
                !t.contains("notice flash") && !t.contains(r#"class="notice ok""#),
                "{name}: an outcome is ui::toast"
            );
        }
    }
}

/// The library's catalogue: the owner's, every component drawn with ui.css itself.
#[tokio::test]
async fn the_ui_catalogue_shows_the_library() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let page = owner_page(&s, &cookie, "/ui").await;
    assert!(page.contains("<h1>UI library</h1>"), "{page}");
    assert!(page.contains(r#"<button type="button" class="btn danger-solid">Delete</button>"#), "{page}");
    assert!(page.contains(r#"class="ibtn busy" disabled"#), "{page}");
    assert!(page.contains(r#"<symbol id="i-close" viewBox="0 0 24 24">"#), "the sprite: {page}");
    assert!(page.contains(r#"<input value="vinculum!" aria-invalid="true""#), "{page}");
    assert!(page.contains(r#"<span class="numf"><input id="ui-a" class="num" name="jobs" type="number" min="1" max="8" step="1" value="3">"#), "{page}");
    assert!(page.contains(r#"<span class="numf"><input id="ui-b" class="num" name="max" type="number" min="1" max="8" step="1" value="8">"#), "{page}");
    assert!(page.contains(r#"title="close">"#) && page.contains(r#"title="alert">"#), "every icon: {page}");
    // Everything the pages are built from since part 6: cards, navigation, the dialog, tables and
    // rows, messages and numbers, icon tiles (T-119).
    assert!(
        page.contains("<b>Toast</b>ui::toast") && page.contains(r#"<div class="toast bad" role="status">"#),
        "{page}"
    );
    for id in ["ui-card", "ui-nav", "ui-table", "ui-msg"] {
        assert!(page.contains(&format!(r#"id="{id}""#)), "{id}: {page}");
    }
    assert!(page.contains(r#"<div class="ui-cols level ui-wide">"#), "columns that end level: {page}");
    assert!(
        page.contains(r#"<div class="dlg sm ui-dlg" role="presentation">"#)
            && page.contains(r#"<p class="notice bad">"#),
        "{page}"
    );
    // Works, the split button, a form from a button, a group that folds (M16.2).
    assert!(
        page.contains(r#"class="btn sm ok""#)
            && page.contains(r#"<div class="btn-split">"#)
            && page.contains(r#"class="dd-menu form""#)
            && page.contains(r#"<details class="fold" open>"#),
        "{page}"
    );
    // The owner's words, and a menu's group head (M16.1).
    assert!(
        page.contains(r#"<blockquote class="quote sm">"#) && page.contains(r#"<p class="dd-group label">"#),
        "{page}"
    );
    // Link chips and the pager (T-210).
    assert!(page.contains(r##"<a class="chip link" href="#ui-chip">"##), "{page}");
    assert!(
        page.contains(r#"<nav class="pager links" aria-label="Pages of the example"><span class="sub pager-range">1–20 of 214</span><span class="sub mono">page 1 of 11</span><span class="ibtn off" aria-hidden="true">"#)
            && page.contains(r##"<a class="ibtn" href="/ui?page=2#ui-table" title="Older jobs" aria-label="Older jobs">"##),
        "{page}"
    );
    let res = s.http.get(s.url("/ui")).send().await.unwrap();
    assert_ne!(res.status(), reqwest::StatusCode::OK, "not without signing in");
}

#[test]
fn only_the_picked_option_is_filled() {
    // The owner, 2026-12-13: the recommended option looked picked, filled like the picked one; it
    // keeps only its chip.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for f in ["static/ui.css", "static/app.css"] {
        let css = std::fs::read_to_string(root.join(f)).unwrap();
        assert!(!css.contains(".choice.rec"), "{f} styles the recommended option");
    }
}

/// A long name without spaces (a test's, a path) breaks inside its card, on every page: the rule is
/// the page's own, so nothing has to remember it (the owner, 2026-12-22, task cards on the board).
#[test]
fn long_words_break_on_every_page() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let ui = std::fs::read_to_string(root.join("static/ui.css")).unwrap();
    let body = ui.split("\nbody {").nth(1).and_then(|b| b.split('}').next()).expect("ui.css styles the body");
    assert!(body.contains("overflow-wrap: break-word;"), "{body}");
}
