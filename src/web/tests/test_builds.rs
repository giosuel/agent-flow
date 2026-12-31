//! Test builds: from the agent to the owner, and feedback back.

use super::*;
use crate::q;

#[tokio::test]
async fn a_build_goes_from_agent_to_owner_and_feedback_comes_back() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("imaginarium")).await;
    let other = s.token(TokenKind::Project, Some("vinculum")).await;
    let device = s.token(TokenKind::Device, None).await;

    // A folder with an app and a data file, packed like `flow publish` does.
    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("run.sh"), b"#!/bin/sh\necho hi\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(src.path().join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(src.path().join("data.txt"), b"data").unwrap();
    let mut tar = Vec::new();
    crate::builds::pack(src.path(), &mut tar).unwrap();
    let features = serde_json::to_string(&["Tables: print a document with a table", "Pictures"]).unwrap();
    let url = |q: &str| {
        s.url(&format!("/api/builds?product=imaginarium&summary=Tables%20in%20print&commit=a1b2c3d&branch=m8&{q}"))
    };

    // Another project can't publish this product; a folder needs its entry.
    let res = s.http.post(url("entry=run.sh")).bearer_auth(&other).body(tar.clone()).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let res = s.http.post(url("")).bearer_auth(&token).body(tar.clone()).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let res: Value = s
        .http
        .post(url(&format!(
            "entry=run.sh&features={}",
            features
                .replace(' ', "%20")
                .replace('"', "%22")
                .replace('[', "%5B")
                .replace(']', "%5D")
                .replace(',', "%2C")
                .replace(':', "%3A")
        )))
        .bearer_auth(&token)
        .body(tar.clone())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(res["number"], 1, "{res}");
    assert_eq!(res["run"], "flow run imaginarium 1");

    // The owner's machine lists it and gets the same bytes back.
    let list: Value =
        s.http.get(s.url("/api/builds/imaginarium")).bearer_auth(&device).send().await.unwrap().json().await.unwrap();
    assert_eq!(list["builds"][0]["entry"], "run.sh");
    let back = s
        .http
        .get(s.url("/api/builds/imaginarium/1/archive"))
        .bearer_auth(&device)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(back.as_ref(), tar.as_slice());
    let detail: Value =
        s.http.get(s.url("/api/builds/imaginarium/1")).bearer_auth(&device).send().await.unwrap().json().await.unwrap();
    assert_eq!(detail["files"].as_array().map(Vec::len), Some(2), "{detail}");
    // A commit becomes part of the file name, so only hex is taken.
    let res = s
        .http
        .post(s.url("/api/builds?product=imaginarium&summary=x&commit=..%2F..%2Fx&entry=run.sh"))
        .bearer_auth(&token)
        .body(tar.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    // What the agent wants tried is on the To test list, and on the build's page below Try it; no
    // feedback form any more.
    let cookie = s.owner_cookie().await;
    let page = s.http.get(s.url("/")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("imaginarium: 2 to test"), "the Dashboard's To test group");
    let page =
        s.http.get(s.url("/p/imaginarium/B-1")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(!page.contains("How did it go?") && page.contains("flow run imaginarium 1"));
    // Where flow is set up: Settings › Clients (there's no "Your devices").
    assert!(page.contains(r#"<a href="/settings?s=clients">Settings › Clients</a> shows how to set it up"#), "{page}");
    let try_it = page.find("aria-labelledby=\"try-h\"").unwrap();
    let list = page.find("To test in this build").unwrap();
    assert!(try_it < list, "Try it comes first");
    assert!(page.contains("print a document with a table") && page.contains(">Pictures<"));

    // Each item has the owner's verdict right there (Q-8): Works; the agent hears it, with a note.
    assert!(page.contains(r#"action="/p/imaginarium/TT-1/try""#) && page.contains(">Works</button>"), "{page}");
    let mark = |id: &'static str, form: Vec<(&'static str, &'static str)>| {
        let (http, url, cookie, origin) =
            (s.http.clone(), s.url(&format!("/p/imaginarium/{id}/try")), cookie.clone(), s.base.clone());
        async move { http.post(url).header(COOKIE, &cookie).header(ORIGIN, &origin).form(&form).send().await.unwrap() }
    };
    let res = mark("TT-1", vec![("v", "works"), ("note", "crisp"), ("back", "/p/imaginarium/B-1")]).await;
    assert_eq!(res.headers()[LOCATION], "/p/imaginarium/B-1?tried=TT-1.works");
    let page = owner_page(&s, &cookie, "/p/imaginarium/B-1?tried=TT-1.works").await;
    assert!(page.contains("TT-1 works: off the list. The agent hears it."), "{page}");
    let sess = mcp_session(&s, &token).await;
    let (_, news) = mcp_tool(&s, &token, &sess, "since_last_check", json!({})).await;
    assert!(news.to_string().contains("Owner tested, works: TT-1 Tables. Note: \\\"crisp\\\""), "{news}");
    // Done is done; a problem needs the owner's words, and the item stays open with them.
    assert_eq!(mark("TT-1", vec![("v", "skip")]).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(mark("TT-2", vec![("v", "problem"), ("note", " ")]).await.status(), StatusCode::BAD_REQUEST);
    let res = mark("TT-2", vec![("v", "problem"), ("note", "blurry at 200 %")]).await;
    assert_eq!(res.headers()[LOCATION], "/p/imaginarium?tab=builds&tried=TT-2.problem");
    let (_, news) = mcp_tool(&s, &token, &sess, "since_last_check", json!({})).await;
    assert!(news.to_string().contains("Owner found a problem in TT-2 Pictures"), "{news}");

    // The owner told the agent about a problem: it stays open, with the problem.
    let (ok, r) = mcp_tool(
        &s,
        &token,
        &sess,
        "resolve_tests",
        json!({"ids": ["TT-2"], "result": "problem", "note": "the border is cut off"}),
    )
    .await;
    assert!(ok, "{r}");
    let (ok, _) = mcp_tool(
        &s,
        &token,
        &sess,
        "add_to_test",
        json!({"title": "Undo a table edit", "how": "Ctrl+Z", "category": "Tables"}),
    )
    .await;
    assert!(ok);
    let (ok, r) =
        mcp_tool(&s, &token, &sess, "add_to_test", json!({"title": "Zoom", "category": "Tables", "build": "B-9"}))
            .await;
    assert!(!ok && r.to_string().contains("B-9"), "a build that isn't there: {r}");
    // A new release takes what's open along.
    let (ok, r) = mcp_tool(&s, &token, &sess, "add_release", json!({"tag": "v0.9.0", "title": "M9"})).await;
    assert!(ok, "{r}");
    assert_eq!(r["to_test"], 2);
    // The Builds tab: the newest build with what came with it, the rest still to try. To test is
    // part of it now (Q-6): its old links open Builds.
    let page = owner_page(&s, &cookie, "/p/imaginarium?tab=builds").await;
    assert!(page.contains("New in B-1") && page.contains("2 of 2 tried"), "{page}");
    assert!(page.contains("blurry at 200 % (giosuel, ") && page.contains("the border is cut off"), "{page}");
    assert!(page.contains("Still to try") && page.contains("Undo a table edit"), "{page}");
    assert!(!page.contains(r#"class="tt-t">Tables</span>"#), "tested, off the list: {page}");
    assert!(page.contains("<pre class=\"cmd\">flow run imaginarium 1</pre>"), "{page}");
    let found = owner_page(&s, &cookie, "/p/imaginarium?tab=builds&tstate=tested").await;
    assert!(found.contains(r#"class="tt-t">Tables</span>"#) && found.contains("works · "), "{found}");
    let old = s.http.get(s.url("/p/imaginarium?tab=to-test")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(old.headers()[LOCATION], "/p/imaginarium?tab=builds");

    // A Windows build: not for flow run, a download on its page, with what it needs.
    let exe = tempfile::tempdir().unwrap();
    std::fs::write(exe.path().join("lumen.exe"), b"MZ fake exe").unwrap();
    let mut wtar = Vec::new();
    crate::builds::pack(&exe.path().join("lumen.exe"), &mut wtar).unwrap();
    let wurl =
        |q: &str| s.url(&format!("/api/builds?product=imaginarium&summary=Windows&commit=b2c3d4e&branch=m8&{q}"));
    let res = s
        .http
        .post(wurl("entry=lumen.exe&platform=windows%20x86"))
        .bearer_auth(&token)
        .body(wtar.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST, "a platform is os-arch");
    let res: Value = s
        .http
        .post(wurl("entry=lumen.exe&platform=windows-x86_64&needs=%5B%22Windows%2010%22%2C%22Vulkan%22%5D"))
        .bearer_auth(&token)
        .body(wtar)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(res["run"].as_str().is_some_and(|r| r.starts_with("download it from")), "{res}");
    let n = res["number"].as_i64().unwrap();
    let list: Value =
        s.http.get(s.url("/api/builds/imaginarium")).bearer_auth(&device).send().await.unwrap().json().await.unwrap();
    let w = list["builds"].as_array().unwrap().iter().find(|b| b["number"] == n).cloned().unwrap();
    assert_eq!(w["platform"], "windows-x86_64");
    let cookie = s.owner_cookie().await;
    let page = s
        .http
        .get(s.url(&format!("/p/imaginarium/B-{n}")))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        page.contains("Windows · x86_64")
            && page.contains("/download")
            && page.contains("Vulkan")
            && !page.contains(&format!("flow run imaginarium {n}")),
        "{page}"
    );
    // A single file is sent from inside the archive, as it's read (T-176): its bytes only.
    let file =
        s.http.get(s.url(&format!("/p/imaginarium/B-{n}/download"))).header(COOKIE, &cookie).send().await.unwrap();
    assert!(file.headers()["content-disposition"].to_str().unwrap().contains("lumen.exe"));
    assert_eq!(file.headers()["content-length"], "11");
    assert_eq!(file.bytes().await.unwrap().as_ref(), b"MZ fake exe");
    // On the Builds tab it's the newest build, a download only, and what was added without a
    // build since the one before goes with it (Q-8: matched by publish time). B-1 is earlier now,
    // with your verdicts, its run command and a download (D-243); a Linux build downloads too.
    let page = owner_page(&s, &cookie, "/p/imaginarium?tab=builds").await;
    let new = &page[page.find(r#"class="bn-new""#).unwrap()..page.find(r#"id="to-try""#).unwrap()];
    assert!(new.contains(&format!("New in B-{n}")) && new.contains("Undo a table edit"), "{new}");
    assert!(
        page.contains(&format!(r#"<a class="btn secondary" href="/p/imaginarium/B-{n}/download" download>"#))
            && page.contains("needs Vulkan")
            && !page.contains(&format!("flow run imaginarium {n}")),
        "{page}"
    );
    let earlier = &page[page.find(r#"id="earlier""#).unwrap()..];
    assert!(
        earlier.contains("flow run imaginarium 1") && earlier.contains("1 works") && earlier.contains("1 problem<"),
        "{earlier}"
    );
    assert!(earlier.contains(r#"href="/p/imaginarium/B-1/download""#), "{earlier}");
    // Every earlier build is in the page, ten at a time with the pager component (no "Show all").
    assert!(earlier.contains(r#"data-pager="10""#) && earlier.contains(r#"<div class="pager" hidden>"#), "{earlier}");
    assert!(!earlier.contains("Show all") && !earlier.contains("ball=1"), "{earlier}");
    let linux = s.http.get(s.url("/p/imaginarium/B-1/download")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(linux.status(), StatusCode::OK);
    assert_eq!(linux.bytes().await.unwrap().as_ref(), tar.as_slice(), "a folder's build is its archive");
}

#[tokio::test]
async fn older_builds_move_over_with_their_number_and_date() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("imaginarium")).await;
    let device = s.token(TokenKind::Device, None).await;
    let src = tempfile::tempdir().unwrap();
    let bin = src.path().join("imaginarium");
    std::fs::write(&bin, b"#!/bin/sh\necho hi\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut tar = Vec::new();
    crate::builds::pack(&bin, &mut tar).unwrap();
    let post = |q: String| {
        s.http
            .post(s.url(&format!("/api/builds?product=imaginarium&summary=Old%20one&{q}")))
            .bearer_auth(&token)
            .body(tar.clone())
            .send()
    };

    // viber-run's #63, then its #5 from October: each keeps its number, date and name.
    let res: Value =
        post("commit=79916898&branch=feat%2Fstroke-dash-gap&built_at=2026-11-11%2021%3A37&number=63".into())
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(res["number"], 63, "{res}");
    assert_eq!(res["name"], "2026-11-11-2137-stroke-dash-gap-79916898");
    let res: Value =
        post("commit=2925797&branch=feat%2Fm6.12-text-style&built_at=2026-10-26%2010%3A28&number=5".into())
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(res["number"], 5, "{res}");
    assert_eq!(res["name"], "2026-10-26-1028-m6.12-text-style-2925797");

    // A taken number, a number without a date, a date ahead, and something to try are refused.
    let res = post("commit=2925797&built_at=2026-10-26%2010%3A28&number=5".into()).await.unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    for q in [
        "commit=2925797&number=6",
        "commit=2925797&built_at=2099-01-01%2000%3A00&number=6",
        "built_at=2026-10-26%2010%3A28&number=6&features=%5B%22A%3A%20b%22%5D",
        "built_at=yesterday&number=6",
    ] {
        assert_eq!(post(q.into()).await.unwrap().status(), StatusCode::BAD_REQUEST, "{q}");
    }

    // The newest is still the newest, the October one is dated October, and the next new build
    // continues after the highest number.
    let list: Value =
        s.http.get(s.url("/api/builds/imaginarium")).bearer_auth(&device).send().await.unwrap().json().await.unwrap();
    let numbers: Vec<i64> = list["builds"].as_array().unwrap().iter().map(|b| b["number"].as_i64().unwrap()).collect();
    assert_eq!(numbers, [63, 5]);
    let old = s.state.db.run(async |c| crate::records::find_str(c, "imaginarium/B-5", None).await).await.unwrap();
    assert_eq!(old.created_at, 1_793_010_480_000, "2026-10-26 10:28 UTC");
    let res: Value = post("commit=a1b2c3d&branch=main".into()).await.unwrap().json().await.unwrap();
    assert_eq!(res["number"], 64, "{res}");

    // A long summary (viber-run's #7 had 292 characters) goes through; the client asks first,
    // and a refusal then comes back as an answer rather than as a dropped upload.
    let long = "x".repeat(292);
    let ask = |summary: String| {
        s.http
            .post(s.url(&format!(
                "/api/builds?product=imaginarium&summary={summary}&built_at=2026-10-27%2010%3A00&number=7&check=true"
            )))
            .bearer_auth(&token)
            .send()
    };
    let ok: Value = ask(long.clone()).await.unwrap().json().await.unwrap();
    assert_eq!(ok["ok"], true);
    assert_eq!(ask("y".repeat(301)).await.unwrap().status(), StatusCode::BAD_REQUEST);
    let res = s
        .http
        .post(s.url("/api/builds?product=imaginarium&summary=x&built_at=2026-10-27%2010%3A00&number=5&check=true"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT, "a taken number is known before the upload");
    let res: Value = s
        .http
        .post(s.url(&format!(
            "/api/builds?product=imaginarium&summary={long}&commit=abcdef1&built_at=2026-10-27%2010%3A00&number=7"
        )))
        .bearer_auth(&token)
        .body(tar.clone())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(res["number"], 7, "{res}");

    // Nothing was put on the To test list for the old ones.
    let tests: i64 = s
        .state
        .db
        .run(async |c| Ok(q!("SELECT count(*) FROM records WHERE kind = 'test'").one(c).await?))
        .await
        .unwrap();
    assert_eq!(tests, 0);
}

/// T-175 (R1 07-1): a build refused for its platform or what it needs is refused by the pre-check,
/// before the upload, and an upload that comes anyway leaves no archive behind.
#[tokio::test]
async fn a_build_refused_for_its_platform_or_needs_leaves_nothing_on_disk() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("imaginarium")).await;
    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("lumen.exe"), b"MZ fake exe").unwrap();
    let mut tar = Vec::new();
    crate::builds::pack(&src.path().join("lumen.exe"), &mut tar).unwrap();
    let url = |q: &str| s.url(&format!("/api/builds?product=imaginarium&summary=x&entry=lumen.exe&{q}"));
    // Thirteen lines it needs, one more than may be given: ["1","2",…,"13"], in the address.
    let thirteen = serde_json::to_string(&(1..=13).map(|n| n.to_string()).collect::<Vec<_>>()).unwrap();
    let thirteen = thirteen.replace('[', "%5B").replace(']', "%5D").replace('"', "%22").replace(',', "%2C");
    for q in ["platform=Linux-x86_64".to_owned(), format!("platform=windows-x86_64&needs={thirteen}")] {
        let check = s.http.post(url(&format!("{q}&check=true"))).bearer_auth(&token).send().await.unwrap();
        assert_eq!(check.status(), StatusCode::BAD_REQUEST, "the pre-check refuses it: {q}");
        let real = s.http.post(url(&q)).bearer_auth(&token).body(tar.clone()).send().await.unwrap();
        assert_eq!(real.status(), StatusCode::BAD_REQUEST, "{q}");
    }
    let dir = crate::builds::dir(&s.state.config.data_dir()).join("imaginarium");
    let left: Vec<String> = std::fs::read_dir(&dir)
        .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    assert_eq!(left, Vec::<String>::new(), "files of builds that were refused");
}

/// 07-10: a withdrawn build's name isn't given to a new build: the owner's machines keep the
/// builds they ran by name, and `flow run` would start the withdrawn one.
#[tokio::test]
async fn a_withdrawn_builds_name_is_never_given_again() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("imaginarium")).await;
    let src = tempfile::tempdir().unwrap();
    let bin = src.path().join("imaginarium");
    std::fs::write(&bin, b"#!/bin/sh\necho hi\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut tar = Vec::new();
    crate::builds::pack(&bin, &mut tar).unwrap();
    // Two builds of the same commit, dated the same minute.
    let publish = |number: i64| {
        let url = format!(
            "/api/builds?product=imaginarium&summary=x&commit=2925797&branch=m6&built_at=2026-10-26%2010%3A28&number={number}"
        );
        let req = s.http.post(s.url(&url)).bearer_auth(&token).body(tar.clone());
        async move {
            let res: Value = req.send().await.unwrap().json().await.unwrap();
            res["name"].as_str().unwrap_or_else(|| panic!("{res}")).to_owned()
        }
    };
    let first = publish(5).await;
    let sess = mcp_session(&s, &token).await;
    let (ok, r) = mcp_tool(&s, &token, &sess, "update_build", json!({"id": "B-5", "withdraw": true})).await;
    assert!(ok, "{r}");
    let archive = crate::builds::archive_path(&crate::builds::dir(&s.state.config.data_dir()), "imaginarium", &first);
    assert!(!archive.exists(), "a withdrawn build's archive is removed");
    let second = publish(6).await;
    assert_eq!(second, format!("{first}-2"));
}

/// Imaginarium, 2026-12-31: a build that didn't fit on the server's disk ended with "send failed
/// because receiver is gone". flow says what the server said, also when it stops reading an upload
/// in the middle.
#[tokio::test]
async fn flow_says_why_an_upload_was_refused() {
    // A floor no disk has free.
    let s = TestServer::start_with(|c, _| c.build_free_gb = 1 << 20).await;
    let token = s.token(TokenKind::Project, Some("imaginarium")).await;
    let base = s.url("");
    tokio::task::spawn_blocking(move || {
        let client = crate::cli::Client::with_token(&base, &token);
        // More than the connection's buffers hold, so the server stops reading in the middle.
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(64 << 20).unwrap();
        let q = "/api/builds?product=imaginarium&summary=x&entry=x";
        for _ in 0..5 {
            let e = client.post_file(q, file.reopen().unwrap()).unwrap_err();
            assert!(format!("{e:#}").contains("this build needs 0.1 GB"), "{e:#}");
        }
        // A job's snapshot, too.
        let e = client.post_file("/api/remote/blobs", file.reopen().unwrap()).unwrap_err();
        assert!(format!("{e:#}").contains("the server's disk is nearly full"), "{e:#}");
        // flow publish asks before it uploads, with the archive's size.
        let ask = |q: &str| client.post_json(&format!("{q}&check=true&size=67108864"), &serde_json::json!({}));
        let e = ask(q).unwrap_err();
        assert!(format!("{e:#}").contains("this build needs 0.1 GB"), "{e:#}");
    })
    .await
    .unwrap();
}
