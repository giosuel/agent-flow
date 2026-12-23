//! The Log and conversations.

use super::*;
use crate::q;

/// The owner, 2026-11-12: conversations log what sessions send each other with Claude Code's
/// SendMessage and what subagents are told and report, read from the transcripts.
#[tokio::test]
async fn conversations_log_sessions_and_subagents_from_the_transcripts() {
    let s = TestServer::start().await;
    let root = tempfile::tempdir().unwrap();
    let mine = root.path().join("-home-viber-agent-flow");
    let theirs = root.path().join("-home-viber-office");
    std::fs::create_dir_all(mine.join("s1/subagents")).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let line = |v: Value| format!("{v}\n");
    // Sent here, received there: logged once.
    std::fs::write(
        mine.join("s1.jsonl"),
        [
            line(json!({"type": "user", "cwd": "/home/viber/agent-flow", "timestamp": "2026-11-12T10:00:00Z", "message": {"content": "hi"}})),
            line(json!({"type": "assistant", "timestamp": "2026-11-12T10:01:00Z", "message": {"content": [
                {"type": "tool_use", "name": "SendMessage", "input": {"to": "Imaginarium", "message": "Scopes are live."}}]}})),
        ]
        .concat(),
    )
    .unwrap();
    std::fs::write(
        theirs.join("s2.jsonl"),
        [
            line(json!({"type": "custom-title", "customTitle": "Imaginarium", "sessionId": "s2"})),
            line(json!({"type": "queue-operation", "operation": "enqueue", "cwd": "/home/viber/office", "timestamp": "2026-11-12T10:01:01Z",
                "content": "<cross-session-message from=\"uds:/run/a.sock\" from-name=\"agent-flow-22\" from-mode=\"prompting\">\nScopes are live.\n</cross-session-message>"})),
            line(json!({"type": "assistant", "timestamp": "2026-11-12T10:05:00Z", "message": {"content": [
                {"type": "tool_use", "name": "SendMessage", "input": {"to": "uds:/run/a.sock", "message": "Done, **thanks**."}}]}})),
        ]
        .concat(),
    )
    .unwrap();
    // A subagent: its brief and its report; its tool calls stay out.
    std::fs::write(
        mine.join("s1/subagents/agent-a0ca2a7e879b8b08a.meta.json"),
        json!({"agentType": "general-purpose", "description": "Review 1: security"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        mine.join("s1/subagents/agent-a0ca2a7e879b8b08a.jsonl"),
        [
            line(json!({"type": "user", "parentUuid": null, "cwd": "/home/viber/agent-flow", "timestamp": "2026-11-12T11:00:00Z", "message": {"content": "Review the diff for security."}})),
            line(json!({"type": "user", "timestamp": "2026-11-12T11:00:05Z", "message": {"content": [{"type": "tool_result", "content": "secret file contents"}]}})),
            line(json!({"type": "assistant", "timestamp": "2026-11-12T11:20:00Z", "message": {"content": [
                {"type": "tool_use", "name": "SubagentHandback", "input": {"message": "No findings worth fixing."}}]}})),
        ]
        .concat(),
    )
    .unwrap();
    let path = root.path().to_owned();
    s.db.run(async move |c| {
        crate::usage::ingest(c, &path).await?;
        // Read again: nothing twice.
        crate::usage::ingest(c, &path).await?;
        Ok(())
    })
    .await
    .unwrap();
    let cookie = s.owner_cookie().await;
    let page = s.http.get(s.url("/conversations")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(
        page.contains("Between sessions") && page.contains("Subagents") && page.contains("Scopes are live."),
        "{page}"
    );
    // Subagents, by their session (2026-11-18): one run at a time.
    let subs = s
        .http
        .get(s.url("/conversations?kind=sub"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        subs.contains("Subagents, by session") && subs.contains("Review 1: security") && subs.contains("Run 1 of 1"),
        "{subs}"
    );
    assert!(subs.contains(">told<") && subs.contains(">reported<") && subs.contains("Worked 20 min"), "{subs}");
    // Participant and search narrow the list.
    let get = |path: &'static str| {
        let (s, cookie) = (&s, cookie.clone());
        async move { s.http.get(s.url(path)).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap() }
    };
    let p = get("/conversations?who=agent-flow").await;
    assert!(p.contains("With agent-flow") && p.contains("1 pair · 2 messages"), "{p}");
    assert!(get("/conversations?who=nobody").await.contains("Nothing matches."));
    assert!(get("/conversations?q=thanks").await.contains("Conversation 1 of 1"));
    assert!(get("/conversations?q=from:nobody").await.contains("Nothing matches."));
    // Three panes (2026-11-18): the pair's conversations by day in the middle; on the phone, the
    // pair's list is the second level and a conversation the third.
    let mid = get("/conversations?t=pair%3Aagent-flow%7Cimaginarium").await;
    assert!(
        mid.contains("cv-mid")
            && mid.contains("class=\"cv-dh\"")
            && mid.contains("12 Nov")
            && mid.contains("1 conversation<"),
        "{mid}"
    );
    assert!(mid.contains("cv3 picked\"") && !mid.contains("opened"), "the middle level on the phone");
    assert!(mid.contains("data-find=\"scopes are live."), "{mid}");
    let one = get("/conversations?t=pair%3Aagent-flow%7Cimaginarium&c=1").await;
    assert!(one.contains("cv3 picked opened") && one.contains("Conversation 1 of 1"), "{one}");
    assert!(get("/conversations?q=nothing-like-this").await.contains("Nothing matches."));
    let pair = s
        .http
        .get(s.url("/conversations?t=pair%3Aagent-flow%7Cimaginarium"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(pair.matches("<p>Scopes are live.</p>").count(), 1, "kept once: {pair}");
    assert!(pair.contains("<strong>thanks</strong>") && pair.contains("› agent-flow"), "{pair}");
    assert!(pair.contains("Conversation 1 of 1") && pair.contains("This is the newest conversation"), "{pair}");
    let sub = s
        .http
        .get(s.url("/conversations?t=sub%3Aa0ca2a7e879b8b08a"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(sub.contains("Review the diff for security.") && sub.contains("No findings worth fixing."), "{sub}");
    assert!(!sub.contains("secret file contents"), "tool results stay out");
    assert!(!page.contains("<textarea"), "no reply box");
    // Reload wakes the reader; tokens can't use the page or the button.
    let res = s
        .http
        .post(s.url("/transcripts/read"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("next", "/conversations")])
        .send()
        .await
        .unwrap();
    assert!(res.status().is_redirection(), "{}", res.status());
    let v = s.token(TokenKind::Project, Some("vinculum")).await;
    assert_eq!(
        s.http.get(s.url("/conversations")).bearer_auth(&v).send().await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert!(!s.http.post(s.url("/transcripts/read")).bearer_auth(&v).send().await.unwrap().status().is_success());
}

#[tokio::test]
async fn the_log_page_filters_and_streams() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    s.http.get(s.url("/api/whoami")).bearer_auth(&token).send().await.unwrap();
    let cookie = s.owner_cookie().await;
    let html = s
        .http
        .get(s.url("/log?q=actor:vinculum&range=1h"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains("GET /api/whoami"), "the agent's request is listed");
    assert!(!html.contains("owner signed in with a one-time link"), "filtered to the agent");
    let html =
        s.http.get(s.url("/log?q=-actor:vinculum")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(!html.contains("GET /api/whoami"));
    // Owner only, page and stream.
    assert_eq!(s.http.get(s.url("/log")).bearer_auth(&token).send().await.unwrap().status(), StatusCode::FORBIDDEN);
    assert_eq!(
        s.http.get(s.url("/log/stream?after=0")).bearer_auth(&token).send().await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let res = s.http.get(s.url("/log/stream?after=0")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(res.headers()["content-type"], "text/event-stream");
}

/// A-12: an open Machines page asks for itself every 5 seconds; those rounds aren't in the Log.
#[tokio::test]
async fn a_machines_page_refreshing_itself_isnt_logged() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let get = |refresh: bool| {
        let mut req = s.http.get(s.url("/machines")).header(COOKIE, &cookie);
        if refresh {
            req = req.header("x-agentflow-refresh", "1");
        }
        async move { assert_eq!(req.send().await.unwrap().status(), StatusCode::OK) }
    };
    get(false).await;
    for _ in 0..3 {
        get(true).await;
    }
    let rows = s.log_summaries().await;
    assert_eq!(rows.iter().filter(|l| *l == "GET /machines").count(), 1, "{rows:?}");
    // Only a person's own page: anyone else's request is logged whatever it says.
    let res = s.http.get(s.url("/machines")).bearer_auth(&token).header("x-agentflow-refresh", "1").send().await;
    assert!(res.is_ok());
    let rows = s.log_summaries().await;
    assert_eq!(rows.iter().filter(|l| *l == "GET /machines").count(), 2, "{rows:?}");
}

/// Review of #190, item 1: the header keeps only the Machines pages' rounds out of the Log, not
/// any page a person opens with it.
#[tokio::test]
async fn the_refresh_header_hides_only_the_machines_pages_rounds() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    for path in ["/settings", "/api/tokens"] {
        let res = s.http.get(s.url(path)).header(COOKIE, &cookie).header("x-agentflow-refresh", "1").send().await;
        assert!(res.is_ok(), "{path}");
    }
    let rows = s.log_summaries().await;
    for path in ["/settings", "/api/tokens"] {
        assert!(rows.iter().any(|l| l.starts_with(&format!("GET {path}"))), "GET {path} isn't in the Log: {rows:?}");
    }
}

/// Review of #190, item 2: the Dashboard's "N warnings" are the rows on the Log page it opens:
/// a build's output lines, which the Log leaves out, aren't counted.
#[tokio::test]
async fn the_dashboards_warnings_are_on_the_page_it_opens() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    // A job that printed a warning: its output line and the job's own row.
    s.db.run(async |c| {
        for (action, summary) in [
            (crate::activity::Action::Output, "warning: unused variable probe190"),
            (crate::activity::Action::Write, "job 1 finished with warnings"),
        ] {
            let e = crate::activity::Entry {
                actor_kind: "project".into(),
                actor: "vinculum".into(),
                project: Some("vinculum".into()),
                via: crate::activity::Via::Build,
                action,
                summary: summary.into(),
                target: Some("job 1".into()),
                status: None,
                duration_ms: None,
                ip: None,
                detail: None,
                severity: "warn",
            };
            crate::activity::write_conn(c, &e).await?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let home = owner_page(&s, &cookie, "/").await;
    assert!(
        home.contains(r#"<a href="/log?q=-severity:info&amp;range=24h" class="warn-text">1 warning</a>"#),
        "{home}"
    );
    let log = owner_page(&s, &cookie, "/log?q=-severity:info&range=24h").await;
    assert!(log.contains("job 1 finished with warnings") && !log.contains("probe190"), "{log}");
}

#[tokio::test]
async fn archived_reads_take_their_place_among_older_entries() {
    use crate::activity::Action;
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    // A change, thirty reads, a change: the reads go to the archive, the changes stay.
    log_entry(&s, Action::Write, "probe first").await;
    for i in 0..30 {
        log_entry(&s, Action::Read, &format!("probe read {i}")).await;
    }
    log_entry(&s, Action::Write, "probe last").await;
    let data = s.state.config.data_dir();
    s.db.run(async move |c| {
        q!("UPDATE log SET at = at - 8640000000 WHERE summary LIKE 'probe %'").exec(c).await?;
        crate::logview::archive_old_reads(c, &data, crate::util::now_ms()).await
    })
    .await
    .unwrap();
    let html = s
        .http
        .get(s.url("/log/rows?q=probe&range=all"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(html.matches("data-seq=").count(), 32, "{html}");
    assert_eq!(html.matches("<span class=\"tag\">archived</span>").count(), 30);
    // Newest first, the archived reads between the two changes.
    let first = html.find("probe first").unwrap();
    assert!(html.find("probe last").unwrap() < html.find("probe read 29").unwrap());
    assert!(html.find("probe read 0").unwrap() < first);
}

#[tokio::test]
async fn the_live_log_picks_up_where_it_left_off() {
    use crate::activity::Action;
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let seen = log_entry(&s, Action::Write, "probe shown before").await;
    // EventSource reconnects to the URL it opened, and says which event it got last.
    let mut res = s
        .http
        .get(s.url("/log/stream?after=0"))
        .header(COOKIE, &cookie)
        .header("last-event-id", seen.to_string())
        .send()
        .await
        .unwrap();
    log_entry(&s, Action::Write, "probe new").await;
    let mut got = String::new();
    while !got.contains("probe new") {
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(10), res.chunk()).await.expect("an event");
        got.push_str(&String::from_utf8_lossy(&chunk.unwrap().expect("still open")));
    }
    assert!(!got.contains("probe shown before"), "{got}");
    assert!(got.contains("\nid: ") || got.starts_with("id: "), "events carry their seq: {got}");
}

/// The Log's live stream ends for someone who was removed (the second review): the session is
/// checked on every round, not only when the stream opens.
#[tokio::test]
async fn the_live_log_stops_for_a_removed_person() {
    use crate::activity::Action;
    let s = TestServer::start().await;
    let (_, mira) = super::accounts::two_people(&s).await;
    let cookie = s.cookie_for(mira).await;
    let seen = log_entry(&s, Action::Write, "probe before").await;
    let mut res = s.http.get(s.url(&format!("/log/stream?after={seen}"))).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    s.db.run(async move |c| crate::people::remove(c, mira).await).await.unwrap();
    log_entry(&s, Action::Write, "probe after removal").await;
    let mut got = String::new();
    // Up to three rounds of the stream (2 s each); a stream that ends is what's wanted.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(7);
    while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
        match tokio::time::timeout(left, res.chunk()).await {
            Ok(Ok(Some(chunk))) => got.push_str(&String::from_utf8_lossy(&chunk)),
            _ => break,
        }
    }
    assert!(!got.contains("probe after removal"), "a removed person still got: {got}");
}

/// The owner, 2026-12-23 (D-337): "in this log view, we don't really see any data or specifics",
/// "and also for targets, lets make them into a link so i can click it".
#[tokio::test]
async fn an_open_entry_shows_what_was_sent_and_what_changed() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("lumen")).await;
    let session = mcp_session(&s, &token).await;
    let call = async |name: &str, args: Value| {
        // (Changes are told apart by the millisecond.)
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
        mcp_tool(&s, &token, &session, name, args).await
    };
    assert!(call("add_milestone", json!({"name": "M1", "title": "Lamps"})).await.0);
    let secret = crate::util::new_secret("af_prj_");
    let (ok, r) = call(
        "add_tasks",
        json!({"milestone": "M1", "tasks": [{"title": "Dim <slowly>", "estimate": "1 h", "body": format!("with {secret}")}]}),
    )
    .await;
    assert!(ok, "{r}");
    let id = r["ids"][0].as_str().unwrap().to_owned();
    let long = "It fades now, one step after another. ".repeat(20);
    assert!(call("update_task", json!({"id": id, "state": "doing", "estimate": "2 h", "note": long})).await.0);
    assert!(call("find_records", json!({"kind": "task", "text": "dim"})).await.0);
    let (ok, why) = call("update_task", json!({"id": id, "state": "blocked"})).await;
    assert!(!ok);
    assert!(!call("update_task", json!({"id": "T-99", "state": "done"})).await.0);

    let cookie = s.owner_cookie().await;
    let entry = async |q: &str| {
        let page = owner_page(&s, &cookie, &format!("/log?q={q}")).await;
        let row = page.split("<li class=\"lrow").nth(1).unwrap_or_else(|| panic!("no row for {q}")).to_owned();
        row.split("</li>").next().unwrap().to_owned()
    };
    // A change: before and after, the target as a link with its title and state, a long note folded.
    let e = entry("severity:info+action:write+target:lumen/t-1").await;
    assert!(
        e.contains(
            "<a class=\"mono\" href=\"/p/lumen/T-1\">lumen/T-1</a> <span class=\"lttl\">Dim &#60;slowly&#62;</span>"
        ),
        "{e}"
    );
    assert!(e.contains("What changed") && !e.contains("What it sent"), "{e}");
    assert!(e.contains("<dt>State</dt><dd><del>To do</del>") && e.contains("</span>In progress"), "{e}");
    assert!(e.contains("<dt>Estimate</dt><dd><del>1 h</del>") && e.contains("</span>2 h"), "{e}");
    assert!(e.contains("<dt>Note</dt><dd><details class=\"longtext\">"), "{e}");
    assert!(e.contains("<dt>Took</dt>") && e.contains("In progress</span></dd>"), "{e}");
    // A search: what was sent and how much came back.
    let e = entry("find_records").await;
    assert!(e.contains("What it sent") && e.contains("<dt>text</dt><dd class=\"mono\">dim</dd>"), "{e}");
    assert!(
        e.contains("<dt>kind</dt><dd class=\"mono\">task</dd>") && e.contains("<dt>Answer</dt><dd>1 record, "),
        "{e}"
    );
    // Refused: the reason, what was sent, and the record it named.
    let e = entry("severity:warn+blocked").await;
    let why = why.as_str().unwrap().split(['"', '\'', '<']).next().unwrap().to_owned();
    assert!(e.contains("<p class=\"notice warn\">") && e.contains(&why), "{why}: {e}");
    assert!(e.contains("What it sent") && e.contains("href=\"/p/lumen/T-1\""), "{e}");
    // One that isn't there is named, without a link.
    let e = entry("severity:warn+target:lumen/T-99").await;
    assert!(e.contains("<dd class=\"mono\">lumen/T-99</dd>") && !e.contains("/p/lumen/T-99"), "{e}");
    // A step's call links to the step, and what it sent holds no token.
    let e = entry("target:lumen/m1+-action:read").await;
    assert!(e.contains("Open the milestone") && e.contains("/p/lumen/steps/") && e.contains(">lumen/M1</a>"), "{e}");
    let kept: Vec<String> = s.db.run(async |c| q!("SELECT coalesce(detail, '') FROM log").col(c).await).await.unwrap();
    assert!(kept.iter().any(|d| d.contains("Dim <slowly>")) && !kept.iter().any(|d| d.contains(&secret)));

    // An entry from before calls were kept: what changed still comes from the record's history.
    s.db.run(async |c| q!("UPDATE log SET detail = NULL, duration_ms = NULL").exec(c).await).await.unwrap();
    let e = entry("severity:info+action:write+target:lumen/t-1").await;
    assert!(e.contains("What changed") && e.contains("<del>To do</del>") && !e.contains("<dt>Took</dt>"), "{e}");
    let e = entry("find_records").await;
    assert!(!e.contains("What it sent") && e.contains("class=\"lcols one\""), "{e}");
}
