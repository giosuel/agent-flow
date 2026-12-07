//! Records over MCP and on the pages: tasks, steps, questions and decisions.

use super::*;

#[tokio::test]
async fn an_agent_runs_its_project_over_mcp() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let other = s.token(TokenKind::Project, Some("imaginarium")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };

    let (ok, hello) =
        call("hello", json!({"session": "Vinculum", "machine": "giosuel.ch", "model": "Opus 5.5", "effort": "high"}))
            .await;
    assert!(ok, "{hello}");
    assert_eq!(hello["project"]["agent"]["online"], true);

    assert!(call("add_milestone", json!({"name": "M4", "title": "Keybinds"})).await.0);
    assert!(call("add_milestone", json!({"name": "K1", "title": "Read binds", "step_of": "M4"})).await.0);
    let (ok, t) = call("add_task", json!({"title": "Record a bind", "milestone": "K1", "estimate": "2 h"})).await;
    assert!(ok, "{t}");
    assert_eq!(t["id"], "vinculum/T-1");
    let (ok, t) = call("update_task", json!({"id": "T-1", "state": "doing"})).await;
    assert!(ok && t["state"] == "doing", "{t}");
    let (ok, err) = call("update_task", json!({"id": "T-1", "state": "finished"})).await;
    assert!(!ok && err.as_str().unwrap().contains("todo, doing"), "{err}");

    let (ok, q) = call(
        "ask_question",
        json!({"title": "Tabs A or B?", "options": [{"title": "A"}, {"title": "B"}], "recommended": 1, "blocks": ["T-1"]}),
    )
    .await;
    assert!(ok, "{q}");
    assert_eq!(q["id"], "vinculum/Q-1");
    assert!(!call("ask_question", json!({"title": "x", "options": [{"title": "A"}], "recommended": 2})).await.0);

    let (ok, d) = call(
        "record_decision",
        json!({"title": "Tabs on the left", "owner_words": "A, the vertical list", "source": "owner", "answers": "Q-1"}),
    )
    .await;
    assert!(ok, "{d}");
    let (ok, d2) = call(
        "record_decision",
        json!({"title": "Tabs on top after all", "owner_words": "B", "source": "relayed by Viber Consultant", "supersedes": "D-1"}),
    )
    .await;
    assert!(ok, "{d2}");
    let (_, rec) = call("get_record", json!({"id": "D-1"})).await;
    assert_eq!(rec["state"], "replaced");
    assert!(rec["links"].as_array().unwrap().iter().any(|l| l["relation"] == "Replaced by"));

    let (_, found) = call("find_records", json!({"kind": "task", "milestone": "M4"})).await;
    assert_eq!(found["count"], 1, "steps count as their milestone");
    // A replaced decision is out of the default reads; include_closed brings it.
    let (_, found) = call("find_records", json!({"project": "all", "kind": "decision", "text": "vertical"})).await;
    assert_eq!(found["count"], 0, "{found}");
    let (_, found) =
        call("find_records", json!({"project": "all", "kind": "decision", "text": "vertical", "include_closed": true}))
            .await;
    assert_eq!(found["records"][0]["id"], "vinculum/D-1");

    // Another project's agent can read but not change.
    let other_sess = mcp_session(&s, &other).await;
    let (ok, _) = mcp_tool(&s, &other, &other_sess, "get_record", json!({"id": "vinculum/T-1"})).await;
    assert!(ok);
    let (ok, err) =
        mcp_tool(&s, &other, &other_sess, "update_task", json!({"id": "vinculum/T-1", "state": "done"})).await;
    assert!(!ok && err.as_str().unwrap().contains("only your own project"), "{err}");
    let (ok, _) =
        mcp_tool(&s, &other, &other_sess, "add_milestone", json!({"project": "vinculum", "name": "M9", "title": "x"}))
            .await;
    assert!(!ok);
    // A device token only reads.
    let device = s.token(TokenKind::Device, None).await;
    let dev_sess = mcp_session(&s, &device).await;
    let (ok, _) = mcp_tool(&s, &device, &dev_sess, "project_info", json!({"project": "vinculum"})).await;
    assert!(ok);
    let (ok, _) =
        mcp_tool(&s, &device, &dev_sess, "update_project", json!({"project": "vinculum", "description": "x"})).await;
    assert!(!ok);
    // Refusals are logged as warnings.
    assert!(s.log_summaries().await.iter().any(|l| l.starts_with("update_task refused")));
}

