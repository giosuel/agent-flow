//! Who gets in: tokens, sessions, origins, approvals and machines.

use super::*;

#[tokio::test]
async fn anonymous_requests_are_refused() {
    let s = TestServer::start().await;
    let res = s.http.get(s.url("/")).header(ACCEPT, "text/html").send().await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers()[LOCATION], "/login");

    let res = s.http.get(s.url("/api/whoami")).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    let res = s.http.get(s.url("/api/whoami")).bearer_auth("af_dev_nonsense").send().await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    assert!(s.log_summaries().await.iter().any(|l| l.contains("unknown or revoked token")));

    // The sign-in page and its assets are public.
    assert_eq!(s.http.get(s.url("/login")).send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(s.http.get(s.url("/static/app.css")).send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(s.http.get(s.url("/static/nope.css")).send().await.unwrap().status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn tokens_identify_and_are_logged() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let me: Value = s.http.get(s.url("/api/whoami")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(me["kind"], "project");
    assert_eq!(me["project"], "vinculum");
    assert!(s.log_summaries().await.contains(&"GET /api/whoami".to_owned()));
    // Asset loads don't flood the log.
    s.http.get(s.url("/static/app.css")).send().await.unwrap();
    assert!(!s.log_summaries().await.iter().any(|l| l.contains("app.css")));
}

#[tokio::test]
async fn login_link_signs_in_once() {
    let s = TestServer::start().await;
    let admin = s.admin().await;
    let link =
        s.db.run(async move |c| {
            auth::create_login_link(c, auth::purpose::SIGNIN, Some(admin), None, auth::LINK_MINUTES).await
        })
        .await
        .unwrap();
    // Opening the link only shows a confirmation; a link preview can't use it up.
    let page = s.http.get(s.url(&format!("/login/link/{link}"))).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("Sign in on this device?"));

    let res = s.http.post(s.url(&format!("/login/link/{link}"))).header(ORIGIN, &s.base).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let set = res.headers()[SET_COOKIE].to_str().unwrap().to_owned();
    assert!(set.contains("HttpOnly") && set.contains("SameSite=Lax"));
    let cookie = set.split(';').next().unwrap().to_owned();

    let page = s.http.get(s.url("/")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    assert!(page.text().await.unwrap().contains("Dashboard"));

    let again = s.http.post(s.url(&format!("/login/link/{link}"))).header(ORIGIN, &s.base).send().await.unwrap();
    assert_eq!(again.status(), StatusCode::GONE);
}

#[tokio::test]
async fn cookie_posts_need_our_origin() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let res = s
        .http
        .post(s.url("/logout"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let res = s.http.post(s.url("/logout")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN, "no Origin and no Referer");
    let res = s.http.post(s.url("/logout")).header(COOKIE, &cookie).header(ORIGIN, &s.base).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    // The session is over.
    let res = s.http.get(s.url("/api/whoami")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn security_headers_are_set() {
    let s = TestServer::start().await;
    let res = s.http.get(s.url("/login")).send().await.unwrap();
    let csp = res.headers()["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("script-src 'self'") && csp.contains("frame-ancestors 'none'"));
    assert_eq!(res.headers()["x-content-type-options"], "nosniff");
}

#[tokio::test]
async fn mcp_needs_a_token_and_logs_tool_calls() {
    let s = TestServer::start().await;
    let res = s.http.post(s.url("/mcp")).header("host", "localhost").json(&json!({})).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    let token = s.token(TokenKind::Project, Some("imaginarium")).await;
    let session = mcp_session(&s, &token).await;
    let (ok, me) = mcp_tool(&s, &token, &session, "whoami", json!({})).await;
    assert!(ok);
    assert_eq!(me["project"], "imaginarium");
    assert!(s.log_summaries().await.contains(&"whoami".to_owned()));
}

#[tokio::test]
async fn settings_are_owner_only() {
    let s = TestServer::start().await;
    let admin = s.token(TokenKind::Admin, None).await;
    let res = s.http.get(s.url("/settings")).bearer_auth(&admin).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN, "not even the consultant");
    let cookie = s.owner_cookie().await;
    let page = s.http.get(s.url("/settings")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    // One section at a time; the list names them all.
    let text = page.text().await.unwrap();
    assert!(text.contains("?s=clients") && text.contains("?s=consultant"), "the list of sections");
    let page = s.http.get(s.url("/settings?s=devices")).header(COOKIE, &cookie).send().await.unwrap();
    assert!(page.text().await.unwrap().contains("/install.sh | sh"), "the install command is under Devices");
}

/// The owner, 2026-11-13: `flow connect` signs a machine in like `gh auth login`; the owner
/// approves in the browser with their passkey; the token reaches flow once and nowhere else.
#[tokio::test]
async fn a_machine_connects_after_the_owner_approves() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let asked: Value = s
        .http
        .post(s.url("/api/approvals"))
        .json(&json!({"action": "connect", "machine": "viber@mothman"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let code = asked["code"].as_str().unwrap().to_owned();
    let poll = asked["poll"].as_str().unwrap().to_owned();
    assert!(asked["url"].as_str().unwrap().ends_with(&format!("/approve/{code}")));
    let polled = |p: String| {
        let s = &s;
        async move {
            s.http
                .post(s.url("/api/approvals/poll"))
                .json(&json!({"poll": p}))
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    assert_eq!(polled(poll.clone()).await["state"], "pending");

    // Only the owner's browser sees and decides it; the consultant's token can't.
    let admin = s.token(TokenKind::Admin, None).await;
    let res = s.http.get(s.url(&format!("/approve/{code}"))).bearer_auth(&admin).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let res = s
        .http
        .post(s.url(&format!("/approve/{code}")))
        .bearer_auth(&admin)
        .form(&[("decision", "approve")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let page = s
        .http
        .get(s.url(&format!("/approve/{code}")))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains(&code) && page.contains("viber@mothman") && page.contains("Approve"), "{page}");
    let settings = s.http.get(s.url("/settings")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(settings.contains("1 waiting"), "the Devices section says one waits");
    let settings =
        s.http.get(s.url("/settings?s=devices")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(settings.contains("Waiting for your approval") && settings.contains(&code));
    // Signed out, the link leads to sign-in and back.
    let fresh = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    let res = fresh.get(s.url(&format!("/approve/{code}"))).header("accept", "text/html").send().await.unwrap();
    assert_eq!(res.headers()["location"], format!("/login?next=/approve/{code}"));
    // Opened from a notification it's an overlay over the Dashboard, not a page of its own (the
    // owner, 2026-11-25); signed out, sign-in still leads back to the approval, not the Dashboard.
    let nav = |c: &reqwest::Client, cookie: Option<&str>| {
        let mut r = c
            .get(s.url(&format!("/approve/{code}")))
            .header("accept", "text/html")
            .header("sec-fetch-mode", "navigate");
        if let Some(k) = cookie {
            r = r.header(COOKIE, k);
        }
        r.send()
    };
    let res = nav(&fresh, None).await.unwrap();
    assert_eq!(res.headers()["location"], format!("/login?next=/approve/{code}"));
    let over = nav(&s.http, Some(&cookie)).await.unwrap().text().await.unwrap();
    assert!(
        over.contains(&format!(r#"data-open-dlg="dlg" data-open-url="/approve/{code}" data-open-from="/""#)),
        "{over}"
    );
    assert!(page.contains(r#"data-dlg-content data-dlg-size="sm""#), "{page}");

    let done = s
        .http
        .post(s.url(&format!("/approve/{code}")))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("decision", "approve")])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(done.contains("Approved and done"), "{done}");
    assert!(done.contains(r#"<a class="btn wide" href="/" data-dlg-close>Done</a>"#), "{done}");
    let got = polled(poll.clone()).await;
    assert_eq!(got["state"], "approved");
    let token = got["result"]["token"].as_str().unwrap().to_owned();
    let st: Value = s.http.get(s.url("/api/status")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(st["who"]["kind"], "device");
    assert_eq!(st["who"]["name"], "viber@mothman");
    assert_eq!(polled(poll).await["state"], "done", "handed out once");
    assert!(!s.log_summaries().await.iter().any(|l| l.contains(&token)), "never in the log");

    // A connected machine asks for an admin job; agents' tokens can't even ask.
    let project = s.token(TokenKind::Project, Some("imaginarium")).await;
    let res = s
        .http
        .post(s.url("/api/approvals"))
        .bearer_auth(&project)
        .json(&json!({"action": "import_prs", "machine": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let res = s
        .http
        .post(s.url("/api/approvals"))
        .json(&json!({"action": "import_prs", "machine": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN, "admin jobs come from a connected machine");
    let asked: Value = s
        .http
        .post(s.url("/api/approvals"))
        .bearer_auth(&token)
        .json(&json!({"action": "token_create", "args": {"kind": "project", "project": "imaginarium"}, "machine": "viber@mothman"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let code = asked["code"].as_str().unwrap().to_owned();
    s.http
        .post(s.url(&format!("/approve/{code}")))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("decision", "deny")])
        .send()
        .await
        .unwrap();
    assert_eq!(polled(asked["poll"].as_str().unwrap().to_owned()).await["state"], "denied");

    // flow disconnect: the machine revokes its own token.
    let res = s.http.delete(s.url("/api/tokens/self")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        s.http.get(s.url("/api/status")).bearer_auth(&token).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // The install script is public and names this server.
    let script = s.http.get(s.url("/install.sh")).send().await.unwrap().text().await.unwrap();
    assert!(
        script.starts_with("#!/bin/sh")
            && script.contains(&format!("url='{}'", s.base))
            && script.contains("flow\" connect"),
        "{script}"
    );
}

#[tokio::test]
async fn pwa_files_are_public() {
    let s = TestServer::start().await;
    let m: Value = s.http.get(s.url("/manifest.webmanifest")).send().await.unwrap().json().await.unwrap();
    assert_eq!(m["display"], "standalone");
    let sw = s.http.get(s.url("/sw.js")).send().await.unwrap();
    assert_eq!(sw.headers()["cache-control"], "no-cache");
    assert!(sw.text().await.unwrap().contains("showNotification"));
    assert_eq!(s.http.get(s.url("/static/icons/apple-touch-icon.png")).send().await.unwrap().status(), StatusCode::OK);
}

#[test]
fn return_addresses_stay_on_our_pages() {
    assert_eq!(local_path(Some("/p/v/Q-1")).as_deref(), Some("/p/v/Q-1"));
    assert_eq!(local_path(Some("/?answered=v/Q-1")).as_deref(), Some("/?answered=v/Q-1"));
    for bad in ["//evil.example", "/\\evil.example", "https://evil.example", "/x\r\nSet-Cookie: a=b", "/ä", "", "p/v"]
    {
        assert_eq!(local_path(Some(bad)), None, "{bad:?}");
    }
}

#[tokio::test]
async fn a_token_in_two_places_is_reported() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    // The test server's peer is a trusted proxy, so it may say who the client is.
    for from in ["10.0.8.1", "203.0.113.7", "10.0.8.1", "203.0.113.7"] {
        let res =
            s.http.get(s.url("/api/whoami")).bearer_auth(&token).header("x-forwarded-for", from).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
    let log = s.log_summaries().await;
    assert!(log.iter().any(|l| l.contains("used from 10.0.8.1 and 203.0.113.7")), "{log:?}");
    assert_eq!(
        log.iter().filter(|l| l.contains("within ten minutes")).count(),
        1,
        "once a day, however often it alternates"
    );
}

#[tokio::test]
async fn devices_download_flow() {
    let dir = tempfile::tempdir().unwrap();
    let flow = dir.path().join("flow");
    std::fs::write(&flow, b"\x7fELF flow").unwrap();
    let f = flow.clone();
    let s = TestServer::start_with(move |c, _| c.flow_bin = f.display().to_string()).await;
    // Public, like the install script: a machine gets its token only by flow connect.
    for path in ["/download/flow", "/download/agentflow"] {
        let res = s.http.get(s.url(path)).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        assert!(res.headers()["content-disposition"].to_str().unwrap().contains("\"flow\""));
        assert_eq!(res.bytes().await.unwrap().as_ref(), b"\x7fELF flow", "flow, not the server");
    }
    let sum = s.http.get(s.url("/download/flow.sha256")).send().await.unwrap().text().await.unwrap();
    assert_eq!(sum.trim(), crate::builds::sha256_of(&b"\x7fELF flow"[..]).unwrap().0);
    // The checksum is kept between requests (T-176), and follows a new flow at once.
    std::fs::write(dir.path().join("flow.new"), b"\x7fELF flow 2").unwrap();
    std::fs::rename(dir.path().join("flow.new"), &flow).unwrap();
    let sum = s.http.get(s.url("/download/flow.sha256")).send().await.unwrap().text().await.unwrap();
    assert_eq!(sum.trim(), crate::builds::sha256_of(&b"\x7fELF flow 2"[..]).unwrap().0);
    let res = s.http.get(s.url("/download/flow")).send().await.unwrap();
    assert_eq!(res.headers()["content-length"], "11");
    assert_eq!(res.bytes().await.unwrap().as_ref(), b"\x7fELF flow 2");
}

/// Macs get their own `flow` and `agentflow-builder` (D-328), once the server has them of its
/// version (`agentflow clients add`); until then the downloads are 404 and the install script
/// says to build it.
#[tokio::test]
async fn macs_get_their_own_programs_once_the_server_has_them() {
    let s = TestServer::start().await;
    let script = s.http.get(s.url("/install.sh")).send().await.unwrap().text().await.unwrap();
    assert!(script.contains("Darwin-arm64) dl=\"$url/download/macos-aarch64\""), "{script}");
    let cookie = s.owner_cookie().await;
    assert!(!owner_page(&s, &cookie, "/settings?s=clients").await.contains("Macs with Apple silicon"));
    for path in ["/download/macos-aarch64/flow", "/download/macos-aarch64/agentflow-builder.sha256"] {
        let res = s.http.get(s.url(path)).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{path}");
    }

    let dir = tempfile::tempdir().unwrap();
    let mut files = Vec::new();
    for (name, extra) in [("flow", "f"), ("agentflow-builder", "b")] {
        let p = dir.path().join(name);
        std::fs::write(&p, [crate::clients::mac_program(env!("APP_VERSION")), extra.as_bytes().to_vec()].concat())
            .unwrap();
        files.push(p);
    }
    crate::clients::add(&s.state.config, crate::clients::MAC, &files, false).unwrap();
    for (name, file) in [("flow", &files[0]), ("agentflow-builder", &files[1])] {
        let want = std::fs::read(file).unwrap();
        let res = s.http.get(s.url(&format!("/download/macos-aarch64/{name}"))).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{name}");
        assert!(res.headers()["content-disposition"].to_str().unwrap().contains(&format!("\"{name}\"")));
        assert_eq!(res.bytes().await.unwrap().as_ref(), &want[..], "{name}");
        let sum = s.http.get(s.url(&format!("/download/macos-aarch64/{name}.sha256"))).send().await.unwrap();
        assert_eq!(sum.text().await.unwrap().trim(), crate::builds::sha256_of(&want[..]).unwrap().0);
    }
    assert!(owner_page(&s, &cookie, "/settings?s=clients").await.contains("Macs with Apple silicon"));
}

/// Windows gets flow.exe (D-334) once the server has it of its version, and Settings then shows the
/// line for PowerShell.
#[tokio::test]
async fn windows_gets_flow_exe_once_the_server_has_it() {
    let s = TestServer::start().await;
    let script = s.http.get(s.url("/install.ps1")).send().await.unwrap().text().await.unwrap();
    assert!(script.contains("$url = 'http") && !script.contains("@URL@") && !script.contains("exit "), "{script}");
    let cookie = s.owner_cookie().await;
    assert!(!owner_page(&s, &cookie, "/settings?s=clients").await.contains("install.ps1"));
    let exe = "/download/windows-x86_64/flow.exe";
    assert_eq!(s.http.get(s.url(exe)).send().await.unwrap().status(), StatusCode::NOT_FOUND);
    let dir = tempfile::tempdir().unwrap();
    let want = crate::clients::windows_program(env!("APP_VERSION"));
    let file = dir.path().join("flow.exe");
    std::fs::write(&file, &want).unwrap();
    crate::clients::add(&s.state.config, crate::clients::WINDOWS, &[file], false).unwrap();
    let res = s.http.get(s.url(exe)).send().await.unwrap();
    assert!(res.headers()["content-disposition"].to_str().unwrap().contains("\"flow.exe\""));
    assert_eq!(res.bytes().await.unwrap().as_ref(), &want[..]);
    let sum = s.http.get(s.url(&format!("{exe}.sha256"))).send().await.unwrap().text().await.unwrap();
    assert_eq!(sum.trim(), crate::builds::sha256_of(&want[..]).unwrap().0);
    assert!(owner_page(&s, &cookie, "/settings?s=clients").await.contains("/install.ps1 | iex"));
}

/// A server on a Mac (D-328) hands out its own programs, and Macs get those where they ask for
/// theirs (`flow update` on a Mac fetches `/download/macos-aarch64/flow`).
#[tokio::test]
async fn a_server_on_a_mac_hands_macs_its_own_flow() {
    let dir = tempfile::tempdir().unwrap();
    let flow = dir.path().join("flow");
    let mine = crate::clients::mac_program(env!("APP_VERSION"));
    std::fs::write(&flow, &mine).unwrap();
    let f = flow.clone();
    let s = TestServer::start_with(move |c, _| c.flow_bin = f.display().to_string()).await;
    let res = s.http.get(s.url("/download/macos-aarch64/flow")).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.bytes().await.unwrap().as_ref(), &mine[..]);
    let script = s.http.get(s.url("/install.sh")).send().await.unwrap().text().await.unwrap();
    assert!(script.contains("  Darwin-arm64) dl=\"$url/download\" ;;"), "{script}");
    assert!(script.contains("hands out flow for macOS on Apple silicon;"), "{script}");
    let cookie = s.owner_cookie().await;
    let page = owner_page(&s, &cookie, "/settings?s=clients").await;
    assert!(page.contains(">macOS on Apple silicon</span>"), "{page}");
}

/// The install script and Settings › Clients ask for the glibc the `flow` handed out needs, not the
/// server machine's own, which is often newer (R1 06-14).
#[tokio::test]
async fn the_install_script_asks_for_the_glibc_flow_needs() {
    let dir = tempfile::tempdir().unwrap();
    let flow = dir.path().join("flow");
    std::fs::write(&flow, crate::web::approvals::elf_needing(&["GLIBC_2.2.5", "GLIBC_2.17"])).unwrap();
    let f = flow.clone();
    let s = TestServer::start_with(move |c, _| c.flow_bin = f.display().to_string()).await;
    let script = s.http.get(s.url("/install.sh")).send().await.unwrap().text().await.unwrap();
    assert!(script.contains("need='2.17'"), "{script}");
    let cookie = s.owner_cookie().await;
    let page = owner_page(&s, &cookie, "/settings?s=clients").await;
    assert!(page.contains("Linux x86-64, glibc 2.17 or newer"), "{page}");
}

/// "Set up on another machine" (the owner, 2026-11-13): the page makes a setup code, `flow
/// project setup` there trades it once for the project's token and says where the project lies.
#[tokio::test]
async fn a_setup_code_sets_a_project_up_on_a_machine() {
    let s = TestServer::start().await;
    let agent = s.token(TokenKind::Project, Some("vinculum")).await;
    let cookie = s.owner_cookie().await;
    let page = s.http.get(s.url("/p/vinculum")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("/p/vinculum/setup-code"), "{page}");
    let res = s.http.post(s.url("/p/vinculum/setup-code")).bearer_auth(&agent).send().await.unwrap();
    assert!(!res.status().is_success(), "not for an agent");
    let shown = s
        .http
        .post(s.url("/p/vinculum/setup-code"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(shown.contains("install.sh | sh") && shown.contains("flow project setup"), "{shown}");
    let start = shown.find("id=\"setup-code\">").unwrap() + "id=\"setup-code\">".len();
    let code: String = shown[start..].chars().take_while(|c| *c != '<').collect();
    assert_eq!(code.len(), 14, "{code}");
    assert!(!s.log_summaries().await.iter().any(|l| l.contains(&code)), "the code isn't logged");

    let redeem = |code: String| {
        let s = &s;
        async move {
            s.http
                .post(s.url("/api/setup/redeem"))
                .json(&json!({"code": code, "machine": "giosuel@mothman"}))
                .send()
                .await
                .unwrap()
        }
    };
    let got: Value = redeem(code.to_lowercase()).await.json().await.unwrap();
    assert_eq!(got["project"], "vinculum");
    let token = got["token"].as_str().unwrap().to_owned();
    assert_eq!(redeem(code).await.status(), StatusCode::FORBIDDEN, "once");
    assert_eq!(redeem("AAAA-BBBB-CCCC".into()).await.status(), StatusCode::FORBIDDEN);

    let res = s
        .http
        .post(s.url("/api/setup/done"))
        .bearer_auth(&token)
        .json(&json!({"folder": "/home/giosuel/vinculum", "machine": "giosuel@mothman"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res = s
        .http
        .post(s.url("/api/setup/done"))
        .bearer_auth(&token)
        .json(&json!({"folder": "relative", "machine": "m"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let page = s.http.get(s.url("/p/vinculum")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(
        page.contains("/home/giosuel/vinculum")
            && page.contains("mothman")
            && page.contains("Set up on another machine"),
        "{page}"
    );
}

/// Add project: the commands for `flow project setup`, or a project created here with a setup code.
#[tokio::test]
async fn add_project_hands_out_the_commands_or_a_setup_code() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let page = s.http.get(s.url("/projects/new")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("install.sh | sh") && page.contains("flow project setup"), "{page}");
    let shown = s
        .http
        .post(s.url("/projects/new"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("name", "Speculum Tool"), ("description", "Mirror")])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(shown.contains("id=\"setup-code\"") && shown.contains("cd ~/speculum-tool"), "{shown}");
    let p = s.db.run(async |c| crate::projects::require(c, "speculum-tool").await).await.unwrap();
    assert!(p.checkout.is_empty(), "no folder until it's set up");
    let tokens: i64 =
        s.db.run(async move |c| Ok(q!("SELECT count(*) FROM tokens WHERE project_id = ?1", p.id).one(c).await?))
            .await
            .unwrap();
    assert_eq!(tokens, 0, "the setup code brings the token");
}

/// `flow sync` (the owner, 2026-11-13): a project's conversations reach AgentFlow from wherever
/// it lies, counted for that project, never twice.
#[tokio::test]
async fn flow_sync_sends_each_call_once_for_its_project() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let other = s.token(TokenKind::Project, Some("imaginarium")).await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("s1.jsonl");
    let line = |id: &str, at: &str| {
        format!(
            "{{\"type\":\"assistant\",\"timestamp\":\"{at}\",\"sessionId\":\"s1\",\"cwd\":\"/home/giosuel/vinculum\",\"message\":{{\"id\":\"{id}\",\"model\":\"claude-opus-5-5\",\"role\":\"assistant\",\"usage\":{{\"input_tokens\":5,\"output_tokens\":10,\"cache_creation_input_tokens\":100,\"cache_read_input_tokens\":1000}}}}}}\n"
        )
    };
    std::fs::write(&file, line("m1", "2026-11-13T01:00:00Z") + &line("m2", "2026-11-13T01:01:00Z")).unwrap();
    let send = |tok: String, f: std::path::PathBuf, base: String| {
        tokio::task::spawn_blocking(move || {
            crate::sync::send(&crate::cli::Client::with_token(&base, &tok), &[f]).unwrap()
        })
    };
    assert_eq!(send(token.clone(), file.clone(), s.base.clone()).await.unwrap(), 2);
    assert_eq!(send(token.clone(), file.clone(), s.base.clone()).await.unwrap(), 0, "nothing twice");
    // Another project's token keeps its own offsets: its upload counts nothing new either.
    assert_eq!(send(other, file.clone(), s.base.clone()).await.unwrap(), 0);
    let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
    std::io::Write::write_all(&mut f, line("m3", "2026-11-13T01:02:00Z").as_bytes()).unwrap();
    assert_eq!(send(token.clone(), file.clone(), s.base.clone()).await.unwrap(), 1);
    let rows: Vec<(String, Option<String>)> =
        s.db.run(async |c| {
            let v = q!(
                "SELECT u.message_id, p.slug FROM model_calls u LEFT JOIN projects p ON p.id = u.project_id ORDER BY 1"
            )
            .rows(c)
            .await
            .map(|v| {
                v.into_iter().map(|r| -> anyhow::Result<_> {
                    let r = &r;
                    Ok((r.get(0)?, r.get(1)?))
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
            Ok(v)
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|(_, p)| p.as_deref() == Some("vinculum")), "{rows:?}");
    // Only projects' tokens sync.
    let device = s.token(TokenKind::Device, None).await;
    let res =
        s.http.post(s.url("/api/sync/state")).bearer_auth(&device).json(&json!({"file": "m:/x"})).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

/// A builder that connects itself gets its token after the owner approves it; the token opens the
/// builder's endpoints and nothing else, and agents' tokens can't use those.
#[tokio::test]
async fn a_builders_token_is_only_for_building() {
    let s = TestServer::start().await;
    let device = s.token(TokenKind::Device, None).await;
    let cookie = s.owner_cookie().await;
    let asked: Value = s
        .http
        .post(s.url("/api/approvals"))
        .bearer_auth(&device)
        .json(&json!({"action": "builder_create", "args": {"name": "testbox", "threads": 16, "memory_gb": 64}, "machine": "builder@testbox"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let code = asked["code"].as_str().unwrap().to_owned();
    s.http
        .post(s.url(&format!("/approve/{code}")))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("decision", "approve")])
        .send()
        .await
        .unwrap();
    let got: Value = s
        .http
        .post(s.url("/api/approvals/poll"))
        .json(&json!({"poll": asked["poll"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = got["result"]["token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("af_bld_"), "{got}");
    assert_eq!(got["result"]["min_threads"], 4.0, "a quarter of its threads");
    let (kind,): (String,) =
        s.db.run(async |c| {
            q!("SELECT kind FROM build_servers WHERE name = 'testbox'").row(c).await.and_then(
                |r| -> anyhow::Result<_> {
                    let r = &r;
                    Ok((r.get(0)?,))
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(kind, "daemon");
    for path in ["/api/status", "/api/projects", "/mcp"] {
        let res = s.http.get(s.url(path)).bearer_auth(&token).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{path}");
    }
    let res =
        s.http.post(s.url("/api/builders/blobs")).bearer_auth(&token).json(&json!({"shas": []})).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "its own endpoint");
    let agent = s.token(TokenKind::Project, Some("vinculum")).await;
    let res =
        s.http.post(s.url("/api/builders/blobs")).bearer_auth(&agent).json(&json!({"shas": []})).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN, "not for agents");
    // Agents upload snapshots; the store takes only what matches its hash.
    let data = b"fn main() {}\n".to_vec();
    let sha = crate::blobs::sha_of(&data);
    let missing: Value = s
        .http
        .post(s.url("/api/remote/blobs/missing"))
        .bearer_auth(&agent)
        .json(&json!({"shas": [sha]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(missing["missing"][0], sha.as_str());
    let mut pack = Vec::new();
    crate::blobs::pack_bytes(&[(sha.clone(), data)], &mut pack).unwrap();
    let res = s.http.post(s.url("/api/remote/blobs")).bearer_auth(&agent).body(pack).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let mut bad = Vec::new();
    crate::blobs::pack_bytes(&[(sha, b"other".to_vec())], &mut bad).unwrap();
    let res = s.http.post(s.url("/api/remote/blobs")).bearer_auth(&agent).body(bad).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "known already: kept as it was");

    // flow builder list / edit: a connected machine sees it and changes its name and limits; the
    // token moves with the name.
    let list: Value =
        s.http.get(s.url("/api/builders")).bearer_auth(&device).send().await.unwrap().json().await.unwrap();
    assert!(
        list["builders"].as_array().unwrap().iter().any(|b| b["name"] == "testbox" && b["kind"] == "daemon"),
        "{list}"
    );
    let res = s.http.get(s.url("/api/builders")).bearer_auth(&agent).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN, "not for agents");
    let res = s
        .http
        .patch(s.url("/api/builders/edit/testbox"))
        .bearer_auth(&device)
        .json(&json!({"name": "box-2", "min_threads": 6.0, "keep_days": 7}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res =
        s.http.post(s.url("/api/builders/blobs")).bearer_auth(&token).json(&json!({"shas": []})).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "the token works under the new name");
    let (n, t, k): (String, f64, i64) = s
        .db
        .run(async |c| Ok(q!("SELECT b.name, b.min_threads, b.keep_days FROM build_servers b JOIN tokens t ON t.name = b.name AND t.kind = 'builder'").row(c).await.and_then(|r| -> anyhow::Result<_> { let r = &r; Ok((r.get(0)?, r.get(1)?, r.get(2)?)) })?))
        .await
        .unwrap();
    assert_eq!((n.as_str(), t, k), ("box-2", 6.0, 7));
    // flow builder remove, on the builder: it leaves and its token stops working.
    let res = s.http.delete(s.url("/api/builders/self")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res =
        s.http.post(s.url("/api/builders/blobs")).bearer_auth(&token).json(&json!({"shas": []})).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn with_a_proxy_secret_a_local_process_cant_name_its_address() {
    let s = TestServer::start_with(|c, _| c.proxy_secret = "caddy-only".into()).await;
    let ask = |secret: Option<&'static str>| {
        let mut req = s.http.post(s.url("/api/approvals")).header("x-forwarded-for", "10.0.8.2");
        if let Some(secret) = secret {
            req = req.header("x-agentflow-proxy", secret);
        }
        req.json(&json!({"action": "connect", "machine": "viber@mothman"})).send()
    };
    let from =
        || s.db.run(async |c| Ok(q!("SELECT ip FROM approvals ORDER BY id DESC LIMIT 1").one::<String>(c).await?));
    // Any local process reaches the listener like the proxy does; without the secret its
    // X-Forwarded-For isn't believed.
    assert_eq!(ask(None).await.unwrap().status(), StatusCode::OK);
    assert_eq!(from().await.unwrap(), "127.0.0.1");
    assert_eq!(ask(Some("guess")).await.unwrap().status(), StatusCode::OK);
    assert_eq!(from().await.unwrap(), "127.0.0.1");
    assert_eq!(ask(Some("caddy-only")).await.unwrap().status(), StatusCode::OK);
    assert_eq!(from().await.unwrap(), "10.0.8.2");
}

#[tokio::test]
async fn anonymous_requests_dont_fill_the_log_or_the_database() {
    let s = TestServer::start().await;
    for _ in 0..60 {
        s.http.get(s.url("/login")).send().await.unwrap();
        s.http.post(s.url("/api/setup/redeem")).json(&json!({"code": "nope", "machine": "m"})).send().await.unwrap();
    }
    // 20 a minute for the requests and 20 for the refused codes (twice, if the minute turned).
    let rows: i64 = s.db.run(async |c| Ok(q!("SELECT count(*) FROM log").one(c).await?)).await.unwrap();
    assert!((1..=80).contains(&rows), "{rows} rows from one anonymous address in a minute");

    // A connect request carries no arguments, and nothing near the 2 MB a JSON body may have.
    let ask = |args: Value| {
        s.http.post(s.url("/api/approvals")).json(&json!({"action": "connect", "machine": "m", "args": args})).send()
    };
    assert_eq!(ask(json!({"p": "x"})).await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(ask(json!({"p": "x".repeat(100_000)})).await.unwrap().status(), StatusCode::PAYLOAD_TOO_LARGE);
    let kept: i64 = s.db.run(async |c| Ok(q!("SELECT count(*) FROM approvals").one(c).await?)).await.unwrap();
    assert_eq!(kept, 0);
}

/// T-191: failed passkey sign-ins get the same allowance as the other refusals.
#[tokio::test]
async fn failed_passkey_sign_ins_dont_fill_the_log() {
    let s = TestServer::start().await;
    let junk = json!({
        "id": "nope",
        "credential": {
            "id": "AA", "rawId": "AA", "type": "public-key", "extensions": {},
            "response": {"authenticatorData": "AA", "clientDataJSON": "AA", "signature": "AA", "userHandle": null}
        }
    });
    for _ in 0..60 {
        let res = s.http.post(s.url("/login/passkey/finish")).header(ORIGIN, &s.base).json(&junk).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{}", res.text().await.unwrap());
    }
    // 20 a minute (twice, if the minute turned).
    let rows = s.log_summaries().await.iter().filter(|l| l.starts_with("passkey sign-in failed")).count();
    assert!((1..=40).contains(&rows), "{rows} rows from one address in a minute");
}

#[tokio::test]
async fn rotate_is_offered_only_where_the_token_file_is() {
    let s = TestServer::start_with(|c, data| c.token_dir = data.join("tokens").display().to_string()).await;
    let cookie = s.owner_cookie().await;
    // A token whose file is in this machine's token folder; the project's machine label says
    // nothing about that (T-190).
    let local = s.token(TokenKind::Project, Some("herelocal")).await;
    crate::tokens::write_token_file_here(&s.state.config.token_dir().join("herelocal.token"), &local).unwrap();
    s.token(TokenKind::Project, Some("faraway")).await;
    let builder =
        s.db.run(async |c| {
            q!("UPDATE projects SET machine = 'not-this-host' WHERE slug = 'herelocal'").exec(c).await?;
            Ok(auth::create_token(c, TokenKind::Builder, "bigbox", None).await?.0)
        })
        .await
        .unwrap();
    let page =
        s.http.get(s.url("/settings?s=agents")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("herelocal") && page.contains("faraway") && page.contains("bigbox"), "{page}");
    assert_eq!(page.matches("/rotate\"").count(), 1, "only the token whose file is here has Rotate");
    // And the endpoint refuses the others.
    let res = s
        .http
        .post(s.url(&format!("/settings/tokens/{builder}/rotate")))
        .header(COOKIE, &cookie)
        .header("origin", &s.base)
        .send()
        .await
        .unwrap();
    assert!(!res.status().is_redirection() && !res.status().is_success(), "{}", res.status());
}

// ---------------------------------------------------------------------------------------------
// Every route, and who it refuses (A-3). Each handler checks who may call it itself, so nothing in
// the router makes a new route fail closed: this table does. A route without a row fails the test.

/// What a credential must get on a route.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Rule {
    /// Refused: 401, 403, or sent to the sign-in page.
    No,
    /// Let through on purpose (the handler may still answer 400 or 404 to the dummy input).
    Yes,
    /// Not asserted here.
    Any,
}
use crate::q;
use Rule::{Any, No, Yes};

/// (method, route as the router names it, no credentials, a builder's token, another project's
/// token). The paths are filled in with the project "mine" and dummy ids; the project token is the
/// project "other"'s. A project token reads every project, so `Any` stands in its column on what
/// agents may read or do for their own project; `No` on what is for people only and on writes that
/// name the project "mine".
const ROUTES: &[(&str, &str, Rule, Rule, Rule)] = &[
    // Public on purpose: signing in, one-time links, static files, the PWA's files, asking for an
    // approval, redeeming a setup code, and the downloads of flow itself.
    ("GET", "/login", Yes, Any, Any),
    ("GET", "/login/link/{secret}", Yes, Any, Any),
    ("POST", "/login/link/{secret}", Yes, Any, Any),
    ("POST", "/login/passkey/start", Yes, Any, Any),
    ("POST", "/login/passkey/finish", Yes, Any, Any),
    ("GET", "/setup/{secret}", Yes, Any, Any),
    ("POST", "/setup/{secret}", Yes, Any, Any),
    ("POST", "/setup/{secret}/passkey/start", Yes, Any, Any),
    ("POST", "/setup/{secret}/passkey/finish", Yes, Any, Any),
    ("GET", "/invite/{secret}", Yes, Any, Any),
    ("POST", "/invite/{secret}", Yes, Any, Any),
    ("POST", "/invite/{secret}/passkey/start", Yes, Any, Any),
    ("POST", "/invite/{secret}/passkey/finish", Yes, Any, Any),
    ("GET", "/device/{secret}", Yes, Any, Any),
    ("POST", "/device/{secret}", Yes, Any, Any),
    ("POST", "/device/{secret}/passkey/start", Yes, Any, Any),
    ("POST", "/device/{secret}/passkey/finish", Yes, Any, Any),
    ("GET", "/static/{*path}", Yes, Any, Any),
    ("GET", "/favicon.svg", Yes, Any, Any),
    ("GET", "/manifest.webmanifest", Yes, Any, Any),
    ("GET", "/sw.js", Yes, Any, Any),
    ("POST", "/api/approvals", Yes, Any, Any),
    ("POST", "/api/approvals/poll", Yes, Any, Any),
    ("POST", "/api/setup/redeem", Yes, Any, Any),
    ("GET", "/install.sh", Yes, Any, Any),
    ("GET", "/download/flow", Yes, Any, Any),
    ("GET", "/download/agentflow", Yes, Any, Any),
    ("GET", "/download/flow.sha256", Yes, Any, Any),
    ("GET", "/download/agentflow-builder", Yes, Any, Any),
    ("GET", "/download/agentflow-builder.sha256", Yes, Any, Any),
    ("GET", "/install.ps1", Yes, Any, Any),
    ("GET", "/download/windows-x86_64/flow.exe", Yes, Any, Any),
    ("GET", "/download/windows-x86_64/flow.exe.sha256", Yes, Any, Any),
    ("GET", "/download/windows-x86_64/agentflow-builder.exe", Yes, Any, Any),
    ("GET", "/download/windows-x86_64/agentflow-builder.exe.sha256", Yes, Any, Any),
    ("GET", "/download/macos-aarch64/flow", Yes, Any, Any),
    ("GET", "/download/macos-aarch64/flow.sha256", Yes, Any, Any),
    ("GET", "/download/macos-aarch64/agentflow-builder", Yes, Any, Any),
    ("GET", "/download/macos-aarch64/agentflow-builder.sha256", Yes, Any, Any),
    // Builders' own endpoints: the only ones a builder's token opens. (`Any` for the builder: the
    // test's builder token has no build server behind it, so these refuse it too.)
    ("GET", "/api/builders/connect", No, Any, No),
    ("POST", "/api/builders/blobs", No, Any, No),
    ("POST", "/api/builders/results/{job}/{name}", No, Any, No),
    ("DELETE", "/api/builders/self", No, Any, No),
    // Managing builders: a connected machine or a person.
    ("GET", "/api/builders", No, No, No),
    ("PATCH", "/api/builders/edit/{name}", No, No, No),
    ("GET", "/api/builders/status/{name}", No, No, No),
    ("POST", "/api/builders/pause/{name}", No, No, No),
    // MCP: a builder's token never gets there (its tools check the project themselves).
    ("POST", "/mcp", No, No, Any),
    // The agents' API: a project token acts for its own project.
    ("GET", "/api/wait", No, No, Any),
    ("GET", "/api/news", No, No, Any),
    ("POST", "/api/hello", No, No, Any),
    ("POST", "/api/timings", No, No, Any),
    ("GET", "/api/status", No, No, Any),
    ("GET", "/api/whoami", No, No, Any),
    ("GET", "/api/tokens", No, No, No),
    ("GET", "/api/projects", No, No, Any),
    ("DELETE", "/api/tokens/self", No, No, Any),
    ("POST", "/api/setup/done", No, No, Any),
    ("POST", "/api/remote/blobs/missing", No, No, Any),
    ("POST", "/api/remote/blobs", No, No, Any),
    ("GET", "/api/remote/base", No, No, Any),
    // The job is one of "mine" (made in the test): its output, its results and stopping it are
    // its own project's.
    ("GET", "/api/remote/jobs/{id}/results/{name}", No, No, No),
    ("POST", "/api/remote/jobs", No, No, Any),
    ("GET", "/api/remote/jobs/{id}/output", No, No, No),
    ("POST", "/api/remote/jobs/{id}/cancel", No, No, No),
    ("GET", "/api/builds", No, No, Any),
    ("POST", "/api/builds", No, No, Any),
    // Naming another project in a write is refused.
    ("POST", "/api/builds?project=mine&product=mine&summary=x", No, No, No),
    ("GET", "/api/builds/{product}", No, No, Any),
    ("GET", "/api/builds/{product}/{number}", No, No, Any),
    ("GET", "/api/builds/{product}/{number}/archive", No, No, Any),
    ("POST", "/api/notes", No, No, Any),
    ("POST", "/api/screenshots", No, No, Any),
    // A screenshot for another project, as a build above.
    ("POST", "/api/screenshots?project=mine&name=x&category=bug", No, No, No),
    ("POST", "/api/contributions", No, No, Any),
    ("GET", "/api/contributions/{slug}/{id}", No, No, Any),
    ("GET", "/api/handbook", No, No, Any),
    ("POST", "/api/sync/state", No, No, Any),
    ("POST", "/api/sync", No, No, Any),
    ("POST", "/api/sync/split", No, No, Any),
    ("POST", "/api/usage/plan", No, No, Any),
    ("GET", "/api/usage", No, No, Any),
    // Pages: reading. A project token reads every project's records and files; the rest is for
    // people.
    ("GET", "/", No, No, Any),
    ("GET", "/projects", No, No, Any),
    ("GET", "/p/{slug}", No, No, Any),
    ("GET", "/p/{slug}/plan", No, No, Any),
    ("GET", "/p/{slug}/plan/{ms}", No, No, Any),
    ("GET", "/p/{slug}/{id}", No, No, Any),
    ("GET", "/p/{slug}/steps/{id}", No, No, Any),
    ("GET", "/p/{slug}/doc", No, No, Any),
    ("GET", "/p/{slug}/doc/rev", No, No, No),
    ("GET", "/p/{slug}/settings", No, No, No),
    ("GET", "/p/{slug}/{id}/download", No, No, Any),
    ("GET", "/p/{slug}/{id}/file", No, No, Any),
    ("GET", "/p/{slug}/{id}/image", No, No, Any),
    ("GET", "/p/{slug}/{id}/diff", No, No, Any),
    ("GET", "/approve/{code}", No, No, No),
    ("GET", "/conversations", No, No, No),
    ("GET", "/handbook", No, No, No),
    ("GET", "/handbook/rev", No, No, No),
    ("GET", "/log", No, No, No),
    ("GET", "/log/rows", No, No, No),
    ("GET", "/log/stream", No, No, No),
    ("GET", "/machines", No, No, No),
    ("GET", "/machines/{name}", No, No, No),
    ("GET", "/machine", No, No, Any),
    ("GET", "/machine/now", No, No, Any),
    ("GET", "/machine/builds", No, No, Any),
    ("GET", "/machines/jobs/{id}", No, No, Any),
    ("GET", "/machines/jobs/{id}/output", No, No, Any),
    ("GET", "/machines/jobs/{id}/output.txt", No, No, Any),
    ("GET", "/machine/jobs/{id}", No, No, Any),
    ("GET", "/machine/jobs/{id}/output", No, No, Any),
    ("GET", "/projects/new", No, No, No),
    // Only a redirect to the Dashboard.
    ("GET", "/notifications", No, No, Any),
    ("GET", "/notifications/panel", No, No, No),
    ("GET", "/more", No, No, No),
    ("GET", "/welcome", No, No, No),
    ("GET", "/settings", No, No, No),
    ("GET", "/ui", No, No, No),
    ("GET", "/usage", No, No, No),
    ("GET", "/usage/tasks", No, No, No),
    // Pages: changing things. For people only; no token does these.
    ("POST", "/logout", No, No, No),
    ("POST", "/approve/{code}", No, No, No),
    ("POST", "/actions/{id}/run", No, No, No),
    ("POST", "/settings/consultant/on", No, No, No),
    ("POST", "/settings/consultant/off", No, No, No),
    ("POST", "/handbook", No, No, No),
    ("POST", "/handbook/preview", No, No, No),
    ("POST", "/projects/new", No, No, No),
    ("POST", "/notifications/read", No, No, No),
    ("POST", "/welcome", No, No, No),
    ("POST", "/settings/profile", No, No, No),
    ("POST", "/p/{slug}/doc", No, No, No),
    ("POST", "/p/{slug}/doc/preview", No, No, No),
    ("POST", "/p/{slug}/{id}/answer", No, No, No),
    ("POST", "/p/{slug}/status", No, No, No),
    ("POST", "/p/{slug}/setup-code", No, No, No),
    ("POST", "/p/{slug}/settings", No, No, No),
    ("POST", "/p/{slug}/{id}/feedback", No, No, No),
    ("POST", "/p/{slug}/{id}/send", No, No, No),
    ("POST", "/p/{slug}/{id}/changes", No, No, No),
    ("POST", "/p/{slug}/{id}/drop", No, No, No),
    ("POST", "/p/{slug}/{id}/drop-release", No, No, No),
    ("POST", "/p/{slug}/{id}/mockup-state", No, No, No),
    ("POST", "/p/{slug}/{id}/try", No, No, No),
    ("POST", "/machines/jobs/{id}/cancel", No, No, No),
    ("POST", "/machines/{name}/pause", No, No, No),
    ("POST", "/machines/{name}/resume", No, No, No),
    ("POST", "/machine/jobs/{id}/cancel", No, No, No),
    ("POST", "/machine/servers/{name}/pause", No, No, No),
    ("POST", "/machine/servers/{name}/resume", No, No, No),
    ("POST", "/settings/build-servers/{name}/limits", No, No, No),
    ("POST", "/settings/build-servers/{name}/rename", No, No, No),
    ("POST", "/settings/build-servers/{name}/description", No, No, No),
    ("POST", "/settings/build-servers/{name}/remove", No, No, No),
    ("POST", "/settings/passkeys/start", No, No, No),
    ("POST", "/settings/passkeys/finish", No, No, No),
    ("POST", "/settings/passkeys/{id}/remove", No, No, No),
    ("POST", "/settings/push/subscribe", No, No, No),
    ("POST", "/settings/push/{id}/remove", No, No, No),
    ("POST", "/settings/push/test", No, No, No),
    ("POST", "/settings/notify", No, No, No),
    ("GET", "/ext/{*rest}", No, No, Yes),
    ("POST", "/ext/{*rest}", No, No, Yes),
    ("PUT", "/ext/{*rest}", No, No, Yes),
    ("PATCH", "/ext/{*rest}", No, No, Yes),
    ("DELETE", "/ext/{*rest}", No, No, Yes),
    ("GET", "/api/external-apis", No, No, Yes),
    ("POST", "/api/external-apis/{name}/ask", No, No, Yes),
    ("POST", "/settings/apis", No, No, No),
    ("POST", "/settings/apis/{name}/{what}", No, No, No),
    ("POST", "/settings/github", No, No, No),
    ("POST", "/settings/github/remove", No, No, No),
    ("POST", "/settings/tokens/{id}/revoke", No, No, No),
    ("POST", "/settings/tokens/{id}/rotate", No, No, No),
    ("POST", "/settings/sessions/{id}/end", No, No, No),
    ("POST", "/settings/passkeys/link", No, No, No),
    ("POST", "/settings/people/invite", No, No, No),
    ("POST", "/settings/people/{id}/link", No, No, No),
    ("POST", "/settings/people/{id}/remove", No, No, No),
    ("POST", "/settings/links/{id}/withdraw", No, No, No),
    ("POST", "/transcripts/read", No, No, No),
];

/// Input that gets a request past the handler's extractors (a form, a JSON body or a query), so
/// the answer is the handler's own check and not "422, a field is missing". Bodies starting with
/// `{` are sent as JSON, the others as a form.
fn route_input(method: &str, route: &str) -> (&'static str, &'static str) {
    match (method, route) {
        ("GET", "/handbook/rev") => ("?f=MACHINE.md&since=0", ""),
        ("GET", "/p/{slug}/doc/rev") => ("?since=0", ""),
        ("GET", "/log/stream") => ("?after=0", ""),
        ("POST", "/approve/{code}") => ("", "decision=approve"),
        ("POST", "/actions/{id}/run") => ("", "hash=x"),
        ("POST", "/handbook") => ("", "f=MACHINE.md&base_rev=1&text=x"),
        ("POST", "/handbook/preview" | "/p/{slug}/doc/preview") => ("", "text=x"),
        ("POST", "/projects/new") => ("", "name=Matrix"),
        ("POST", "/welcome" | "/settings/profile") => ("", "username=x&email=x%40example.org"),
        ("POST", "/p/{slug}/doc") => ("", "base_rev=0&text=x"),
        ("POST", "/p/{slug}/status") => ("", "status=archived"),
        ("POST", "/p/{slug}/settings") => {
            ("", "name=x&description=&repo=&checkout=&machine=&model=&effort=&ports=&build_product=")
        }
        ("POST", "/p/{slug}/{id}/mockup-state") => ("", "state=approved"),
        ("POST", "/settings/build-servers/{name}/limits") => {
            ("", "min_threads=1&min_memory_gb=1&reserve_memory_gb=1&keep_days=1")
        }
        ("POST", "/settings/build-servers/{name}/rename") => ("", "name=x"),
        ("POST", "/settings/build-servers/{name}/description") => ("", "description=x"),
        ("POST", "/api/external-apis/{name}/ask") => ("", r#"{"reason":"x"}"#),
        ("POST", "/settings/github" | "/settings/github/remove") => ("", "which=own"),
        ("POST", "/api/builders/pause/{name}") => ("", r#"{"paused":true}"#),
        ("POST", "/api/builders/blobs") => ("", r#"{"shas":[]}"#),
        ("POST", "/settings/push/subscribe") => (
            "",
            r#"{"device":"x","subscription":{"endpoint":"https://push.example/x","keys":{"p256dh":"x","auth":"x"}}}"#,
        ),
        _ => ("", ""),
    }
}

/// Routes whose body the test can't make (a passkey's attestation): there a 400, 415 or 422 from
/// the extractor stands in for a refusal. The handler's own check is `settings::not_owner`.
const BODY_UNMADE: &[&str] = &["/settings/passkeys/finish"];

/// The route with the project "mine" and dummy ids in its placeholders; a build job's routes get
/// `job`, a job of "mine" that exists (on an id nobody has, every caller gets the same 404 and
/// the row says nothing).
fn route_path(route: &str, job: i64) -> String {
    let route = &route.replace("/api/remote/jobs/{id}", &format!("/api/remote/jobs/{job}"));
    let record = if route.ends_with("/file") {
        "N-999"
    } else if route.ends_with("/image") || route.ends_with("/mockup-state") {
        "F-999"
    } else if route.ends_with("/download") || route.ends_with("/feedback") {
        "B-999"
    } else {
        "Q-999"
    };
    let id = if route.starts_with("/p/") && !route.contains("/steps/") { record } else { "999" };
    route
        .replace("{slug}", "mine")
        .replace("{id}", id)
        .replace("{job}", "999")
        .replace("{number}", "999")
        .replace("{*path}", "app.css")
        .replace("{*rest}", "nobody/x")
        .replace("{what}", "rules")
        .replace("{secret}", "nosuchsecret")
        .replace("{code}", "AAAA-BBBB")
        .replace("{name}", "nobody")
        .replace("{product}", "nothing")
        .replace("{ms}", "m999")
}

/// Every `.route("…", …)` in src/web with each of its methods, read from the source: ("GET",
/// "/x"). (The one-time links' routes are built with format!, so their rows are written by hand.)
fn routes_in_source() -> Vec<(String, String)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/web");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if !path.is_file() || path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let src = std::fs::read_to_string(&path).unwrap();
        for part in src.split(".route(").skip(1) {
            let Some(rest) = part.trim_start().strip_prefix('"') else { continue };
            let Some(end) = rest.find('"') else { continue };
            let methods = route_methods(&rest[end + 1..]);
            assert!(!methods.is_empty(), "{}: no method read for the route {}", path.display(), &rest[..end]);
            found.extend(methods.into_iter().map(|m| (m, rest[..end].to_owned())));
        }
    }
    found
}

/// The methods a `.route(` call names after its path: `get(a).post(b)` → GET, POST. `rest` goes
/// on past the call, so it's read up to the call's closing bracket.
fn route_methods(rest: &str) -> Vec<String> {
    let mut depth = 1;
    let mut end = rest.len();
    for (i, c) in rest.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            end = i;
            break;
        }
    }
    let call = &rest[..end];
    let mut methods = Vec::new();
    for m in ["get", "post", "put", "patch", "delete"] {
        let named = call.match_indices(&format!("{m}(")).any(|(i, _)| {
            // The routing function itself, not a handler whose name ends in it.
            !call[..i].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_')
        });
        // `any(…)` takes each of them.
        if named || call.contains(" any(") {
            methods.push(m.to_uppercase());
        }
    }
    methods
}

#[test]
fn a_routes_methods_are_read_from_the_source() {
    assert_eq!(route_methods(r#", get(page).post(save))"#), ["GET", "POST"]);
    assert_eq!(route_methods(", axum::routing::delete(budget(1)))\n.route(\"/x\", get(y))"), ["DELETE"]);
    assert_eq!(route_methods(", any(forward).layer(company(1)))"), ["GET", "POST", "PUT", "PATCH", "DELETE"]);
    assert_eq!(route_methods(",\n // A bundle.\n post(draft).layer(Limit::max(4 / 3)),\n)"), ["POST"]);
}

#[tokio::test]
async fn every_route_refuses_who_it_should() {
    let s = TestServer::start().await;
    s.token(TokenKind::Project, Some("mine")).await;
    s.token(TokenKind::Project, Some("other")).await;

    // By method and path: a new method on a path that has a row needs one of its own (review of
    // #194, item 4).
    let listed: std::collections::BTreeSet<(&str, &str)> =
        ROUTES.iter().map(|r| (r.0, r.1.split('?').next().unwrap())).collect();
    let missing: Vec<String> = routes_in_source()
        .into_iter()
        .filter(|(m, r)| !listed.contains(&(m.as_str(), r.as_str())))
        .map(|(m, r)| format!("{m} {r}"))
        .collect();
    assert!(missing.is_empty(), "routes without a row in ROUTES: {missing:?}");

    // A job of "mine", for the rows of a job's routes (review of #194, item 3).
    let job =
        s.db.run(async |c| {
            let mine = crate::projects::require(c, "mine").await?;
            let new_id = q!(
                "INSERT INTO remote_jobs (server, project_id, actor, dir, subdir, command, fetch_paths, gpu, state, reason,
                                          created_at, manifest, bundle, setup, name, finished_at)
                 VALUES ('hq', ?1, 'mine', '/x', '', '[\"true\"]', '[]', 0, 'done', '', 1, '', '', 0, 'Matrix', 2)",
                mine.id
            )
            .insert(c)
            .await?;
            Ok(new_id)
        })
        .await
        .unwrap();

    let mut wrong = Vec::new();
    let mut seen = String::new();
    for &(method, route, anon, builder, other) in ROUTES {
        let (query, body) = route_input(method, route);
        let path = format!("{}{query}", route_path(route, job));
        let mut line = format!("{method:6} {route:42}");
        // A fresh token each time: some routes revoke the one they're called with.
        let creds = [
            ("nobody", anon, None),
            ("builder", builder, Some(s.token(TokenKind::Builder, None).await)),
            ("other project", other, Some(s.token(TokenKind::Project, Some("other")).await)),
            ("own project", Any, Some(s.token(TokenKind::Project, Some("mine")).await)),
            ("device", Any, Some(s.token(TokenKind::Device, None).await)),
            ("admin token", Any, Some(s.token(TokenKind::Admin, None).await)),
        ];
        for (who, rule, token) in creds {
            let send = |json: bool| {
                let mut req = s
                    .http
                    .request(reqwest::Method::from_bytes(method.as_bytes()).unwrap(), s.url(&path))
                    .header(ORIGIN, &s.base)
                    .timeout(std::time::Duration::from_secs(2));
                if let Some(t) = &token {
                    req = req.bearer_auth(t);
                }
                if route == "/api/builders/connect" {
                    // A WebSocket's opening request.
                    req = req
                        .header("connection", "upgrade")
                        .header("upgrade", "websocket")
                        .header("sec-websocket-version", "13")
                        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
                }
                if method != "GET" && !body.is_empty() {
                    let kind =
                        if body.starts_with('{') { "application/json" } else { "application/x-www-form-urlencoded" };
                    req = req.header(CONTENT_TYPE, kind).body(body);
                } else if method != "GET" {
                    req = if json {
                        req.header(CONTENT_TYPE, "application/json").body("{}")
                    } else {
                        req.header(CONTENT_TYPE, "application/x-www-form-urlencoded").body("")
                    };
                }
                req.send()
            };
            // A long poll or a stream that stays open was let through: 0.
            let status = |r: reqwest::Result<reqwest::Response>| match r {
                Ok(r) => {
                    let to_login = r.status().is_redirection()
                        && r.headers().get(LOCATION).is_some_and(|l| l.to_str().unwrap_or("").starts_with("/login"));
                    if to_login { 401 } else { r.status().as_u16() }
                }
                Err(_) => 0,
            };
            let mut code = status(send(false).await);
            if [400, 415, 422].contains(&code) && method != "GET" {
                let again = status(send(true).await);
                if ![400, 415, 422].contains(&again) {
                    code = again;
                }
            }
            let unmade = BODY_UNMADE.contains(&route) && [400, 415, 422].contains(&code);
            let refused = code == 401 || code == 403 || unmade;
            line.push_str(&format!(" {code:3}"));
            let ok = match rule {
                No => refused,
                Yes => !refused,
                Any => true,
            };
            if !ok {
                wrong.push(format!("{method} {path} as {who}: {code}, expected {rule:?}"));
            }
        }
        seen.push_str(&line);
        seen.push('\n');
    }
    println!("method route: nobody, builder, other project, own project, device, admin token\n{seen}");
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// Review of #195, item 1: the build scheduler is listed from the moment it's started, before
/// its start-up has run: a panic or a hang there shows too.
#[tokio::test]
async fn the_build_scheduler_is_listed_before_its_start_up() {
    let s = TestServer::start().await;
    crate::remote::spawn(s.state.clone());
    // No await in between: nothing of the start-up has run yet.
    let loops = s.state.loops.status(crate::util::now_ms());
    let scheduler = loops.iter().find(|l| l.name == "build scheduler").expect("the build scheduler is listed");
    assert_eq!((scheduler.every_s, scheduler.stopped, scheduler.last_round), (Some(3), false, None));
}

/// `/api/status` says how the background loops are (A-15): when each last finished a round, and
/// one that ended for good shows as stopped.
#[tokio::test]
async fn the_status_shows_the_background_loops() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let every = Some(std::time::Duration::from_secs(180));
    crate::background::supervise(s.state.clone(), "GitHub poller", every, |_, beat| async move {
        beat.round();
        std::future::pending::<()>().await
    });
    crate::background::supervise(s.state.clone(), "admin socket", None, |_, _| async {});
    let (mut socket, mut poller) = (Value::Null, Value::Null);
    for _ in 0..100 {
        let st: Value =
            s.http.get(s.url("/api/status")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
        let named = |n: &str| st["loops"].as_array().unwrap().iter().find(|l| l["name"] == n).cloned();
        (socket, poller) = (named("admin socket").unwrap(), named("GitHub poller").unwrap());
        if socket["stopped"] == true && poller["last_round"].is_i64() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!((socket["stopped"].as_bool(), socket["every_s"].is_null()), (Some(true), true), "{socket}");
    assert_eq!((poller["every_s"].as_i64(), poller["late"].as_bool()), (Some(180), Some(false)), "{poller}");
    assert!(poller["last_round"].is_i64(), "{poller}");
    assert_eq!(poller["panics"], 0);
}
