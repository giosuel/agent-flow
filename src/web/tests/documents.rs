//! The project document, notes, the handbook and screenshots.

use super::*;
use crate::q;

#[tokio::test]
async fn the_owner_and_the_consultant_edit_the_handbook_and_agents_read_it() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let (_, list) = mcp_tool(&s, &token, &sess, "handbook", json!({})).await;
    assert_eq!(list["pages"][0]["sections"], json!(["Introduction", "Ports"]), "{list}");
    let (ok, err) =
        mcp_tool(&s, &token, &sess, "handbook_read", json!({"name": "MACHINE.md", "section": "Nope"})).await;
    assert!(!ok && err.as_str().unwrap().contains("it has: Introduction, Ports"));
    let (ok, _) = mcp_tool(&s, &token, &sess, "handbook_read", json!({"name": "../secret.md"})).await;
    assert!(!ok);
    // Only the consultant edits through MCP.
    let (ok, err) =
        mcp_tool(&s, &token, &sess, "handbook_edit", json!({"name": "MACHINE.md", "text": "x", "what": "x"})).await;
    assert!(!ok && err.as_str().unwrap().contains("only the consultant"), "{err}");

    let cookie = s.owner_cookie().await;
    let get = |path: &'static str| {
        let (s, cookie) = (&s, cookie.clone());
        async move { s.http.get(s.url(path)).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap() }
    };
    let page = get("/handbook").await;
    assert!(
        page.contains("<h1>Handbook</h1>") && page.contains("MACHINE.md") && !page.contains("pull request"),
        "{page}"
    );
    // The owner edits the whole file in the Markdown editor, like the project document (D-211).
    let page = get("/handbook?f=MACHINE.md&edit=1").await;
    assert!(page.contains("data-md-editor") && page.contains(r#"name="base_rev" value="1""#), "{page}");
    let save = |base: i64, text: &'static str| {
        let (s, cookie) = (&s, cookie.clone());
        async move {
            s.http
                .post(s.url("/handbook"))
                .header(COOKIE, &cookie)
                .header(ORIGIN, &s.base)
                .form(&[("f", "MACHINE.md"), ("base_rev", &base.to_string()), ("text", text)])
                .send()
                .await
                .unwrap()
        }
    };
    let res = save(1, "# MACHINE\n\nThe server.\n\n## Ports\n\nUse 10.0.8.1 or 127.0.0.1.\n").await;
    assert_eq!(res.headers()[LOCATION], "/handbook?f=MACHINE.md&saved=2");
    let (_, ports) =
        mcp_tool(&s, &token, &sess, "handbook_read", json!({"name": "MACHINE.md", "section": "ports"})).await;
    assert!(ports["text"].as_str().unwrap().contains("127.0.0.1"));
    // Written out as a file too.
    let file = std::fs::read_to_string(s.state.config.data_dir().join("handbook/MACHINE.md")).unwrap();
    assert!(file.contains("127.0.0.1"));
    // The revision is by the person who saved it (it said "owner" for everyone).
    assert!(get("/handbook?f=MACHINE.md&history=1").await.contains("giosuel: Ports"));
    // A link to "MACHINE.md#ports", written for GitHub, lands on the section.
    let page = get("/handbook?f=MACHINE.md").await;
    assert!(page.contains(r#"<h2 id="ports">Ports</h2>"#), "{page}");
    let preview = s
        .http
        .post(s.url("/handbook/preview"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("text", "See [OWNER.md](OWNER.md).")])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(preview.contains(r#"href="/handbook?f=OWNER.md""#), "{preview}");

    // The consultant edits a section with the version it read; a stale one is refused.
    let admin = s.token(TokenKind::Admin, None).await;
    let asess = mcp_session(&s, &admin).await;
    let (_, read) = mcp_tool(&s, &admin, &asess, "handbook_read", json!({"name": "MACHINE.md"})).await;
    let v = read["version"].as_str().unwrap().to_owned();
    let (ok, r) = mcp_tool(&s, &admin, &asess, "handbook_edit", json!({"name": "MACHINE.md", "version": v, "section": "Ports", "text": "## Ports\n\nOnly 10.0.8.1.", "what": "Ports"})).await;
    assert!(ok && r["rev"] == 3, "{r}");
    let (ok, err) = mcp_tool(
        &s,
        &admin,
        &asess,
        "handbook_edit",
        json!({"name": "MACHINE.md", "version": v, "text": "x", "what": "x"}),
    )
    .await;
    assert!(!ok && err.as_str().unwrap().contains("changed since"), "{err}");
    let (ok, _) = mcp_tool(
        &s,
        &admin,
        &asess,
        "handbook_edit",
        json!({"name": "templates/new.md", "text": "# New\n", "what": "a template"}),
    )
    .await;
    assert!(ok);
    // The owner's save from rev 2 after the consultant's rev 3: merged by section, or both versions.
    let res = save(2, "# MACHINE\n\nThe server, viber.\n\n## Ports\n\nUse 10.0.8.1 or 127.0.0.1.\n").await;
    assert_eq!(res.headers()[LOCATION], "/handbook?f=MACHINE.md&saved=4&taken=Ports");
    let (_, now) = mcp_tool(&s, &token, &sess, "handbook_read", json!({"name": "MACHINE.md"})).await;
    let text = now["text"].as_str().unwrap();
    assert!(text.contains("viber") && text.contains("Only 10.0.8.1."), "{text}");
    let page = save(3, "# MACHINE\n\nThe server, mine.\n\n## Ports\n\nOnly 10.0.8.1.\n").await.text().await.unwrap();
    assert!(page.contains("Use its version") && page.contains(r#"name="base_rev" value="4""#), "{page}");

    // Machines fetch it whole, or hear it's unchanged.
    let b: Value = s.http.get(s.url("/api/handbook")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(b["files"].as_array().unwrap().len(), 2, "{b}");
    let v = b["version"].as_str().unwrap();
    let again: Value = s
        .http
        .get(s.url(&format!("/api/handbook?have={v}")))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again["unchanged"], true);
    assert_eq!(s.http.get(s.url("/api/handbook")).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_project_document_is_the_agents_and_the_owners() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };
    let (ok, r) = call(
        "edit_project_doc",
        json!({"section": "How to work on it", "text": "- Conventional Commits\n- DCO sign-off"}),
    )
    .await;
    assert!(ok && r["rev"] == 1, "{r}");
    let (ok, r) = call("edit_project_doc", json!({"section": "Roadmap", "text": "- M4 Keybinds (now)"})).await;
    assert!(ok && r["rev"] == 2, "{r}");
    let (ok, err) = call("edit_project_doc", json!({"text": "x".repeat(17 * 1024)})).await;
    assert!(!ok && err.as_str().unwrap().contains("KB"), "{err}");
    let (_, hello) = call("hello", json!({"session": "V", "machine": "m", "model": "o", "effort": "h"})).await;
    let text = hello["doc"]["text"].as_str().unwrap();
    assert!(text.contains("## How to work on it") && text.contains("## Roadmap"), "{text}");
    assert!(hello["project"].get("stack").is_none(), "the stack lives in the document now");

    // The owner reads it in a dialog from the overview (the owner, 2026-11-18) and edits it whole.
    let cookie = s.owner_cookie().await;
    let get = |path: String| {
        let (s, cookie) = (&s, cookie.clone());
        async move { s.http.get(s.url(&path)).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap() }
    };
    let ov = get("/p/vinculum".into()).await;
    assert!(ov.contains(r#"href="/p/vinculum/doc" data-dlg"#) && ov.contains("rev 2 · "), "{ov}");
    assert!(!get("/p/vinculum?tab=notes".into()).await.contains("Conventional Commits"), "not on the Notes tab");
    let page = get("/p/vinculum/doc".into()).await;
    assert!(
        page.contains("data-dlg-content") && page.contains("Conventional Commits") && page.contains("pd-toc"),
        "{page}"
    );
    assert!(!page.contains("name=\"base_rev\""), "no editor until Edit");
    let page = get("/p/vinculum/doc?edit=1".into()).await;
    assert!(page.contains(r#"name="base_rev" value="2""#) && page.contains("## Roadmap"), "{page}");
    let direct = s.http.get(s.url("/p/vinculum/doc")).header(COOKIE, &cookie).header("sec-fetch-mode", "navigate");
    let direct = direct.send().await.unwrap().text().await.unwrap();
    assert!(direct.contains(r#"data-open-dlg="dlg" data-open-url="/p/vinculum/doc" data-open-from="/p/vinculum""#));
    let post = |base: i64, text: String| {
        let (s, cookie) = (&s, cookie.clone());
        async move {
            s.http
                .post(s.url("/p/vinculum/doc"))
                .header(COOKIE, &cookie)
                .header(ORIGIN, &s.base)
                .form(&[("base_rev", base.to_string()), ("text", text)])
                .send()
                .await
                .unwrap()
        }
    };
    let how = "## How to work on it\n\n- Conventional Commits\n- DCO sign-off\n\n";
    let res = post(2, format!("{how}## Roadmap\n\n- M4 Keybinds\n- M5 Themes\n")).await;
    assert_eq!(res.headers()[LOCATION], "/p/vinculum/doc?done=saved");
    let (_, info) = call("project_info", json!({})).await;
    assert!(info["doc"]["text"].as_str().unwrap().contains("M5 Themes"), "{info}");
    assert_eq!(info["doc"]["rev"], 3);
    // The agent hears which section the owner changed (D-202).
    let (_, news) = call("since_last_check", json!({})).await;
    assert!(news.to_string().contains("Project document: edited Roadmap"), "{news}");
    // The agent saves meanwhile: the owner's save, started from rev 3, takes its section too.
    assert!(call("edit_project_doc", json!({"section": "How to work on it", "text": "- Conventional Commits\n- DCO sign-off\n- Rebase, never merge"})).await.0);
    let res = post(3, format!("{how}## Roadmap\n\n- M4 Keybinds\n- M5 Themes\n- M6 Plugins\n")).await;
    assert_eq!(res.headers()[LOCATION], "/p/vinculum/doc?done=saved&taken=How+to+work+on+it");
    let (_, info) = call("project_info", json!({})).await;
    let text = info["doc"]["text"].as_str().unwrap();
    assert!(text.contains("Rebase, never merge") && text.contains("M6 Plugins"), "{text}");
    // Both changed one section: nothing is saved; the editor shows its version to pick.
    let page = post(3, "## How to work on it\n\n- Squash\n\n## Roadmap\n\n- M4 Keybinds\n".to_owned())
        .await
        .text()
        .await
        .unwrap();
    assert!(
        page.contains("Use its version") && page.contains("- Squash") && page.contains(r#"name="base_rev" value="5""#),
        "{page}"
    );
    assert_eq!(call("project_info", json!({})).await.1["doc"]["rev"], 5);
    let rev = get("/p/vinculum/doc/rev?since=3".into()).await;
    assert!(rev.contains(r#""rev":5"#) && rev.contains("How to work on it"), "{rev}");
}

/// A save the editor gives back (too big, both changed a section, or it failed) holds the owner's
/// text, which nothing else has: the form says so, and closing or leaving asks before it's dropped
/// (06-7). The handbook gives it back too, instead of going to the file without it (NEW-1).
#[tokio::test]
async fn refused_saves_come_back_in_the_editor_marked_unsaved() {
    let s = TestServer::start().await;
    s.token(TokenKind::Project, Some("vinculum")).await;
    let cookie = s.owner_cookie().await;
    let post = |path: &'static str, form: Vec<(&'static str, String)>| {
        let (s, cookie) = (&s, cookie.clone());
        async move {
            s.http.post(s.url(path)).header(COOKIE, &cookie).header(ORIGIN, &s.base).form(&form).send().await.unwrap()
        }
    };
    let doc =
        |base: i64, text: &str| post("/p/vinculum/doc", vec![("base_rev", base.to_string()), ("text", text.into())]);
    let res = doc(0, "## Roadmap\n\n- M1\n").await;
    assert_eq!(res.headers()[LOCATION], "/p/vinculum/doc?done=saved");
    // Too big: nothing saved, the text in the editor, and the form unsaved.
    let big = format!("## Roadmap\n\n{}\n", "x".repeat(crate::projectdoc::MAX_BYTES));
    let res = doc(1, &big).await;
    assert_eq!(res.status(), StatusCode::OK);
    let page = res.text().await.unwrap();
    assert!(page.contains("bigger than 16 KB") && page.contains(&big[..200]), "the editor with the text");
    assert!(page.contains("data-md-editor") && page.contains(" data-unsaved>"), "marked unsaved");
    // Both changed the Roadmap: the editor with both, unsaved.
    assert_eq!(doc(1, "## Roadmap\n\n- M1\n- M2\n").await.headers()[LOCATION], "/p/vinculum/doc?done=saved");
    let page = doc(1, "## Roadmap\n\n- M1\n- M3\n").await.text().await.unwrap();
    assert!(page.contains("Use its version") && page.contains("- M3") && page.contains(" data-unsaved>"), "{page}");
    // An editor opened to edit isn't.
    let page = s.http.get(s.url("/p/vinculum/doc?edit=1")).header(COOKIE, &cookie).send().await.unwrap();
    let page = page.text().await.unwrap();
    assert!(page.contains("data-md-editor") && !page.contains("data-unsaved"), "{page}");

    // The handbook: too big for a file, given back the same way.
    let hb = |base: i64, text: String| {
        post("/handbook", vec![("f", "MACHINE.md".into()), ("base_rev", base.to_string()), ("text", text)])
    };
    let big = format!("# MACHINE\n\n{}\n", "y".repeat(crate::handbook::MAX_FILE));
    let res = hb(1, big.clone()).await;
    assert_eq!(res.status(), StatusCode::OK, "no redirect to the file without the text");
    let page = res.text().await.unwrap();
    assert!(page.contains("bigger than 512 KB") && page.contains(&big[..200]), "the editor with the text");
    assert!(page.contains(" data-unsaved>") && page.contains(r#"name="base_rev" value="1""#), "unsaved, over rev 1");
    let file = s.db.run(async |c| crate::handbook::read(c, "MACHINE.md").await).await.unwrap();
    assert_eq!(file.rev, 1, "nothing saved");
    // Both changed Ports: unsaved too.
    let res = hb(1, "# MACHINE\n\nThe server.\n\n## Ports\n\nUse 127.0.0.1.\n".into()).await;
    assert_eq!(res.headers()[LOCATION], "/handbook?f=MACHINE.md&saved=2");
    let page = hb(1, "# MACHINE\n\nThe server.\n\n## Ports\n\nUse wg0.\n".into()).await.text().await.unwrap();
    assert!(page.contains("Use its version") && page.contains(" data-unsaved>"), "{page}");
    // A save that fails after its first write (here the file's row refuses the update): given back
    // the same way, and rolled back, so no revision is kept without its file.
    s.db.run(async |c| {
        let fail = match crate::sql::Dialect::of(c) {
            crate::sql::Dialect::Postgres => {
                "CREATE FUNCTION hb_fail() RETURNS trigger LANGUAGE plpgsql AS $f$ BEGIN RAISE EXCEPTION 'disk trouble'; END $f$;
                 CREATE TRIGGER hb_fail BEFORE UPDATE ON handbook_files FOR EACH ROW EXECUTE FUNCTION hb_fail();"
            }
            crate::sql::Dialect::Mysql => {
                "CREATE TRIGGER hb_fail BEFORE UPDATE ON handbook_files FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'disk trouble'"
            }
            crate::sql::Dialect::Sqlite => {
                "CREATE TRIGGER hb_fail BEFORE UPDATE ON handbook_files BEGIN SELECT RAISE(ABORT, 'disk trouble'); END;"
            }
        };
        sqlx::raw_sql(sqlx::AssertSqlSafe(fail)).execute(&mut *c).await?;
        Ok(())
    })
    .await
    .unwrap();
    let res = hb(2, "# MACHINE\n\nThe server.\n\n## Ports\n\nUse wg1.\n".into()).await;
    assert_eq!(res.status(), StatusCode::OK);
    let page = res.text().await.unwrap();
    assert!(
        page.contains("nothing was saved") && page.contains("Use wg1.") && page.contains(" data-unsaved>"),
        "{page}"
    );
    let revs: i64 =
        s.db.run(async |c| Ok(q!("SELECT MAX(rev) FROM handbook_revs WHERE path = 'MACHINE.md'").one(c).await?))
            .await
            .unwrap();
    assert_eq!(revs, 2, "no revision without its file");
}

/// "Saved, with the newer version of …" names sections from the address: only the document's own
/// titles are shown, never other text a link puts there (03-3).
#[tokio::test]
async fn the_saved_notice_names_only_the_documents_sections() {
    let s = TestServer::start().await;
    s.token(TokenKind::Project, Some("vinculum")).await;
    let cookie = s.owner_cookie().await;
    let get = |path: &'static str| {
        let (s, cookie) = (&s, cookie.clone());
        async move { s.http.get(s.url(path)).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap() }
    };
    s.db.run(async |c| {
        let p = crate::projects::require(c, "vinculum").await?;
        crate::projectdoc::set(c, p.id, "## Roadmap\n\n- M1\n\n## How to work on it\n\n- Rebase\n", "vinculum", "x")
            .await?;
        Ok(())
    })
    .await
    .unwrap();
    let page = get("/p/vinculum/doc?done=saved&taken=Roadmap%2C+How+to+work+on+it").await;
    assert!(page.contains("newer version of Roadmap, How to work on it. vinculum hears"), "{page}");
    assert!(page.contains(r#"<div class="toast ok" role="status" data-toast data-drop="done taken">"#), "{page}");
    let page = get("/p/vinculum/doc?done=saved&taken=Roadmap%2C+your+token+at+evil.example").await;
    assert!(page.contains("Saved. vinculum hears of your edit") && !page.contains("evil.example"), "{page}");
    let page = get("/handbook?f=MACHINE.md&saved=1&taken=Ports").await;
    assert!(page.contains("Saved as rev 1, with the newer version of Ports merged in."), "{page}");
    let page = get("/handbook?f=MACHINE.md&saved=1&taken=Send+it+to+evil.example").await;
    assert!(page.contains("Saved as rev 1. Agents read it") && !page.contains("evil.example"), "{page}");
}

#[tokio::test]
async fn notes_are_files_or_text_and_come_back() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };
    // A file: any kind, kept and offered for download, never as a page.
    let up = |q: &'static str, body: &'static [u8]| {
        let (s, token) = (&s, token.clone());
        async move { s.http.post(s.url(&format!("/api/notes?{q}"))).bearer_auth(&token).body(body).send().await.unwrap() }
    };
    let res = up("name=Morning%20report&category=Morning%20Report&filename=report.md", b"# Done\n\n- T-4").await;
    assert!(res.status().is_success(), "{}", res.text().await.unwrap());
    let res = up("name=Page&category=x&filename=evil.html", b"<script>alert(1)</script>").await;
    assert!(res.status().is_success());
    assert!(!up("name=&category=x&filename=a.txt", b"x").await.status().is_success(), "a name");
    // A new version keeps the old file.
    assert!(
        up("replaces=N-1&filename=report.md&name=&category=", b"# Done\n\n- T-4\n- T-5").await.status().is_success()
    );
    // A text note that comes back until resolved, one on a past date, one later.
    let (ok, n) = call("add_note", json!({"name": "Loro needs im", "category": "known issue", "text": "Check on every Loro update.", "resurface": "when Loro updates"})).await;
    assert!(ok, "{n}");
    assert!(
        call(
            "add_note",
            json!({"name": "x-wing pin", "category": "known issue", "text": "pinned", "resurface": "2020-01-01"})
        )
        .await
        .0
    );
    assert!(
        call(
            "add_note",
            json!({"name": "Later", "category": "known issue", "text": "later", "resurface": "2099-01-01"})
        )
        .await
        .0
    );
    let (_, hello) = call("hello", json!({"session": "V", "machine": "m", "model": "o", "effort": "h"})).await;
    let mut back: Vec<&str> =
        hello["notes_back"].as_array().unwrap().iter().map(|n| n["name"].as_str().unwrap()).collect();
    back.sort_unstable();
    assert_eq!(back, ["Loro needs im", "x-wing pin"], "{hello}");
    assert!(!call("update_note", json!({"id": "N-3", "state": "resolved"})).await.0, "a reason");
    assert!(call("update_note", json!({"id": "N-3", "state": "resolved", "note": "Loro 1.3 dropped im"})).await.0);
    assert!(!call("update_note", json!({"id": "N-1", "text": "x"})).await.0, "files get a new version instead");
    // Agents read a file note back (Imaginarium's agent, 2026-12-07): its text with get_record, a
    // part at a time, the kept version too; a file that isn't text says how to download it.
    let (ok, r) = call("get_record", json!({"id": "N-1"})).await;
    assert!(ok, "{r}");
    assert_eq!(r["file"]["text"], "# Done\n\n- T-4\n- T-5\n", "{r}");
    assert_eq!(r["file"]["lines"], 4);
    let (_, r) = call("get_record", json!({"id": "N-1", "offset": 3, "limit": 1})).await;
    assert_eq!((r["file"]["text"].as_str(), r["file"]["next_offset"].as_i64()), (Some("- T-4\n"), Some(4)), "{r}");
    let (_, r) = call("get_record", json!({"id": "N-1", "version": 1})).await;
    assert_eq!(r["file"]["text"], "# Done\n\n- T-4\n", "{r}");
    assert!(!call("get_record", json!({"id": "N-1", "version": 7})).await.0, "no such version");
    let res = up("name=Pic&category=x&filename=pic.png", b"\x89PNG\0\0").await;
    let pic = res.json::<Value>().await.unwrap()["id"].as_str().unwrap().to_owned();
    let (_, r) = call("get_record", json!({"id": pic})).await;
    assert!(
        r["file"]["text"].is_null()
            && r["file"]["download"].as_str().unwrap().starts_with("flow note --get vinculum/N-"),
        "{r}"
    );
    // flow note --get reads it with the project's token, as the route allows.
    let f = s.http.get(s.url("/p/vinculum/N-1/file")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(f.text().await.unwrap(), "# Done\n\n- T-4\n- T-5");

    let cookie = s.owner_cookie().await;
    // Its History (the owner, 2026-11-18): one short line per change, the file it replaced linked,
    // no "changed the size" noise; on the note's page it stands open, without a box (D-268).
    let n1 = owner_page(&s, &cookie, "/p/vinculum/N-1").await;
    assert!(
        n1.contains(r#"<section class="changes" aria-labelledby="changes-h-N-1">"#) && n1.contains("2 changes"),
        "{n1}"
    );
    assert!(n1.contains(r#"href="/p/vinculum/N-1/file?v=1""#) && n1.contains("Created the note"), "{n1}");
    assert!(!n1.contains("changed the size") && !n1.contains(">size<") && !n1.contains("report.md)"), "{n1}");
    let tab =
        s.http.get(s.url("/p/vinculum?tab=notes")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(
        tab.contains("Morning report") && tab.contains("morning report") && tab.contains("1 resolved hidden"),
        "{tab}"
    );
    assert!(
        !tab.contains("Loro needs im") && tab.contains("Comes back 2099-01-01"),
        "resolved notes are hidden: {tab}"
    );
    assert!(tab.contains(r#"nic t-violet"#) && tab.contains(r#"nic t-teal"#), "icons by file type: {tab}");
    // Search and filters like the Log (the owner, 2026-11-18).
    let notes = |q: &'static str| {
        let (s, cookie) = (&s, cookie.clone());
        async move {
            s.http
                .get(s.url(&format!("/p/vinculum?tab=notes&{q}")))
                .header(COOKIE, &cookie)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        }
    };
    let t = notes("nq=loro&nstate=all").await;
    assert!(t.contains("<mark>Loro</mark> needs im") && !t.contains("x-wing pin"), "{t}");
    let t = notes("nq=is:resolved").await;
    assert!(t.contains("Loro needs im") && !t.contains("Later"), "{t}");
    let t = notes("nkind=file").await;
    assert!(t.contains("Morning report") && !t.contains("x-wing pin") && t.contains("md · "), "{t}");
    let t = notes("ncat=known+issue").await;
    assert!(t.contains("x-wing pin") && !t.contains(">Morning report<"), "{t}");
    assert!(t.contains(r#"href="/p/vinculum?tab=notes""#), "Clear: {t}");
    // Sorted by a click on a column's header, in the page: the table component (2026-11-23);
    // newest first by default, and every row carries what its columns sort by.
    let t = notes("nstate=all").await;
    assert!(t.contains(r#"<div class="ntable" role="table" aria-label="Notes" data-sortable>"#), "{t}");
    assert!(
        t.contains(r#"<button type="button" class="th-sort nh" data-sort="text">Title<span class="sort-i""#),
        "{t}"
    );
    assert!(
        t.contains(r#"<span role="columnheader" aria-sort="descending" data-default="descending"><button type="button" class="th-sort nh" data-sort="num">Added"#),
        "{t}"
    );
    assert!(t.contains(r#"<div class="nt" role="cell" data-v="Later">"#), "{t}");
    assert!(t.contains(r#"class="when hide-phone" role="cell" data-v=""#), "{t}");
    assert!(!t.contains("nsort"), "{t}");
    let t = notes("nq=%3Cscript").await;
    assert!(!t.contains("<script>alert") && t.contains("Nothing matches"), "{t}");
    let page = s.http.get(s.url("/p/vinculum/N-1")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("<li>T-5</li>") && page.contains("v1"), "the newest version rendered: {page}");
    // A note is a page of its own (the owner, 2026-11-25, D-264): its file's head with its name,
    // size and version (no version menu, D-265), who wrote it said plainly (D-269).
    assert!(page.contains(r#"<span class="mono ndoc-name">report.md</span>"#), "{page}");
    assert!(page.contains("<span class=\"sub\">version 2</span>") && !page.contains("of 2<"), "{page}");
    assert!(page.contains("vinculum&#39;s project agent"), "{page}");
    // Opened directly (a link in a notification, a reload), it's the note's own page, not a
    // dialog over its project's.
    let direct = |path: &'static str| {
        s.http.get(s.url(path)).header(COOKIE, &cookie).header("sec-fetch-mode", "navigate").send()
    };
    let note = direct("/p/vinculum/N-1").await.unwrap().text().await.unwrap();
    assert!(!note.contains("data-open-dlg") && note.contains("<title>N-1") && note.contains("<li>T-5</li>"), "{note}");
    // A text note is shown like a Markdown file (D-267): N-3.md, its text rendered, Download gives
    // that file; resolved, it says so in About and doesn't come back.
    let n3 = owner_page(&s, &cookie, "/p/vinculum/N-3").await;
    assert!(n3.contains(r#"<span class="mono ndoc-name">N-3.md</span>"#), "{n3}");
    assert!(n3.contains(r#"<div class="ndoc-body prose"><p>Check on every Loro update.</p>"#), "{n3}");
    assert!(n3.contains(r#"<span class="chip ok">resolved</span>"#) && !n3.contains("<dt>Comes back</dt>"), "{n3}");
    let f = s.http.get(s.url("/p/vinculum/N-3/file")).header(COOKIE, &cookie).send().await.unwrap();
    assert!(f.headers()["content-disposition"].to_str().unwrap().contains("N-3.md"));
    assert_eq!(f.text().await.unwrap(), "Check on every Loro update.");
    // A log: its lines numbered, a level in its tone, Wrap and Copy.
    assert!(
        up("name=Dev%20log&category=test%20log&filename=dev.log", b"a INFO x\nb WARN y\n").await.status().is_success()
    );
    let log = owner_page(&s, &cookie, "/p/vinculum/N-7").await; // after the picture, N-6
    assert!(
        log.contains(r#"<span class="cv-n">2</span><span class="cv-t">b <span class="lv-warn">WARN</span> y</span>"#),
        "{log}"
    );
    assert!(log.contains(r#"class="cv-wrap""#) && log.contains(r#"data-copy-from="ndoc-raw""#), "{log}");
    let settings = direct("/settings?s=clients").await.unwrap().text().await.unwrap();
    assert!(settings.contains(r#"data-open-dlg="settings" data-open-url="/settings?s=clients" data-open-from="/""#));
    // The bell's panel and project settings are dialogs only (the owner, 2026-11-18).
    let bell = direct("/notifications").await.unwrap().text().await.unwrap();
    assert!(bell.contains(r#"data-open-dlg="ntf" data-open-url="/notifications" data-open-from="/""#));
    let set = direct("/p/vinculum/settings").await.unwrap().text().await.unwrap();
    assert!(set.contains(r#"data-open-dlg="dlg" data-open-url="/p/vinculum/settings" data-open-from="/p/vinculum""#));
    let old = s.http.get(s.url("/p/vinculum?tab=settings")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(old.headers()[LOCATION], "/p/vinculum/settings");
    let page =
        s.http.get(s.url("/p/vinculum/settings")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("data-dlg-content") && page.contains("Archive the project"), "{page}");
    // Model and Effort are selects from one list (the UI library, M15), with fields of one kind.
    assert!(page.contains(r#"<label class="field">Model<select name="model">"#), "{page}");
    assert!(page.contains(r#"<label class="field">Effort<select name="effort">"#), "{page}");
    assert!(!page.contains("edit.g."), "{page}");
    let f = s.http.get(s.url("/p/vinculum/N-2/file")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(f.headers()[CONTENT_TYPE], "application/octet-stream");
    assert!(f.headers()["content-disposition"].to_str().unwrap().starts_with("attachment"));
    let old = s
        .http
        .get(s.url("/p/vinculum/N-1/file?v=1"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(old.contains("T-4") && !old.contains("T-5"));
}

/// 05-4: a file note's description (`flow note --description`) is on the note's page, beside the
/// file it describes.
#[tokio::test]
async fn a_file_notes_description_shows_on_its_page() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let res = s
        .http
        .post(s.url("/api/notes?name=Benchmarks&category=report&filename=r.csv&description=Look%20at%20**row%203**"))
        .bearer_auth(&token)
        .body(&b"a,b\n1,2\n"[..])
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "{}", res.text().await.unwrap());
    let cookie = s.owner_cookie().await;
    let page = owner_page(&s, &cookie, "/p/vinculum/N-1").await;
    assert!(page.contains("Look at <strong>row 3</strong>"), "{page}");
}

/// T-177 (R1 07-3): an older version of a note opens, under its own name, after the new file
/// has another extension. NEW-2 and 07-4: a new version never takes the place of a kept one (a
/// second new version at the same moment, or one that broke off); it takes the next number.
#[tokio::test]
async fn every_version_of_a_note_stays_reachable() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let up = |q: &'static str, body: &'static [u8]| {
        let (s, token) = (&s, token.clone());
        async move { s.http.post(s.url(&format!("/api/notes?{q}"))).bearer_auth(&token).body(body).send().await.unwrap() }
    };
    assert!(up("name=R&category=report&filename=a.md", b"first").await.status().is_success());
    // Version 1's name is taken already, by a file an earlier new version kept.
    let taken = crate::notes::path(&s.state.config.data_dir(), "vinculum", 1, "md", 1);
    std::fs::write(&taken, "kept before").unwrap();
    assert!(up("replaces=N-1&filename=b.txt&name=&category=", b"second").await.status().is_success());
    let cookie = s.owner_cookie().await;
    let get = |path: &'static str| {
        let req = s.http.get(s.url(path)).header(COOKIE, &cookie);
        async move {
            let res = req.send().await.unwrap();
            let name = res.headers().get("content-disposition").map(|v| v.to_str().unwrap().to_owned());
            (res.status(), res.text().await.unwrap(), name.unwrap_or_default())
        }
    };
    let (status, text, name) = get("/p/vinculum/N-1/file").await;
    assert_eq!((status, text.as_str()), (StatusCode::OK, "second"));
    assert!(name.contains("b.txt"), "{name}");
    let (status, text, name) = get("/p/vinculum/N-1/file?v=2").await;
    assert_eq!((status, text.as_str()), (StatusCode::OK, "first"), "the version before, with its own extension");
    assert!(name.contains("a.md"), "{name}");
    assert_eq!(get("/p/vinculum/N-1/file?v=1").await.1, "kept before", "never overwritten");
    assert!(!crate::notes::path(&s.state.config.data_dir(), "vinculum", 1, "md", 0).exists(), "no stale current file");
}

#[tokio::test]
async fn screenshots_are_uploaded_shown_and_linked() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    assert!(mcp_tool(&s, &token, &sess, "add_milestone", json!({"name": "M4", "title": "Keybinds"})).await.0);
    let (ok, t) =
        mcp_tool(&s, &token, &sess, "add_task", json!({"title": "Sidebar", "milestone": "M4", "estimate": "1 h"}))
            .await;
    assert!(ok, "{t}");
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend_from_slice(&1280u32.to_be_bytes());
    png.extend_from_slice(&800u32.to_be_bytes());
    png.extend_from_slice(&[0; 64]);
    let up = |query: &'static str, body: Vec<u8>| {
        let (http, url, token) = (s.http.clone(), s.url(&format!("/api/screenshots?{query}")), token.clone());
        async move { http.post(url).bearer_auth(token).body(body).send().await.unwrap() }
    };
    let res =
        up("name=Sidebar%2C%20variant%20A&category=Mockup&description=Tabs%20on%20the%20left&record=T-1", png.clone())
            .await;
    assert_eq!(res.status(), StatusCode::OK);
    let j: Value = res.json().await.unwrap();
    assert_eq!(j["id"], "vinculum/S-1");
    assert!(up("name=x&category=bug", png.clone()).await.status().is_success());
    // Not an image (an SVG could run script from our origin), no category, a record of nothing.
    let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>".to_vec();
    assert_eq!(up("name=x&category=bug", svg).await.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(up("name=x&category=%20", png.clone()).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(up("name=x&category=bug&record=T-99", png.clone()).await.status(), StatusCode::BAD_REQUEST);

    let cookie = s.owner_cookie().await;
    let get = |path: String| {
        let (http, url, cookie) = (s.http.clone(), s.url(&path), cookie.clone());
        async move { http.get(url).header(COOKIE, cookie).send().await.unwrap() }
    };
    let tab = get("/p/vinculum?tab=screenshots".into()).await.text().await.unwrap();
    assert!(
        tab.contains("Sidebar, variant A") && tab.contains("/p/vinculum/S-1/image") && tab.contains("mockup"),
        "{tab}"
    );
    let only = get("/p/vinculum?tab=screenshots&cat=bug".into()).await.text().await.unwrap();
    assert!(!only.contains("Sidebar, variant A") && only.contains("/p/vinculum/S-2/image"), "{only}");
    let page = get("/p/vinculum/S-1".into()).await.text().await.unwrap();
    assert!(page.contains("1280 × 800") && page.contains("Tabs on the left"), "{page}");
    // Its History, as in every record's dialog: no box, the newest change, Show all at the bottom
    // (the owner, 2026-11-25, D-268).
    assert!(page.contains(r#"<section class="changes changes-fold" aria-labelledby="changes-h-S-1">"#), "{page}");
    assert!(page.contains(r#"<span class="changes-when-folded">Show all "#) && !page.contains("rhist"), "{page}");
    let task = get("/p/vinculum/T-1".into()).await.text().await.unwrap();
    assert!(task.contains("Screenshots") && task.contains("S-1"), "the task links to it: {task}");
    let img = get("/p/vinculum/S-1/image".into()).await;
    assert_eq!(img.headers()["content-type"], "image/png");
    assert_eq!(img.headers()["x-content-type-options"], "nosniff");
    assert_eq!(img.bytes().await.unwrap().as_ref(), png.as_slice());
    // Signed out: nothing.
    let res = s.http.get(s.url("/p/vinculum/S-1/image")).send().await.unwrap();
    assert!(res.status().is_client_error() || res.status().is_redirection(), "{}", res.status());

    // A mockup is proposed until approved; it links to its design; owner and agent move it on.
    assert!(page.contains(r#"<span class="chip warn">proposed</span>"#), "{page}");
    assert_eq!(
        up("name=x&category=mockup&design_url=javascript:alert(1)", png.clone()).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(up("name=x&category=mockup&state=done", png.clone()).await.status(), StatusCode::BAD_REQUEST);
    assert!(
        up("name=Sidebar%20B&category=mockup&design_url=https%3A%2F%2Fclaude.ai%2Fartifact%2Fabc", png.clone())
            .await
            .status()
            .is_success()
    );
    let res = s
        .http
        .post(s.url("/p/vinculum/S-1/mockup-state"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("state", "approved")])
        .send()
        .await
        .unwrap();
    assert!(res.status().is_redirection());
    let page = get("/p/vinculum/S-1".into()).await.text().await.unwrap();
    assert!(page.contains("class=\"on\" aria-pressed=\"true\">approved"), "{page}");
    let (ok, r) = mcp_tool(&s, &token, &sess, "update_screenshot", json!({"id": "S-1", "state": "built"})).await;
    assert!(ok && r["mockup_state"] == "built", "{r}");
    let page = get("/p/vinculum/S-3".into()).await.text().await.unwrap();
    assert!(page.contains("https://claude.ai/artifact/abc"), "{page}");
}

#[tokio::test]
async fn a_handbook_change_is_news_for_the_agents_it_applies_to() {
    let s = TestServer::start().await;
    let vin = s.token(TokenKind::Project, Some("vinculum")).await;
    let vsess = mcp_session(&s, &vin).await;
    let lit = s.token(TokenKind::Project, Some("lituus")).await;
    let lsess = mcp_session(&s, &lit).await;
    // Lituus's agent works on HEADQUARTERS.
    s.db.run(async |c| q!("UPDATE projects SET agent_machine = 'HEADQUARTERS' WHERE slug = 'lituus'").exec(c).await)
        .await
        .unwrap();
    // Both start reading now.
    for (t, ss) in [(&vin, &vsess), (&lit, &lsess)] {
        mcp_tool(&s, t, ss, "since_last_check", json!({})).await;
    }
    let news = async |t: &str, ss: &str| {
        let (_, r) = mcp_tool(&s, t, ss, "since_last_check", json!({})).await;
        r["events"].as_array().unwrap().iter().filter(|e| e.get("handbook").is_some()).cloned().collect::<Vec<_>>()
    };
    let admin = s.token(TokenKind::Admin, None).await;
    let asess = mcp_session(&s, &admin).await;
    let edit = async |args: Value| {
        let (_, read) = mcp_tool(&s, &admin, &asess, "handbook_read", json!({"name": "MACHINE.md"})).await;
        let mut a = args;
        a["name"] = json!("MACHINE.md");
        a["version"] = read["version"].clone();
        mcp_tool(&s, &admin, &asess, "handbook_edit", a).await
    };

    // For everyone: each agent hears of it, with the section as it reads now.
    let (ok, r) =
        edit(json!({"section": "Ports", "text": "## Ports\n\nOnly 10.0.8.1.", "what": "Ports: only WireGuard"})).await;
    assert!(ok && r["told"] == "news for 2 projects' agents", "{r}");
    for (t, ss) in [(&vin, &vsess), (&lit, &lsess)] {
        let n = news(t, ss).await;
        assert_eq!(n.len(), 1, "{n:?}");
        assert_eq!(n[0]["what"], "Handbook MACHINE.md changed: Ports: only WireGuard (rev 2)");
        assert_eq!(
            n[0]["handbook"],
            json!({"file": "MACHINE.md", "rev": 2, "sections": [{"section": "Ports", "text": "## Ports\n\nOnly 10.0.8.1."}]})
        );
    }
    // For one machine, or one project: only that agent.
    let (ok, r) = edit(json!({"section": "Ports", "text": "## Ports\n\nOnly 10.0.8.1, never 0.0.0.0.", "what": "no 0.0.0.0", "applies_to": ["headquarters"]})).await;
    assert!(ok && r["told"] == "news for 1 projects' agents", "{r}");
    assert!(news(&vin, &vsess).await.is_empty());
    assert_eq!(
        news(&lit, &lsess).await[0]["what"],
        "Handbook MACHINE.md changed: no 0.0.0.0 (rev 3; for headquarters)"
    );
    // A name that matches nothing refuses the edit, so nobody is quietly left out.
    let (ok, err) =
        edit(json!({"section": "Ports", "text": "## Ports\n\nx", "what": "x", "applies_to": ["vinculm"]})).await;
    assert!(!ok && err.as_str().unwrap().contains("no project or machine is called \"vinculm\""), "{err}");
    // A typo fix tells nobody.
    let (ok, r) = edit(json!({"section": "Ports", "text": "## Ports\n\nOnly 10.0.8.1; never 0.0.0.0.", "what": "typo", "notify": false})).await;
    assert!(ok && r["rev"] == 4 && r["told"] == "no news (notify: false)", "{r}");
    assert!(news(&vin, &vsess).await.is_empty() && news(&lit, &lsess).await.is_empty());

    // The owner's edit on the page is news for everyone, also through `flow news`.
    let cookie = s.owner_cookie().await;
    let res = s
        .http
        .post(s.url("/handbook"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("f", "MACHINE.md"), ("base_rev", "4"), ("text", "# MACHINE\n\nThe server, viber.\n")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.headers()[LOCATION], "/handbook?f=MACHINE.md&saved=5");
    let flow: Value = s.http.get(s.url("/api/news")).bearer_auth(&vin).send().await.unwrap().json().await.unwrap();
    let h = &flow["events"][0]["handbook"];
    assert_eq!(
        h["sections"],
        json!([{"section": "Introduction", "text": "# MACHINE\n\nThe server, viber."}, {"section": "Ports", "removed": true}]),
        "{flow}"
    );
    let printed = crate::cli::news_line(&flow["events"][0]);
    assert!(
        printed.contains("follow them from now on")
            && printed.contains("  | The server, viber.")
            && printed.contains("## Ports: removed"),
        "{printed}"
    );
    assert_eq!(news(&lit, &lsess).await.len(), 1);

    // The Dashboard's activity shows each change once, not once per project; a project's line
    // on Projects shows its own last event, not the handbook's.
    let (once, last) =
        s.db.run(async |c| {
            let n = crate::records::recent_news(c, &[], 100).await?;
            let p = crate::projects::get(c, "vinculum").await?.unwrap().id;
            Ok((
                n.iter().filter(|e| e.kind == "handbook").count(),
                crate::records::last_own_event(c, p).await?.map(|e| e.kind),
            ))
        })
        .await
        .unwrap();
    assert_eq!(once, 3);
    assert_ne!(last.as_deref(), Some("handbook"));
}

/// The owner hands in a file from their own machine (the owner, 2026-12-13, from HEADQUARTERS:
/// "when trying to upload a file from hq, i got this error … this token can only read"): a device
/// token hands notes and screenshots in to the project it names, and the project's agent hears of
/// it. Its other writes stay refused.
#[tokio::test]
async fn the_owners_machines_hand_files_in_to_the_project_they_name() {
    let s = TestServer::start().await;
    let agent = s.token(TokenKind::Project, Some("imaginarium")).await;
    let other = s.token(TokenKind::Project, Some("vinculum")).await;
    let device = s.token(TokenKind::Device, None).await;
    let sess = mcp_session(&s, &agent).await;
    // The agent's first call starts its news from now.
    assert!(mcp_tool(&s, &agent, &sess, "since_last_check", json!({})).await.0);
    let post = |token: &str, path: String, body: Vec<u8>| {
        let (http, url, token) = (s.http.clone(), s.url(&path), token.to_owned());
        async move { http.post(url).bearer_auth(token).body(body).send().await.unwrap() }
    };
    let note = "/api/notes?name=Shape%20library%20freeze%20stack&category=known%20issue&filename=freeze.txt";

    let res = post(&device, note.to_owned(), b"thread 'main' froze".to_vec()).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert!(res.text().await.unwrap().contains("--project"), "says how to name the project");
    let res = post(&device, format!("{note}&project=nowhere"), b"x".to_vec()).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let res = post(&device, format!("{note}&project=imaginarium"), b"thread 'main' froze".to_vec()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.json::<Value>().await.unwrap()["id"], "imaginarium/N-1");

    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend_from_slice(&[0, 0, 4, 0, 0, 0, 3, 0]);
    png.extend_from_slice(&[0; 64]);
    let shot = "/api/screenshots?name=Freeze&category=bug";
    assert_eq!(post(&device, shot.to_owned(), png.clone()).await.status(), StatusCode::BAD_REQUEST);
    let res = post(&device, format!("{shot}&project=imaginarium"), png.clone()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.json::<Value>().await.unwrap()["id"], "imaginarium/S-1");

    // A project's token still hands in only to its own project.
    let res = post(&other, format!("{note}&project=imaginarium"), b"x".to_vec()).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_eq!(post(&other, note.to_owned(), b"x".to_vec()).await.json::<Value>().await.unwrap()["id"], "vinculum/N-1");

    // The agent hears of both, as from someone else.
    let (_, news) = mcp_tool(&s, &agent, &sess, "since_last_check", json!({})).await;
    let news = news.to_string();
    assert!(news.contains("N-1") && news.contains("S-1"), "{news}");

    // Everything else a device token would write stays refused.
    let refused =
        s.db.run(async |c| {
            let device = crate::auth::Actor::Device { token_id: 0, name: "HEADQUARTERS".into() };
            Ok(crate::mcp::target_project(c, &device, Some("imaginarium"), true).await.map(|_| ()))
        })
        .await
        .unwrap();
    assert!(format!("{:#}", refused.unwrap_err()).contains("can only read"));
}