#[tokio::test]
async fn a_question_without_options_is_answered_in_a_text_box() {
    // The owner, 2026-11-25 (D-287): "sometimes a question has no answers, so a text box there
    // would be appropriate instead".
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    mcp_tool(&s, &token, &sess, "ask_question", json!({"title": "Which port?"})).await;
    let cookie = s.owner_cookie().await;
    let overview = owner_page(&s, &cookie, "/p/vinculum").await;
    assert!(overview.contains(r#"<textarea id="qw-Q-1" name="words" rows="4""#), "{overview}");
    assert!(!overview.contains("No options"), "{overview}");
    let tab = owner_page(&s, &cookie, "/p/vinculum?tab=questions").await;
    assert!(tab.contains(r#"<textarea id="dqw-Q-1" name="words""#), "{tab}");
    let page = owner_page(&s, &cookie, "/p/vinculum/Q-1").await;
    assert!(page.contains(r#"<textarea id="words" name="words""#), "{page}");
    // The words are the answer.
    let res = s
        .http
        .post(s.url("/p/vinculum/Q-1/answer"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("words", "8990"), ("next", "/p/vinculum?answered=Q-1")])
        .send()
        .await
        .unwrap();
    assert!(res.status().is_redirection() || res.status().is_success(), "{}", res.status());
    let q = owner_page(&s, &cookie, "/p/vinculum/Q-1").await;
    assert!(q.contains("8990") && !q.contains(r#"name="words""#), "{q}");
}

#[tokio::test]
async fn the_owner_answers_on_the_page_and_the_agent_reads_it() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    mcp_tool(
        &s,
        &token,
        &sess,
        "ask_question",
        json!({"title": "A or B?", "options": [{"title": "A"}, {"title": "B"}]}),
    )
    .await;

    // Pages render for the owner, and a token can't answer.
    let cookie = s.owner_cookie().await;
    for path in [
        "/projects",
        "/p/vinculum",
        "/p/vinculum/plan/none",
        "/p/vinculum/plan",
        "/p/vinculum?tab=questions",
        "/p/vinculum/Q-1",
    ] {
        let res = s.http.get(s.url(path)).header(COOKIE, &cookie).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
    }
    assert_eq!(
        s.http.get(s.url("/p/nope")).header(COOKIE, &cookie).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        s.http.get(s.url("/p/vinculum/Q-9")).header(COOKIE, &cookie).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let res =
        s.http.post(s.url("/p/vinculum/Q-1/answer")).bearer_auth(&token).form(&[("option", "1")]).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    let res = s
        .http
        .post(s.url("/p/vinculum/Q-1/answer"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("option", "2"), ("words", "B, smaller")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.headers()[LOCATION], "/p/vinculum/Q-1?error=both", "an option or own words, not both");
    let page = s.http.get(s.url("/p/vinculum/Q-1?error=both")).header(COOKIE, &cookie).send().await.unwrap();
    let page = page.text().await.unwrap();
    assert!(page.contains("not both"));
    // Sent from the question's page (or its dialog), the answer goes back to the project, not the
    // Dashboard (09-9).
    assert!(page.contains(r#"name="next" value="/p/vinculum?answered=Q-1""#), "{page}");
    let res = s
        .http
        .post(s.url("/p/vinculum/Q-1/answer"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("option", "2"), ("words", ""), ("next", "//evil.example")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers()[LOCATION], "/?answered=vinculum/Q-1", "no open redirects; back to the Dashboard");

    let (_, q) = mcp_tool(&s, &token, &sess, "get_record", json!({"id": "Q-1"})).await;
    assert_eq!((q["state"].as_str(), q["data"]["answer_option"].as_u64()), (Some("answered"), Some(2)));
    // With none waiting, the Questions tab says so at its top (D-249), above the decision it made.
    let tab = owner_page(&s, &cookie, "/p/vinculum?tab=questions").await;
    let (none, decided) = (tab.find("No open questions.").unwrap(), tab.find("<span>answers Q-1</span>").unwrap());
    assert!(none < decided && !tab.contains("Waiting on you"), "{tab}");
    // The tab is the page's title; the project's name is the overview's.
    assert!(tab.contains("<h1>Questions</h1>"), "{tab}");
    // The overview's title is Overview too (D-281); the project's name is in the switcher and the path.
    let overview = owner_page(&s, &cookie, "/p/vinculum").await;
    assert!(overview.contains("<h1>Overview</h1>") && overview.contains("<title>Overview · "), "{overview}");
    // Answering twice goes back to the question with the reason.
    let res = s
        .http
        .post(s.url("/p/vinculum/Q-1/answer"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("option", "1")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.headers()[LOCATION], "/p/vinculum/Q-1?error=answered");
    let page = s.http.get(s.url("/p/vinculum/Q-1?error=answered")).header(COOKIE, &cookie).send().await.unwrap();
    assert!(page.text().await.unwrap().contains("This question was already answered."));
}

#[tokio::test]
async fn an_agent_waits_for_the_owners_answer() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    mcp_tool(
        &s,
        &token,
        &sess,
        "ask_question",
        json!({"title": "A or B?", "options": [{"title": "A"}, {"title": "B"}]}),
    )
    .await;

    // Nothing yet: the wait times out empty.
    let r: Value =
        s.http.get(s.url("/api/wait?timeout=1")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(r["timed_out"], true);

    let waiter = {
        let (http, url, token) = (s.http.clone(), s.url("/api/wait?timeout=30&record=Q-1"), token.clone());
        tokio::spawn(
            async move { http.get(url).bearer_auth(token).send().await.unwrap().json::<Value>().await.unwrap() },
        )
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let cookie = s.owner_cookie().await;
    s.http
        .post(s.url("/p/vinculum/Q-1/answer"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("option", "2")])
        .send()
        .await
        .unwrap();
    let r = tokio::time::timeout(std::time::Duration::from_secs(10), waiter).await.unwrap().unwrap();
    let what = r["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["what"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(what.contains("Owner answered Q-1: 2: B"), "{what}");

    // Read now: since_last_check has nothing new, and the owner's token can't wait.
    let (_, r) = mcp_tool(&s, &token, &sess, "since_last_check", json!({})).await;
    assert_eq!(r["events"].as_array().unwrap_or_else(|| panic!("{r}")).len(), 0, "{r}");
    let res = s.http.get(s.url("/api/wait?timeout=1")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

/// The owner, 2026-11-19 (D-228–D-230): a subagent's model shows in Conversations, a note it
/// uploaded is tagged as its, and record ids in its report link to them.
#[tokio::test]
async fn a_subagents_model_note_and_links_show() {
    use crate::sessionlog::{Found, Msg, SubagentInfo, Who};
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let now = crate::util::now_ms();
    // Its transcript: it runs on Fable, uploads handover.md, and reports back naming N-1.
    s.state
        .db
        .call(move |c| {
            let pid: i64 = c.query_row("SELECT id FROM projects WHERE slug = 'vinculum'", [], |r| r.get(0))?;
            let found = Found {
                subagent: Some(SubagentInfo {
                    id: "a1b2c3".into(),
                    parent_session: "s1".into(),
                    description: "Inspector handover".into(),
                    agent_type: "code-review".into(),
                }),
                first_at: Some(now),
                model: Some("claude-fable-5-2".into()),
                note_calls: vec![(now, "handover.md".into())],
                msgs: vec![Msg {
                    at: now,
                    from: Who::Me,
                    to: Who::Parent,
                    body: "Done; the handover is in N-1.".into(),
                }],
                ..Default::default()
            };
            crate::sessionlog::sync::store(
                c,
                &found,
                "a1b2c3",
                "-home-viber-vinculum",
                "/home/viber/vinculum",
                Some(pid),
            )?;
            Ok(())
        })
        .await
        .unwrap();
    // The upload comes after the call was seen; it's tagged when it arrives.
    let res = s
        .http
        .post(s.url("/api/notes?name=Handover&category=handover&filename=handover.md"))
        .bearer_auth(&token)
        .body(&b"# Handover"[..])
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "{}", res.text().await.unwrap());
    let cookie = s.owner_cookie().await;
    let note = owner_page(&s, &cookie, "/p/vinculum/N-1").await;
    assert!(note.contains("its subagent · code-review · Fable 5.2"), "{note}");
    assert!(note.contains("s subagent · "), "its History says who: {note}");
    let notes = owner_page(&s, &cookie, "/p/vinculum?tab=notes").await;
    assert!(notes.contains(r#"<span class="chip info""#), "{notes}");
    let conv = owner_page(&s, &cookie, "/conversations?kind=sub").await;
    assert!(conv.contains(r#"<span class="tag line">Fable 5.2</span>"#), "{conv}");
    // The id links to the note, which exists (D-271); its title shows on hover.
    assert!(conv.contains(r#"<a href="/p/vinculum/N-1" title="Handover">N-1</a>"#), "{conv}");
}

#[tokio::test]
async fn steps_run_on_batches_blocks_and_conclusions() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };
    assert!(call("add_milestone", json!({"name": "M4", "title": "Keybinds"})).await.0);
    assert!(call("add_milestone", json!({"name": "K1", "title": "Read binds", "step_of": "M4"})).await.0);
    assert!(call("add_milestone", json!({"name": "K2", "title": "Write binds", "step_of": "M4"})).await.0);
    // All or nothing, every problem listed.
    let (ok, err) = call(
        "add_tasks",
        json!({"milestone": "K1", "tasks": [
        {"title": "Parse", "estimate": "2 h"}, {"title": "Store"}, {"title": "Skip me", "state": "skipped"}]}),
    )
    .await;
    assert!(!ok, "{err}");
    let err = err.as_str().unwrap();
    assert!(err.contains("#2: needs an estimate") && err.contains("#3: needs a reason"), "{err}");
    let (ok, r) = call(
        "add_tasks",
        json!({"milestone": "K1", "tasks": [
        {"title": "Parse", "estimate": "2 h", "branch": "feat/binds"},
        {"title": "Store", "estimate": "40 min"},
        {"title": "Rename the module", "state": "skipped", "reason": "churn", "importance": "low"}]}),
    )
    .await;
    assert!(ok, "{r}");
    assert_eq!(r["ids"], json!(["T-1", "T-2", "T-3"]));
    // Order, then doing starts the step; one call moves two.
    let (ok, o) = call("order_tasks", json!({"milestone": "K1", "ids": ["T-2"]})).await;
    assert!(ok && o["order"] == json!(["T-2", "T-1", "T-3"]), "{o}");
    let (ok, u) = call("update_task", json!({"ids": ["T-1", "T-2"], "state": "doing"})).await;
    assert!(ok, "{u}");
    assert_eq!(u["started"], json!(["K1", "M4"]));
    // "Working on" comes from the tasks in doing until the agent says more.
    let ov = s
        .http
        .get(s.url("/p/vinculum"))
        .header(COOKIE, s.owner_cookie().await)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(ov.contains("doing T-2 Store (+1)"), "{ov}");
    // Added once the step is under way: found, unless said.
    let (ok, t) = call("add_task", json!({"milestone": "K1", "title": "Wider drop zone", "estimate": "30 min", "source": "owner_feedback", "source_ref": "B-3"})).await;
    assert!(ok, "{t}");
    // A question blocks T-4; hello says so; the answer unblocks it.
    assert!(!call("update_task", json!({"id": "T-4", "state": "blocked"})).await.0);
    let (ok, q) = call("ask_question", json!({"title": "Wide or narrow?", "blocks": ["T-4"]})).await;
    assert!(ok, "{q}");
    let (_, hello) = call("hello", json!({"session": "V", "machine": "m", "model": "o", "effort": "h"})).await;
    let k1 = hello["where"].as_array().unwrap().iter().find(|w| w["step"] == "K1").cloned().unwrap();
    assert_eq!(k1["blocked"][0]["by"], "Q-1");
    assert_eq!(k1["doing"].as_array().unwrap().len(), 2);
    // The overview's board shows the block; the step, opened from the step bar, the rest.
    let cookie = s.owner_cookie().await;
    let overview = owner_page(&s, &cookie, "/p/vinculum/plan/M4?step=K1").await;
    assert!(overview.contains("blocked by Q-1"), "{overview}");
    let step = owner_page(&s, &cookie, &step_bar_link(&overview)).await;
    assert!(step.contains("added · your feedback · from B-3") && step.contains("skipped: churn"), "{step}");
    // Concluding needs the open tasks dealt with.
    let (ok, err) = call("conclude_step", json!({"step": "K1", "summary": "Binds are read."})).await;
    assert!(!ok && err.as_str().unwrap().contains("still has open tasks"), "{err}");
    let (ok, c) =
        call("conclude_step", json!({"step": "K1", "summary": "Binds are read.", "move_open_to": "K2"})).await;
    assert!(ok, "{c}");
    assert_eq!(c["moved"].as_array().unwrap().len(), 3);
    assert!(!call("add_task", json!({"milestone": "K1", "title": "Late", "estimate": "1 h"})).await.0);
    // History brought in: done tasks may go into a concluded step, without estimates; the step
    // and milestone keep their real dates and summary.
    let (ok, r) =
        call("add_tasks", json!({"milestone": "K1", "tasks": [{"title": "Old work", "state": "done"}]})).await;
    assert!(ok, "{r}");
    let (ok, r) = call(
        "update_milestone",
        json!({"milestone": "K1", "started_at": "2026-10-14", "closed_at": "2026-10-20 18:00", "summary": "Imported."}),
    )
    .await;
    assert!(ok, "{r}");
    assert!(
        !call("update_milestone", json!({"milestone": "K2", "closed_at": "2026-10-20"})).await.0,
        "only a closed one"
    );
    assert!(
        !call("update_milestone", json!({"milestone": "K1", "started_at": "2099-01-01"})).await.0,
        "not in the future"
    );
    // A parked task may have no milestone; nothing else may.
    let (ok, r) = call("add_task", json!({"title": "Windows parity", "state": "parked", "estimate": "2 d"})).await;
    assert!(ok, "{r}");
    assert!(!call("add_task", json!({"title": "Loose", "estimate": "1 h"})).await.0);
    let plan = owner_page(&s, &cookie, "/p/vinculum/plan").await;
    assert!(plan.contains("Without a milestone") && plan.contains("/p/vinculum/plan/none"), "a row of its own");
    let loose = owner_page(&s, &cookie, "/p/vinculum/plan/none").await;
    assert!(loose.contains("Without a milestone") && loose.contains("Windows parity"), "{loose}");
    assert!(!loose.contains("data-srail"), "no steps, no rail");
    // A review is a step: reviewers and commit, findings ranked, one skipped.
    assert!(
        !call(
            "add_milestone",
            json!({"name": "R1", "title": "Review", "review": {"reviewers": ["UX"], "commit": "abc1234"}})
        )
        .await
        .0
    );
    let (ok, r) = call("add_milestone", json!({"name": "K9", "title": "End-of-M4 review", "step_of": "M4",
        "review": {"reviewers": ["correctness", "UX"], "commit": "abc1234", "owner_words": "rate the issues by importance"}})).await;
    assert!(ok, "{r}");
    let (ok, r) = call("add_tasks", json!({"milestone": "K9", "tasks": [
        {"title": "Low thing", "estimate": "20 min", "source": "review", "importance": "low"},
        {"title": "Big thing", "estimate": "2 h", "source": "review", "importance": "high"},
        {"title": "Churn", "state": "skipped", "reason": "no behaviour change", "importance": "low", "source": "review"}]})).await;
    assert!(ok, "{r}");
    let overview = owner_page(&s, &cookie, "/p/vinculum/plan/M4?step=K9").await;
    assert!(overview.contains("End-of-M4 review"), "{overview}");
    let page = owner_page(&s, &cookie, &step_bar_link(&overview)).await;
    assert!(page.contains("abc1234"), "{page}");
    assert!(page.contains("Findings, by importance") && page.contains("rate the issues by importance"), "{page}");
    assert!(page.find("Big thing").unwrap() < page.find("Low thing").unwrap(), "high first");
    assert!(page.contains("skipped: no behaviour change"));
}

#[tokio::test]
async fn answers_make_scoped_decisions_and_releases_bring_their_tag_button() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };
    assert!(call("add_milestone", json!({"name": "M4", "title": "Keybinds"})).await.0);
    assert!(call("add_task", json!({"title": "Sidebar", "milestone": "M4", "estimate": "1 h"})).await.0);
    // No active milestone: project-wide by default.
    let (ok, q) = call("ask_question", json!({"title": "Port 8990?"})).await;
    assert!(ok && q["scope"] == "project", "{q}");
    assert!(call("update_milestone", json!({"milestone": "M4", "state": "active"})).await.0);
    let (ok, q) = call("ask_question", json!({"title": "List or grid?", "options": [{"title": "A list"}, {"title": "A grid"}], "recommended": 1, "blocks": ["T-1"]})).await;
    assert!(ok && q["scope"] == "M4" && q["id"] == "vinculum/Q-2", "{q}");
    // Answered in chat: one call answers, unblocks and records the decision in the question's scope.
    let (ok, r) = call("answer_question", json!({"id": "Q-2", "owner_words": "lets go with 1", "option": 1})).await;
    assert!(ok, "{r}");
    assert!(r["state"] == "answered" && r["scope"] == "M4", "{r}");
    let (_, d) = call("get_record", json!({"id": r["decision"].as_str().unwrap()})).await;
    let d = d.to_string();
    assert!(d.contains("List or grid: A list") && d.contains("lets go with 1") && d.contains("owner, in chat"), "{d}");
    let (_, t) = call("get_record", json!({"id": "T-1"})).await;
    assert_eq!(t["state"], "todo", "{t}");
    // record_decision with answers closes an open question too, in its scope.
    let (ok, d) = call(
        "record_decision",
        json!({"title": "8990 it is", "owner_words": "yes", "source": "owner", "answers": "Q-1"}),
    )
    .await;
    assert!(ok, "{d}");
    let (_, q1) = call("get_record", json!({"id": "Q-1"})).await;
    assert_eq!(q1["state"], "answered", "{q1}");
    // Answered on the page: the decision is recorded by itself, and the agent hears it with a
    // reminder to check older decisions.
    assert!(
        call("ask_question", json!({"title": "Tabs or a list?", "options": [{"title": "Tabs"}, {"title": "A list"}]}))
            .await
            .0
    );
    let cookie = s.owner_cookie().await;
    let res = s
        .http
        .post(s.url("/p/vinculum/Q-3/answer"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("option", "2")])
        .send()
        .await
        .unwrap();
    assert!(res.status().is_redirection());
    let decisions = s
        .http
        .get(s.url("/p/vinculum?tab=questions"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(decisions.contains("Tabs or a list: A list") && decisions.contains("M4 · "), "{decisions}");
    let (_, news) = call("since_last_check", json!({})).await;
    let news = news.to_string();
    assert!(
        news.contains("Owner answered Q-3: 2: A list → D-")
            && news.contains("check whether it changes an earlier decision"),
        "{news}"
    );
    // Asked in a chat the owner is having: recorded, but no badge (and no push).
    assert!(!call("ask_question", json!({"title": "Now?", "in_chat": true, "urgent": true})).await.0);
    let before = s.db.call(|c| crate::waiting::sync::count(c)).await.unwrap();
    let (ok, r) = call("ask_question", json!({"title": "Rename it to Atlas?", "in_chat": true})).await;
    assert!(ok, "{r}");
    assert_eq!(s.db.call(|c| crate::waiting::sync::count(c)).await.unwrap(), before);
    let dash = s.http.get(s.url("/")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(dash.contains("Asked in chat") && dash.contains("Rename it to Atlas?"), "{dash}");

    // A cleanup the owner asked for: fix a decision, archive a duplicate, bring it back.
    let (ok, d) = call("record_decision", json!({"title": "Tabs on the left", "owner_words": "paraphrase, from memory: tabs left", "source": "owner", "tags": ["paraphrase"]})).await;
    assert!(ok, "{d}");
    let id = d["id"].as_str().unwrap().to_owned();
    assert!(!call("update_decision", json!({"id": id, "owner_words": "tabs on the left please"})).await.0, "a reason");
    let (ok, r) = call("update_decision", json!({"id": id, "owner_words": "tabs on the left please", "said_at": "2026-11-01", "tags": [], "reason": "owner asked: recover the exact words"})).await;
    assert!(ok && r["changed"] == true, "{r}");
    let (_, got) = call("get_record", json!({"id": id})).await;
    assert!(
        got.to_string().contains("tabs on the left please") && got.to_string().contains("owner asked: recover"),
        "{got}"
    );
    let (ok, r) =
        call("update_decision", json!({"id": id, "state": "archived", "reason": "owner asked: duplicate of D-2"}))
            .await;
    assert!(ok && r["state"] == "archived", "{r}");
    let decisions = s
        .http
        .get(s.url("/p/vinculum?tab=questions"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(decisions.contains("1 archived"), "{decisions}");
    assert!(!call("update_decision", json!({"id": "D-1", "state": "deleted", "reason": "x"})).await.0);
    assert!(
        call("update_decision", json!({"id": id, "state": "current", "reason": "owner: keep it after all"})).await.0
    );

    // A release brings its Push tag button once the project has a repository: GitHub's API makes
    // the tag, so no folder is needed (the project may lie on any machine).
    let (ok, r) = call("add_release", json!({"tag": "v0.0.5-m4", "title": "M4: Keybinds"})).await;
    assert!(ok && r["tag_button"].as_str().unwrap_or("").starts_with("none"), "{r}");
    assert!(call("update_project", json!({"repo": "giosuel/vinculum"})).await.0);
    let (ok, r) = call("add_release", json!({"tag": "v0.0.6-m5", "title": "M5"})).await;
    assert!(ok, "{r}");
    let cmd = r["tag_button"]["command"].as_str().unwrap();
    assert!(
        cmd.contains("repos/giosuel/vinculum/git/ref/heads/main")
            && cmd.contains("-f tag=v0.0.6-m5")
            && cmd.contains("ref=refs/tags/v0.0.6-m5"),
        "{cmd}"
    );
    assert!(!cmd.contains("git push") && !cmd.contains("checkout") && !cmd.contains("cd "), "{cmd}");
    // After a context reset: hello brief leaves out the document and milestones.
    let (_, b) =
        call("hello", json!({"session": "V", "machine": "m", "model": "o", "effort": "h", "brief": true})).await;
    assert!(b.get("doc").is_none() && b.get("milestones").is_none() && b.get("where").is_some(), "{b}");
    assert!(!call("add_release", json!({"tag": "v1; rm -rf ~", "title": "x"})).await.0);
    // Its text can be changed later; its tag can't, and other kinds aren't releases.
    assert!(cmd.contains("msg=$(cat <<'AGENTFLOW_RELEASE_MESSAGE'\nM5\nAGENTFLOW_RELEASE_MESSAGE\n)"), "{cmd}");
    let (ok, u) = call("update_release", json!({"id": r["id"], "body": "Closes M5. Build B-63."})).await;
    assert!(ok, "{u}");
    // The tag carries the title and notes (D-254): new notes, a new Push tag command with them.
    let new_cmd = u["tag_button"]["command"].as_str().unwrap();
    assert!(new_cmd.contains("\nM5\n\nCloses M5. Build B-63.\nAGENTFLOW_RELEASE_MESSAGE\n)"), "{new_cmd}");
    assert!(crate::prs::is_server_command(new_cmd), "the server runs it with its own token");
    let long = "- a line\n".repeat(40);
    assert!(!call("update_release", json!({"id": r["id"], "body": long})).await.0, "the owner reads all of it");
    let (_, got) = call("get_record", json!({"id": r["id"]})).await;
    assert!(got.to_string().contains("Build B-63.") && got.to_string().contains("v0.0.6-m5"), "{got}");
    assert!(!call("update_release", json!({"id": r["id"]})).await.0);
    assert!(!call("update_release", json!({"id": r["id"], "title": " "})).await.0);
    assert!(!call("update_release", json!({"id": "D-1", "body": "x"})).await.0);
    // A question holds a release's tag button until it's answered.
    let rel = r["id"].as_str().unwrap().rsplit('/').next().unwrap().to_owned();
    let (ok, q) =
        call("ask_question", json!({"title": "Tag name: v0.0.6-m5 or v0.1.0?", "blocks": [rel.clone()]})).await;
    assert!(ok, "{q}");
    let page = s
        .http
        .get(s.url(&format!("/p/vinculum/{rel}")))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("waits for the answer to Q-"), "{page}");

    // Batches: decisions (one replacing an earlier one of the same batch), ADRs, to-test items.
    let (ok, r) = call("record_decisions", json!({"decisions": [
        {"title": "Merge commits", "owner_words": "merge, never squash", "source": "owner", "said_at": "2026-10-20"},
        {"title": "Merge commits, branches deleted", "owner_words": "and delete the branches", "source": "owner", "supersedes": "#1"}]})).await;
    assert!(ok, "{r}");
    let first = r["ids"][0].as_str().unwrap().to_owned();
    let (_, old) = call("get_record", json!({"id": first})).await;
    assert_eq!(old["state"], "replaced", "{old}");
    let (ok, err) = call("record_decisions", json!({"decisions": [{"title": "x", "owner_words": "y", "source": "owner"}, {"title": "z", "owner_words": "", "source": "owner"}]})).await;
    assert!(!ok && err.as_str().unwrap().contains("#2"), "{err}");
    assert!(call("add_adrs", json!({"adrs": [{"title": "Rendering", "repo": "giosuel/vinculum", "path": "docs/adr/0001.md"}, {"title": "Storage", "repo": "giosuel/vinculum", "path": "docs/adr/0002.md"}]})).await.0);
    let (ok, r) = call(
        "add_to_tests",
        json!({"items": [{"title": "Import", "category": "Import"}, {"title": "Export", "category": "Export"}]}),
    )
    .await;
    assert!(ok && r["ids"].as_array().unwrap().len() == 2, "{r}");

    // A note on a step; a step made a review later; where for a milestone whose steps are done.
    assert!(call("add_milestone", json!({"name": "R9", "title": "Review", "step_of": "M4"})).await.0);
    assert!(
        !call("update_milestone", json!({"milestone": "R9", "review": {"reports": ["N-1"]}})).await.0,
        "not a review yet"
    );
    assert!(
        call("update_milestone", json!({"milestone": "R9", "review": {"reviewers": ["UX"], "commit": "abc1234"}}))
            .await
            .0
    );
    // Only the reports: the reviewers and commit stay.
    assert!(call("update_milestone", json!({"milestone": "R9", "review": {"reports": ["N-26"]}})).await.0);
    let (_, m) = call("get_milestone", json!({"milestone": "R9"})).await;
    assert!(
        m["review"]["reports"] == json!(["N-26"])
            && m["review"]["reviewers"] == json!(["UX"])
            && m["review"]["commit"] == "abc1234",
        "{m}"
    );
    let (ok, n) = call(
        "add_note",
        json!({"name": "Review report R1", "category": "review report", "text": "Findings…", "record": "R9"}),
    )
    .await;
    assert!(ok, "{n}");
    assert!(!call("add_note", json!({"name": "x", "category": "x", "text": "x", "record": "NOPE"})).await.0);
    let overview = owner_page(&s, &cookie, "/p/vinculum/plan/M4?step=R9").await;
    let step = owner_page(&s, &cookie, &step_bar_link(&overview)).await;
    assert!(step.contains("Reports and notes") && step.contains("Review report R1"), "{step}");
    assert!(call("conclude_step", json!({"step": "R9", "summary": "Reviewed."})).await.0);
    assert!(call("update_milestone", json!({"milestone": "M4", "state": "active"})).await.0);
    let (_, h) =
        call("hello", json!({"session": "V", "machine": "m", "model": "o", "effort": "h", "brief": true})).await;
    let w = h["where"].as_array().unwrap();
    assert!(
        w.iter().any(|x| x["milestone"] == "M4" && x["hint"].as_str().unwrap().contains("every step is concluded")),
        "{h}"
    );
}

#[tokio::test]
async fn agents_can_go_ahead_with_a_default_while_a_question_waits() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("imaginarium")).await;
    let cookie = s.owner_cookie().await;
    let ms = mcp_session(&s, &token).await;
    let ask = |title: &str, going_ahead: bool, recommended: Option<u32>| {
        json!({"title": title, "body": "b", "options": [{"title": "Icons only"}, {"title": "Icons with labels"}],
               "recommended": recommended, "going_ahead": going_ahead})
    };
    let (ok, _) = mcp_tool(&s, &token, &ms, "ask_question", ask("No default", true, None)).await;
    assert!(!ok, "going ahead needs a recommendation");
    let (ok, r) = mcp_tool(&s, &token, &ms, "ask_question", ask("Sidebar labels?", true, Some(2))).await;
    assert!(ok, "{r}");
    let (ok, _) = mcp_tool(&s, &token, &ms, "ask_question", ask("Second one", true, Some(2))).await;
    assert!(ok);
    // Not in the badge; in its own group on the Dashboard; the question's page says so.
    assert_eq!(s.db.call(|c| crate::waiting::sync::count(c)).await.unwrap(), 0);
    let dash = s.http.get(s.url("/")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(
        dash.contains("Going ahead unless you say otherwise") && dash.contains("going ahead with 2: Icons with labels")
    );
    let page =
        s.http.get(s.url("/p/imaginarium/Q-1")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("is going ahead with <strong>2: Icons with labels</strong>"));
    // Confirming the default, and changing the other: the agent hears which.
    for (q, option) in [("Q-1", "2"), ("Q-2", "1")] {
        let res = s
            .http
            .post(s.url(&format!("/p/imaginarium/{q}/answer")))
            .header(COOKIE, &cookie)
            .header(ORIGIN, &s.base)
            .form(&[("option", option)])
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
    }
    let (_, news) = mcp_tool(&s, &token, &ms, "since_last_check", json!({})).await;
    let news = news.to_string();
    assert!(news.contains("Owner confirmed Q-1: keep 2: Icons with labels"), "{news}");
    assert!(
        news.contains(
            "Owner changed Q-2: 1: Icons only (not the default you went ahead with, 2: Icons with labels); switch to it"
        ),
        "{news}"
    );
}

/// The owner, 2026-11-12: agents "freely add/edit/delete(archive)" milestones, steps, tasks,
/// decisions and questions; archived ones stay reachable when asked for.
#[tokio::test]
async fn milestones_steps_and_tasks_are_edited_and_archived_freely() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };
    assert!(call("add_milestone", json!({"name": "P9", "title": "Prep"})).await.0);
    assert!(call("add_milestone", json!({"name": "P10", "title": "More prep"})).await.0);
    for (n, t) in [("P9.3", "Agents"), ("P9.3b", "Batches"), ("P9.3c", "Asking first")] {
        assert!(call("add_milestone", json!({"name": n, "title": t, "step_of": "P9"})).await.0);
    }
    for n in ["P9.3", "P9.3b", "P9.3c"] {
        let (ok, r) =
            call("update_milestone", json!({"milestone": n, "state": "closed", "summary": format!("{n} done.")})).await;
        assert!(ok, "{r}");
    }
    let (ok, r) =
        call("add_tasks", json!({"milestone": "P9.3b", "tasks": [{"title": "Batch API", "state": "done"}]})).await;
    assert!(ok && r["ids"] == json!(["T-1"]), "{r}");
    let (ok, r) =
        call("add_tasks", json!({"milestone": "P9.3c", "tasks": [{"title": "Ask UI", "state": "done"}]})).await;
    assert!(ok && r["ids"] == json!(["T-2"]), "{r}");
    let (ok, n) =
        call("add_note", json!({"name": "Batch log", "category": "log", "text": "ok", "record": "P9.3b"})).await;
    assert!(ok, "{n}");
    // Fold P9.3b into P9.3: a done task with its dates, then the step archived with move_to.
    let (ok, r) = call("add_tasks", json!({"milestone": "P9.3", "tasks": [
        {"title": "P9.3b: Batches", "state": "done", "body": "P9.3b done.", "started_at": "2026-11-09", "done_at": "2026-11-09 18:00"}]})).await;
    assert!(ok, "{r}");
    assert!(!call("add_tasks", json!({"milestone": "P9.3", "tasks": [{"title": "x", "state": "todo", "estimate": "1 h", "done_at": "2026-11-09"}]})).await.0);
    assert!(!call("archive_milestone", json!({"milestone": "P9.3b", "reason": ""})).await.0, "a reason");
    let (ok, d) =
        call("archive_milestone", json!({"milestone": "P9.3b", "move_to": "P9.3", "reason": "folded into P9.3"})).await;
    assert!(ok, "{d}");
    assert_eq!(d["moved"], json!(["T-1", "N-1"]));
    // Without move_to, its tasks are archived with it, and restoring brings them back.
    let (ok, d) = call("archive_milestone", json!({"milestone": "P9.3c", "reason": "not needed"})).await;
    assert!(ok && d["archived_with_it"] == json!(["T-2"]), "{d}");
    let (_, t2) = call("get_record", json!({"id": "T-2"})).await;
    assert_eq!(t2["state"], "archived", "{t2}");
    let (ok, err) = call("update_milestone", json!({"milestone": "P9.3c", "title": "x"})).await;
    assert!(!ok && err.as_str().unwrap().contains("archived"), "{err}");
    let (ok, err) = call("add_milestone", json!({"name": "P9.3c", "title": "Again", "step_of": "P9"})).await;
    assert!(!ok && err.as_str().unwrap().contains("names stay taken"), "archived names stay taken: {err}");
    let (_, found) = call("find_records", json!({"kind": "task", "milestone": "P9"})).await;
    assert_eq!(found["count"], 2, "archived left out: {found}");
    let (_, found) = call("find_records", json!({"kind": "task", "milestone": "P9", "include_archived": true})).await;
    assert_eq!(found["count"], 3, "{found}");
    // An archived step reads back when asked for.
    let (ok, m) = call("get_milestone", json!({"milestone": "P9.3c"})).await;
    assert!(!ok, "{m}");
    let (ok, m) = call("get_milestone", json!({"milestone": "P9.3c", "include_archived": true})).await;
    assert!(
        ok && m["summary"] == "P9.3c done." && m["archived"]["reason"] == "not needed" && m["tasks"][0]["id"] == "T-2",
        "{m}"
    );
    // A concluded step in one call, as history.
    let (ok, m) = call(
        "add_milestone",
        json!({"name": "P9.9", "title": "Old", "step_of": "P9", "state": "closed",
        "started_at": "2026-11-01", "closed_at": "2026-11-02", "summary": "Done long ago."}),
    )
    .await;
    assert!(ok && m["state"] == "closed", "{m}");
    let (_, m) = call("get_milestone", json!({"milestone": "P9.9"})).await;
    assert!(m["closed_at"].as_str().unwrap().starts_with("2026-11-02") && m["summary"] == "Done long ago.", "{m}");
    let (ok, r) = call("restore_milestone", json!({"milestone": "P9.3c"})).await;
    assert!(ok && r["with"] == json!(["T-2"]), "{r}");
    let (_, t2) = call("get_record", json!({"id": "T-2"})).await;
    assert_eq!(t2["state"], "done", "{t2}");
    // Steps and milestones edit freely: reopened, moved to another milestone, summary rewritten.
    assert!(
        call("update_milestone", json!({"milestone": "P9.3", "summary": "Agents drive the app; batches."})).await.0
    );
    let (ok, r) = call("add_task", json!({"milestone": "P10", "title": "Later", "estimate": "1 h"})).await;
    assert!(ok, "{r}");
    assert!(call("update_task", json!({"id": "T-4", "milestone": "P9.3"})).await.0);
    assert!(call("update_milestone", json!({"milestone": "P9.3", "state": "active"})).await.0);
    assert!(call("update_milestone", json!({"milestone": "P9.3", "step_of": "P10"})).await.0);
    // Tasks archive with a reason and come back with any other state.
    assert!(!call("update_task", json!({"id": "T-4", "state": "archived"})).await.0, "a reason");
    let (ok, r) = call("update_task", json!({"id": "T-4", "state": "archived", "note": "a duplicate of T-1"})).await;
    assert!(ok, "{r}");
    let tasks = s
        .http
        .get(s.url("/p/vinculum?tab=tasks"))
        .header(COOKIE, s.owner_cookie().await)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!tasks.contains("Later"), "{tasks}");
    assert!(call("update_task", json!({"id": "T-4", "state": "todo"})).await.0);
    // A milestone takes its steps, tasks and the decisions and questions scoped to it along.
    assert!(call("update_milestone", json!({"milestone": "P10", "state": "active"})).await.0);
    let (ok, d) =
        call("record_decision", json!({"title": "Keep it small", "owner_words": "small", "source": "owner"})).await;
    assert!(ok, "{d}");
    let (ok, d) = call(
        "record_decision",
        json!({"title": "Always ask first", "owner_words": "ask", "source": "owner", "scope": "project"}),
    )
    .await;
    assert!(ok, "{d}");
    let (ok, a) = call("archive_milestone", json!({"milestone": "P10", "reason": "dropped"})).await;
    assert!(ok, "{a}");
    assert_eq!(a["steps"], json!(["P9.3"]));
    assert!(a["archived_with_it"].as_array().unwrap().iter().any(|x| x == "D-1"), "{a}");
    let (_, d2) = call("get_record", json!({"id": "D-2"})).await;
    assert_eq!(d2["state"], "current", "project-wide stays: {d2}");
    assert!(!call("restore_milestone", json!({"milestone": "P9.3"})).await.0, "restore its milestone");
    let (ok, r) = call("restore_milestone", json!({"milestone": "P10"})).await;
    assert!(ok, "{r}");
    let (_, d1) = call("get_record", json!({"id": "D-1"})).await;
    assert_eq!(d1["state"], "current", "{d1}");
    let log: String = s
        .state
        .db
        .call(|c| {
            Ok(c.query_row("SELECT group_concat(summary, ' | ') FROM events WHERE kind LIKE 'milestone.%'", [], |r| {
                r.get(0)
            })?)
        })
        .await
        .unwrap();
    assert!(log.contains("Step P9.3b archived (Batches): folded into P9.3; moved to P9.3: T-1, N-1"), "{log}");
}

/// Scopes (the owner, 2026-11-12, and Imaginarium's review): defaults, changing them, batches,
/// what agents see by default, news in replies and again.
#[tokio::test]
async fn questions_and_decisions_have_scopes() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };
    let hello = json!({"session": "V", "machine": "m", "model": "o", "effort": "h"});
    assert!(call("hello", hello.clone()).await.0);
    for (n, t) in [("M8", "Done"), ("P9", "Prep"), ("M9", "Next")] {
        assert!(call("add_milestone", json!({"name": n, "title": t})).await.0);
    }
    assert!(call("add_milestone", json!({"name": "P9.1", "title": "Step", "step_of": "P9"})).await.0);
    assert!(call("add_milestone", json!({"name": "M9.1", "title": "Step", "step_of": "M9"})).await.0);
    assert!(call("update_milestone", json!({"milestone": "P9", "state": "active"})).await.0);
    assert!(call("update_milestone", json!({"milestone": "M9", "state": "active"})).await.0);
    // Two active: the one whose step has a task in doing.
    assert!(
        call("add_task", json!({"milestone": "P9.1", "title": "Work", "estimate": "1 h", "state": "doing"})).await.0
    );
    let (_, q) = call("ask_question", json!({"title": "Which?"})).await;
    assert_eq!(q["scope"], "P9", "{q}");
    // A step names its milestone; "project"; a planned milestone.
    let (_, q) = call("ask_question", json!({"title": "Step?", "scope": "M9.1"})).await;
    assert_eq!(q["scope"], "M9");
    let (_, q) = call("ask_question", json!({"title": "Everywhere?", "scope": "project", "related": ["D-9"]})).await;
    assert!(q.as_str().is_some_and(|e| e.contains("D-9")), "related must be decisions: {q}");
    let (ok, d) =
        call("record_decision", json!({"title": "Old rule", "owner_words": "old", "source": "owner", "scope": "M8"}))
            .await;
    assert!(ok, "{d}");
    let (ok, q) = call("ask_question", json!({"title": "Everywhere?", "scope": "project", "related": ["D-1"]})).await;
    assert!(ok && q["scope"] == "project", "{q}");
    // Questions: scope changed, several at once; archived ones unblock and come back.
    let (ok, r) = call("update_question", json!({"ids": ["Q-1", "Q-2"], "scope": "M9", "reason": "about M9"})).await;
    assert!(ok && r["questions"].as_array().unwrap().iter().all(|q| q["scope"] == "M9"), "{r}");
    let (ok, q4) = call("ask_question", json!({"title": "Block?", "blocks": ["T-1"]})).await;
    assert!(ok, "{q4}");
    let (ok, r) = call("update_question", json!({"id": "Q-4", "state": "archived", "reason": "not needed"})).await;
    assert!(ok && r["state"] == "archived", "{r}");
    let (_, t1) = call("get_record", json!({"id": "T-1"})).await;
    assert_eq!(t1["state"], "todo", "archiving unblocks: {t1}");
    let (ok, r) = call("update_question", json!({"id": "Q-4", "state": "open", "reason": "needed after all"})).await;
    assert!(ok && r["state"] == "open", "{r}");
    // The agent moves a question to another scope, not the owner (2026-11-25, D-288): its page
    // only says where the decision goes.
    let (ok, r) = call("update_question", json!({"id": "Q-3", "scope": "M9", "reason": "about M9"})).await;
    assert!(ok && r["scope"] == "M9", "{r}");
    let cookie = s.owner_cookie().await;
    let page = s.http.get(s.url("/p/vinculum/Q-3")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("Scope: M9 · ") && !page.contains(r#"name="scope""#), "{page}");
    let res = s
        .http
        .post(s.url("/p/vinculum/Q-3/scope"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("scope", "project")])
        .send()
        .await
        .unwrap();
    assert!(!res.status().is_success() && !res.status().is_redirection(), "{}", res.status());
    let res = s
        .http
        .post(s.url("/p/vinculum/Q-3/answer"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("words", "yes, everywhere")])
        .send()
        .await
        .unwrap();
    assert!(res.status().is_redirection());
    // News comes in the next write call's reply, once; again shows it again.
    let (ok, r) = call("add_note", json!({"name": "n", "category": "log", "text": "x"})).await;
    assert!(ok, "{r}");
    let news = r["news"].to_string();
    assert!(news.contains("Owner answered Q-3") && news.contains("(M9)"), "{r}");
    let (_, again) = call("since_last_check", json!({})).await;
    assert_eq!(again["events"].as_array().unwrap().len(), 0, "{again}");
    let (_, again) = call("since_last_check", json!({"again": "1h"})).await;
    assert!(again.to_string().contains("Owner answered Q-3"), "{again}");
    let res = s.http.get(s.url("/api/news?again=60")).bearer_auth(&token).send().await.unwrap();
    assert!(res.text().await.unwrap().contains("Owner answered Q-3"));
    // Decisions: several re-scoped at once, promoted, replaced.
    let (ok, d) =
        call("record_decision", json!({"title": "New rule", "owner_words": "new", "source": "owner", "scope": "M8"}))
            .await;
    assert!(ok, "{d}");
    let new_id = d["id"].as_str().unwrap().to_owned();
    let (ok, r) =
        call("update_decision", json!({"ids": ["D-1", new_id.clone()], "scope": "M9", "reason": "about M9"})).await;
    assert!(ok && r["decisions"].as_array().unwrap().len() == 2, "{r}");
    let (ok, r) =
        call("update_decision", json!({"id": "D-1", "replaced_by": new_id.clone(), "reason": "the owner changed it"}))
            .await;
    assert!(ok && r["state"] == "replaced", "{r}");
    let (ok, r) =
        call("update_decision", json!({"id": new_id.clone(), "scope": "project", "reason": "holds everywhere"})).await;
    assert!(ok && r["scope"] == "project", "{r}");
    // Default reads: project-wide and open milestones' decisions; closed and replaced need a flag.
    let (ok, d) =
        call("record_decision", json!({"title": "M8 thing", "owner_words": "m8", "source": "owner", "scope": "M8"}))
            .await;
    assert!(ok, "{d}");
    assert!(call("update_milestone", json!({"milestone": "M8", "state": "closed"})).await.0);
    let (_, found) = call("find_records", json!({"kind": "decision"})).await;
    let ids: Vec<String> =
        found["records"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect();
    let m8_thing = d["id"].as_str().unwrap().to_owned();
    assert!(!ids.contains(&"vinculum/D-1".to_owned()) && !ids.contains(&m8_thing), "{found}");
    let (_, found) = call("find_records", json!({"kind": "decision", "include_closed": true})).await;
    assert_eq!(found["count"], ids.len() + 2, "{found}");
    // Pages: count is the page, total all of them; compact leaves the quotes out.
    let (_, page) = call(
        "find_records",
        json!({"kind": "decision", "include_closed": true, "limit": 1, "offset": 1, "compact": true}),
    )
    .await;
    assert!(page["count"] == 1 && page["total"] == ids.len() + 2 && page["more"] == true, "{page}");
    assert!(page["records"][0].get("owner_words").is_none() && page["records"][0]["scope"].is_string(), "{page}");
    // The Decisions tab (M16.1): in force by default; a replaced decision folds under the one that
    // replaced it, a closed milestone's wait under Scope; the filters bring the rest in.
    let short = |id: &str| id.rsplit('/').next().unwrap().to_owned();
    let tab = owner_page(&s, &cookie, "/p/vinculum?tab=questions").await;
    assert!(tab.contains("New rule") && !tab.contains("M8 thing"), "{tab}");
    assert!(tab.contains(r#"class="dec-old""#) && tab.contains(&format!("· replaced by {}", short(&new_id))), "{tab}");
    assert!(tab.contains("Closed milestones") && tab.contains("1 replaced hidden: State"), "{tab}");
    let m8 = owner_page(&s, &cookie, "/p/vinculum?tab=questions&dscope=M8").await;
    assert!(m8.contains("M8 thing") && !m8.contains("New rule"), "{m8}");
    let replaced = owner_page(&s, &cookie, "/p/vinculum?tab=questions&dstate=replaced&dscope=M9").await;
    assert!(replaced.contains(&format!("replaced by {}", short(&new_id))) && !replaced.contains(r#"class="dec-old""#));
    let found = owner_page(&s, &cookie, "/p/vinculum?tab=questions&dq=new+rule").await;
    assert!(found.contains("<mark>New</mark> <mark>rule</mark>") && found.contains(" found</span>"), "{found}");
    // A search looks in the scopes in force and says what it finds in a closed milestone, with a
    // link to the same search there too (2026-12-01: an older decision looked as if nothing matched).
    let older = owner_page(&s, &cookie, "/p/vinculum?tab=questions&dq=m8+thing").await;
    assert!(older.contains("0 found") && !older.contains("Nothing matches."), "{older}");
    assert!(older.contains("Nothing in the scopes in force; 1 in a closed milestone:"), "{older}");
    let end = older.find(">show it</a>").expect("the link to the closed milestone");
    let start = older[..end].rfind("href=\"").unwrap() + 6;
    let href = older[start..end - 1].replace("&#38;", "&");
    assert!(href.contains("dq=m8+thing") && href.contains("dscope=") && href.contains("M8"), "{href}");
    let there = owner_page(&s, &cookie, &href).await;
    assert!(there.contains("<mark>M8</mark> <mark>thing</mark>") && there.contains("1 found"), "{there}");
    assert!(!there.contains("show it</a>"), "{there}");
    // A search that finds something in force says how many more are in closed milestones.
    let d = json!({"title": "Project thing", "owner_words": "pt", "source": "owner", "scope": "project"});
    assert!(call("record_decision", d).await.0);
    let both = owner_page(&s, &cookie, "/p/vinculum?tab=questions&dq=thing").await;
    assert!(both.contains("Project <mark>thing</mark>") && both.contains("1 more in a closed milestone:"), "{both}");
    // A decision that answers a question shows only the question's id, and a search for that id
    // finds it even when its text doesn't name the question (the owner, 2026-12-01).
    let (_, q3) = call("get_record", json!({"id": "Q-3"})).await;
    let links = q3["links"].as_array().unwrap();
    let answer = links.iter().find(|l| l["relation"] == "Answered by").expect("Q-3's decision")["record"].clone();
    let body = json!({"id": answer, "body": "Everywhere.", "reason": "its text doesn't name the question"});
    assert!(call("update_decision", body).await.0);
    let q3 = owner_page(&s, &cookie, "/p/vinculum?tab=questions&dq=q-3&dscope=M9").await;
    assert!(q3.contains("1 found") && q3.contains("<span>answers Q-3</span></a>"), "{q3}");
    // hello lists project-wide decisions since the last session.
    let (_, h) = call("hello", hello).await;
    assert!(h["new_project_decisions"].to_string().contains("New rule"), "{h}");
}

/// `flow hello` for a SessionStart hook: the hello tool's reply over the API, news marked
/// read, the last session details kept when left out; only for a project's agent.
#[tokio::test]
async fn hello_over_the_api_for_a_session_start_hook() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };
    assert!(
        call("hello", json!({"session": "Vinculum", "machine": "giosuel.ch", "model": "Opus", "effort": "high"}))
            .await
            .0
    );
    assert!(call("edit_project_doc", json!({"section": "How to work on it", "text": "- DCO sign-off"})).await.0);
    assert!(
        call(
            "add_milestone",
            json!({"name": "M1", "title": "Done one", "description": "long text", "state": "closed"})
        )
        .await
        .0
    );
    assert!(
        call("add_milestone", json!({"name": "M2", "title": "Now", "description": "what M2 is", "state": "active"}))
            .await
            .0
    );
    let (ok, q) = call("ask_question", json!({"title": "Which?"})).await;
    assert!(ok, "{q}");
    let cookie = s.owner_cookie().await;
    let res = s
        .http
        .post(s.url("/p/vinculum/Q-1/answer"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("words", "this one")])
        .send()
        .await
        .unwrap();
    assert!(res.status().is_redirection());

    let res = s
        .http
        .post(s.url("/api/hello"))
        .bearer_auth(&token)
        .json(&json!({"source": "compact", "model": "Opus 5.5"}))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "{}", res.status());
    let r: Value = res.json().await.unwrap();
    assert!(r["doc"]["text"].as_str().unwrap().contains("DCO sign-off"), "{r}");
    assert!(r["news"].to_string().contains("Owner answered Q-1"), "{r}");
    let text = crate::cli::hello_text(&r, "compact", crate::cli::HelloPart::All);
    assert!(text.starts_with("AgentFlow hello after your context was summarized"), "{text}");
    assert!(text.contains("DCO sign-off") && text.contains("Owner answered Q-1"), "{text}");
    assert!(
        text.contains("- M1 Done one [closed]") && !text.contains("long text") && text.contains("what M2 is"),
        "{text}"
    );
    // The news was marked read; the session's name stayed, the model changed.
    let res = s.http.get(s.url("/api/news")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.json::<Value>().await.unwrap()["events"].as_array().unwrap().len(), 0);
    assert_eq!(r["project"]["agent"]["session"], "Vinculum", "{r}");
    let model: String = s.db.call(|c| Ok(crate::projects::sync::require(c, "vinculum")?.agent.model)).await.unwrap();
    assert_eq!(model, "Opus 5.5");
    // The two parts for hooks: the document alone, then the rest, each under the hook limit.
    let res = s.http.post(s.url("/api/hello")).bearer_auth(&token).json(&json!({"part": "doc"})).send().await.unwrap();
    let d: Value = res.json().await.unwrap();
    assert!(d.get("milestones").is_none() && d["doc"]["text"].as_str().unwrap().contains("DCO"), "{d}");
    let doc = crate::cli::hello_text(&d, "startup", crate::cli::HelloPart::Doc);
    assert!(doc.contains("DCO sign-off") && !doc.contains("=== Milestones"), "{doc}");
    let mut big = r.clone();
    big["doc"]["text"] = "- a rule\n".repeat(3000).into();
    big["recent_events"] = (0..200)
        .map(|i| json!({"at": "2026-11-12T10:00:00Z", "what": format!("event {i} {}", "x".repeat(80)), "by": "x"}))
        .collect();
    let doc = crate::cli::hello_text(&big, "startup", crate::cli::HelloPart::Doc);
    assert!(doc.chars().count() <= crate::cli::HOOK_LIMIT && doc.contains("the document goes on"), "{}", doc.len());
    let rest = crate::cli::hello_text(&big, "startup", crate::cli::HelloPart::NoDoc);
    assert!(rest.chars().count() <= crate::cli::HOOK_LIMIT, "{}", rest.len());
    assert!(
        !rest.contains("a rule")
            && rest.contains("=== Where you are")
            && rest.contains("Owner answered Q-1")
            && rest.contains("what M2 is")
            && rest.contains("cut to fit"),
        "{rest}"
    );
    // Not for the owner.
    let res = s
        .http
        .post(s.url("/api/hello"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert!(!res.status().is_success());
}

/// Every tool's schema is written out in full: no $ref for a client to follow (Imaginarium's
/// didn't see update_milestone's review).
#[tokio::test]
async fn tool_schemas_have_no_refs() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let (_, r) =
        mcp_call(&s, &token, Some(&sess), json!({"jsonrpc": "2.0", "id": 9, "method": "tools/list", "params": {}}))
            .await;
    let tools = r.unwrap()["result"]["tools"].as_array().unwrap().clone();
    assert!(tools.len() > 20);
    for t in &tools {
        let schema = t["inputSchema"].to_string();
        assert!(!schema.contains("$ref"), "{}: {schema}", t["name"]);
    }
    let um = tools.iter().find(|t| t["name"] == "update_milestone").unwrap();
    assert!(um["inputSchema"]["properties"]["review"]["properties"]["reports"].is_object(), "{um}");
}

#[tokio::test]
async fn tasks_on_a_milestone_with_steps_show_on_plan() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    for (name, args) in [
        ("add_milestone", json!({"name": "M4", "title": "Keybinds"})),
        ("add_milestone", json!({"name": "K1", "title": "Read binds", "step_of": "M4"})),
        ("add_task", json!({"milestone": "K1", "title": "Parse binds", "estimate": "1 h"})),
        ("add_task", json!({"milestone": "M4", "title": "Document binds", "estimate": "1 h"})),
    ] {
        let (ok, r) = mcp_tool(&s, &token, &sess, name, args).await;
        assert!(ok, "{name}: {r}");
    }
    let cookie = s.owner_cookie().await;
    // The step's board, and the milestone's own task one entry further down the rail.
    let board = owner_page(&s, &cookie, "/p/vinculum/plan/M4").await;
    assert!(board.contains("Parse binds"), "{board}");
    assert!(board.contains(r#"href="/p/vinculum/plan/M4?step=none""#) && board.contains("Not in a step"), "{board}");
    let own = owner_page(&s, &cookie, "/p/vinculum/plan/M4?step=none").await;
    assert!(own.contains("Document binds"), "{own}");
    // Its page's path opens Plan there.
    let page = owner_page(&s, &cookie, "/p/vinculum/T-2").await;
    assert!(page.contains(r#"href="/p/vinculum/plan/M4?step=none""#), "{page}");
}

/// Withdrawing a question gives back the tasks it blocked, as answering or archiving it does:
/// they stayed blocked by nothing, and the step couldn't be concluded.
#[tokio::test]
async fn withdrawing_a_question_unblocks_its_tasks() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };
    assert!(call("add_milestone", json!({"name": "M1", "title": "Keybinds"})).await.0);
    assert!(call("add_milestone", json!({"name": "K1", "title": "Read binds", "step_of": "M1"})).await.0);
    let (ok, r) = call("add_tasks", json!({"milestone": "K1", "tasks": [{"title": "Parse", "estimate": "1 h"}]})).await;
    assert!(ok, "{r}");
    let (ok, q) = call("ask_question", json!({"title": "Wide or narrow?", "blocks": ["T-1"]})).await;
    assert!(ok, "{q}");
    let (ok, w) = call("withdraw_question", json!({"id": "Q-1", "reason": "found it in the docs"})).await;
    assert!(ok, "{w}");
    let (_, t1) = call("get_record", json!({"id": "T-1"})).await;
    assert_eq!(t1["state"], "todo", "{t1}");
    assert!(call("update_task", json!({"id": "T-1", "state": "done"})).await.0);
    let (ok, c) = call("conclude_step", json!({"step": "K1", "summary": "Binds are read."})).await;
    assert!(ok, "{c}");
}

/// The Decided timeline a page at a time (the owner, 2026-11-27: "there are still very long lists
/// in the app, like the decisions one, can we make that paginated as well?"): 20 a page, newest
/// first, the pager by links in the card's foot; a filter change starts again at the first page.
#[tokio::test]
async fn decisions_come_a_page_at_a_time() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let hello = json!({"session": "V", "machine": "m", "model": "o", "effort": "h"});
    assert!(mcp_tool(&s, &token, &sess, "hello", hello).await.0);
    for i in 1..=45 {
        let d = json!({"title": format!("Rule {i:02}"), "owner_words": "yes", "source": "owner", "scope": "project"});
        let (ok, r) = mcp_tool(&s, &token, &sess, "record_decision", d).await;
        assert!(ok, "{r}");
    }
    let cookie = s.owner_cookie().await;
    let get = |path: &'static str| {
        let (s, cookie) = (&s, cookie.clone());
        async move { s.http.get(s.url(path)).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap() }
    };
    let first = get("/p/vinculum?tab=questions").await;
    assert!(first.contains("Rule 45") && first.contains("Rule 26") && !first.contains("Rule 25"), "{first}");
    assert!(first.contains("1–20 of 45") && first.contains("page 1 of 3"), "{first}");
    assert!(
        first.contains(r#"href="/p/vinculum?tab=questions&#38;dpage=2#decided" title="Older decisions""#),
        "{first}"
    );
    let last = get("/p/vinculum?tab=questions&dpage=3").await;
    assert!(last.contains("41–45 of 45") && last.contains("Rule 05") && last.contains("Rule 01"), "{last}");
    assert!(!last.contains("Rule 06"), "{last}");
    // Only the link back to page 2 names a page: the filters start again at the first.
    assert_eq!(last.matches("dpage=").count(), 1, "{last}");
    assert!(last.contains("dpage=2#decided"), "{last}");
    // A later page isn't a filter: nothing to clear (05-5).
    assert!(!last.contains(">Clear</a>"), "{last}");
    // A page past the end shows the last one; a list that fits one page has no pager.
    assert!(get("/p/vinculum?tab=questions&dpage=9").await.contains("41–45 of 45"));
    let found = get("/p/vinculum?tab=questions&dq=rule+0").await;
    assert!(found.contains("13 found") && !found.contains("pager links"), "{found}");
    assert!(found.contains(">Clear</a>"), "{found}");
    // Notes sort in the page, so they page there too, 25 rows at a time.
    let notes = get("/p/vinculum?tab=notes").await;
    assert!(notes.contains(r#"data-pager="25""#) && notes.contains(r#"<div class="pager" hidden>"#), "{notes}");
}

/// A task that was put away stays put away when a question names it in `blocks`: blocked, it came
/// back as a todo (still marked archived) once the question was answered. Blocking one on purpose
/// restores it first, like any other state.
#[tokio::test]
async fn a_question_doesnt_revive_tasks_that_were_put_away() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };
    assert!(call("add_milestone", json!({"name": "M4", "title": "Keybinds"})).await.0);
    for title in ["Record a bind", "Export binds", "List binds"] {
        let (ok, t) = call("add_task", json!({"title": title, "milestone": "M4", "estimate": "1 h"})).await;
        assert!(ok, "{t}");
    }
    assert!(call("update_task", json!({"id": "T-1", "state": "archived", "note": "not needed"})).await.0);
    assert!(call("update_task", json!({"id": "T-2", "state": "skipped", "note": "out of scope"})).await.0);
    let (ok, q) = call("ask_question", json!({"title": "Which binds?", "blocks": ["T-1", "T-2", "T-3"]})).await;
    assert!(ok, "{q}");
    let state = |id: &'static str| {
        let call = &call;
        async move { call("get_record", json!({"id": id})).await.1["state"].as_str().unwrap().to_owned() }
    };
    assert_eq!(
        (state("T-1").await, state("T-2").await, state("T-3").await),
        ("archived".into(), "skipped".into(), "blocked".into())
    );
    let (_, q1) = call("get_record", json!({"id": "Q-1"})).await;
    assert_eq!(q1["links"].as_array().unwrap().iter().filter(|l| l["relation"] == "Blocks").count(), 3, "{q1}");

    // Blocked on purpose: it's restored, not a blocked task that still says it's archived.
    let (ok, t) = call("update_task", json!({"id": "T-1", "blocked_by": "Q-1"})).await;
    assert!(ok && t["state"] == "blocked", "{t}");
    let archived =
        s.db.call(|c| Ok(crate::records::sync::find_str(c, "vinculum/T-1", None)?.str("archived_from").to_owned()))
            .await
            .unwrap();
    assert_eq!(archived, "");
}

/// An archived milestone's decisions are archived with it, and the Questions tab's Scope menu
/// lists it with the closed milestones: without it nothing on the page reached them (03-4).
#[tokio::test]
async fn an_archived_milestones_decisions_can_be_reached() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };
    let hello = json!({"session": "V", "machine": "m", "model": "o", "effort": "h"});
    assert!(call("hello", hello).await.0);
    assert!(call("add_milestone", json!({"name": "M1", "title": "Keybinds"})).await.0);
    let d = json!({"title": "Vim keys by default", "owner_words": "yes", "source": "owner", "scope": "M1"});
    let (ok, r) = call("record_decision", d).await;
    assert!(ok, "{r}");
    let (ok, r) = call("archive_milestone", json!({"milestone": "M1", "reason": "dropped"})).await;
    assert!(ok, "{r}");
    let cookie = s.owner_cookie().await;
    let page = owner_page(&s, &cookie, "/p/vinculum?tab=questions").await;
    assert!(page.contains(r#"data-name="M1 Keybinds""#), "{page}");
    let picked = owner_page(&s, &cookie, "/p/vinculum?tab=questions&dscope=M1&dstate=all").await;
    assert!(picked.contains("Vim keys by default"), "{picked}");
}

/// Milestone and step names may hold any character but `/`: Plan's links carry them encoded, so a
/// `#`, `?`, `%` or space in one still opens its own board (03-7).
#[tokio::test]
async fn plan_links_carry_any_name() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    for (name, args) in [
        ("add_milestone", json!({"name": "M#2 a?", "title": "Keybinds"})),
        ("add_milestone", json!({"name": "50%", "title": "Read binds", "step_of": "M#2 a?"})),
        ("add_task", json!({"milestone": "50%", "title": "Parse binds", "estimate": "1 h"})),
        // A second step, picked below, so 50%'s row in the list picks its board (the picked one
        // opens its page, D-308).
        ("add_milestone", json!({"name": "K2", "title": "Write binds", "step_of": "M#2 a?"})),
    ] {
        let (ok, r) = mcp_tool(&s, &token, &sess, name, args).await;
        assert!(ok, "{name}: {r}");
    }
    let cookie = s.owner_cookie().await;
    let plan = owner_page(&s, &cookie, "/p/vinculum/plan").await;
    assert!(plan.contains(r#"href="/p/vinculum/plan/M%232%20a%3F""#), "{plan}");
    let board = owner_page(&s, &cookie, "/p/vinculum/plan/M%232%20a%3F?step=K2").await;
    assert!(board.contains(r#"href="/p/vinculum/plan/M%232%20a%3F?step=50%25""#), "{board}");
    let step = owner_page(&s, &cookie, "/p/vinculum/plan/M%232%20a%3F?step=50%25").await;
    assert!(step.contains("Parse binds"), "{step}");
    // A task's page opens Plan at its step; the old ?ms= links come to the same board.
    let task = owner_page(&s, &cookie, "/p/vinculum/T-1").await;
    assert!(task.contains(r#"href="/p/vinculum/plan/M%232%20a%3F?step=50%25""#), "{task}");
    let res = s.http.get(s.url("/p/vinculum?ms=M%232+a%3F&step=50%25")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(res.headers()[LOCATION], "/p/vinculum/plan/M%232%20a%3F?step=50%25");
}

/// The board (D-307, D-308): four columns, a blocked task waits where it was blocked with a
/// chip, back there once unblocked; parked tasks fold under the board; no step line, the picked
/// step in the list opens its page.
#[tokio::test]
async fn the_board_keeps_blocked_tasks_in_their_column() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };
    assert!(call("add_milestone", json!({"name": "M4", "title": "Keybinds"})).await.0);
    assert!(call("add_milestone", json!({"name": "K1", "title": "Read binds", "step_of": "M4"})).await.0);
    let (ok, r) = call(
        "add_tasks",
        json!({"milestone": "K1", "tasks": [
        {"title": "Parse", "estimate": "2 h"}, {"title": "Store", "estimate": "1 h"},
        {"title": "Wait for the UX pass", "estimate": "1 h"}, {"title": "Later", "estimate": "1 h", "state": "parked"}]}),
    )
    .await;
    assert!(ok, "{r}");
    assert!(call("update_task", json!({"id": "T-2", "state": "review"})).await.0);
    // T-1 waits on a question (from To do), T-2 on a question while in review, T-3 on a note.
    let (ok, q) = call("ask_question", json!({"title": "Wide or narrow?", "blocks": ["T-1", "T-2"]})).await;
    assert!(ok, "{q}");
    assert!(
        call("update_task", json!({"id": "T-3", "state": "blocked", "blocked_by": "the UX agent's review"})).await.0
    );
    let cookie = s.owner_cookie().await;
    let plan = owner_page(&s, &cookie, "/p/vinculum/plan/M4?step=K1").await;
    assert!(!plan.contains("Blocked or parked") && !plan.contains("step-line"), "{plan}");
    let col = |title: &str| {
        let at = plan.find(&format!(r#"<span class="label">{title}</span>"#)).unwrap_or_else(|| panic!("{title}"));
        let next = r#"<span class="label">"#;
        let end = plan[at + 1..].find(next).map_or(plan.len(), |e| at + 1 + e);
        plan[at..end].to_owned()
    };
    let (todo, review) = (col("To do"), col("In review"));
    assert!(todo.contains("Parse") && todo.contains("blocked by Q-1"), "{todo}");
    assert!(todo.contains("Wait for the UX pass") && todo.contains("waits for the UX agent"), "{todo}");
    assert!(review.contains("Store") && review.contains("blocked by Q-1") && !review.contains("Parse"), "{review}");
    assert!(plan.contains(r#"<span>Parked · 1</span>"#) && !todo.contains("Later"), "{plan}");
    // The picked step opens its page.
    assert!(step_bar_link(&plan).contains("/p/vinculum/steps/"), "{plan}");
    // The answer sends each back where it was blocked.
    let (ok, a) = call("answer_question", json!({"id": "Q-1", "owner_words": "wide"})).await;
    assert!(ok, "{a}");
    for (id, want) in [("T-1", "todo"), ("T-2", "review")] {
        let (_, t) = call("get_record", json!({"id": id})).await;
        assert_eq!(t["state"], want, "{t}");
        assert!(t["data"].get("blocked_from").is_none(), "{t}");
    }
}
