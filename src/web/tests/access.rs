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
        s.db.call(move |c| auth::create_login_link(c, auth::purpose::SIGNIN, Some(admin), None, auth::LINK_MINUTES))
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
        .json(&json!({"action": "backup", "machine": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let res =
        s.http.post(s.url("/api/approvals")).json(&json!({"action": "backup", "machine": "x"})).send().await.unwrap();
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
    let p = s.db.call(|c| crate::projects::require(c, "speculum-tool")).await.unwrap();
    assert!(p.checkout.is_empty(), "no folder until it's set up");
    let tokens: i64 =
        s.db.call(move |c| Ok(c.query_row("SELECT count(*) FROM tokens WHERE project_id = ?1", [p.id], |r| r.get(0))?))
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
        s.db.call(|c| {
            let mut st = c.prepare(
                "SELECT u.message_id, p.slug FROM usage u LEFT JOIN projects p ON p.id = u.project_id ORDER BY 1",
            )?;
            let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<_>, _>>()?;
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
    let (kind,): (String,) = s
        .db
        .call(|c| Ok(c.query_row("SELECT kind FROM build_servers WHERE name = 'testbox'", [], |r| Ok((r.get(0)?,)))?))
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
        .call(|c| Ok(c.query_row("SELECT b.name, b.min_threads, b.keep_days FROM build_servers b JOIN tokens t ON t.name = b.name AND t.kind = 'builder'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?))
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
    let from = || {
        s.db.call(|c| {
            Ok(c.query_row("SELECT ip FROM approvals ORDER BY id DESC LIMIT 1", [], |r| r.get::<_, String>(0))?)
        })
    };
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
    let rows: i64 = s.db.call(|c| Ok(c.query_row("SELECT count(*) FROM log", [], |r| r.get(0))?)).await.unwrap();
    assert!((1..=80).contains(&rows), "{rows} rows from one anonymous address in a minute");

    // A connect request carries no arguments, and nothing near the 2 MB a JSON body may have.
    let ask = |args: Value| {
        s.http.post(s.url("/api/approvals")).json(&json!({"action": "connect", "machine": "m", "args": args})).send()
    };
    assert_eq!(ask(json!({"p": "x"})).await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(ask(json!({"p": "x".repeat(100_000)})).await.unwrap().status(), StatusCode::PAYLOAD_TOO_LARGE);
    let kept: i64 = s.db.call(|c| Ok(c.query_row("SELECT count(*) FROM approvals", [], |r| r.get(0))?)).await.unwrap();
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
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    s.token(TokenKind::Project, Some("herelocal")).await;
    s.token(TokenKind::Project, Some("faraway")).await;
    let builder =
        s.db.call(|c| {
            c.execute("UPDATE projects SET machine = 'not-this-host' WHERE slug = 'faraway'", [])?;
            Ok(auth::create_token(c, TokenKind::Builder, "bigbox", None)?.0)
        })
        .await
        .unwrap();
    let page =
        s.http.get(s.url("/settings?s=agents")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("herelocal") && page.contains("faraway") && page.contains("bigbox"), "{page}");
    assert_eq!(page.matches("/rotate\"").count(), 1, "only the local project's token has Rotate");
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
