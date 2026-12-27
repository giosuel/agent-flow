//! The pages: the overview, the Dashboard, the bar, the bell and projects.

use super::*;
use crate::q;

#[tokio::test]
async fn the_bell_keeps_notifications_and_opening_it_reads_them() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    s.db.run(async |c| {
        crate::notifications::store(c, "question", "Vinculum asks: one icon?", "", "/p/vinculum/Q-1", None).await
    })
    .await
    .unwrap();
    let get = |path: &'static str| {
        let (s, cookie) = (&s, cookie.clone());
        async move { s.http.get(s.url(path)).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap() }
    };
    assert!(get("/").await.contains("bell-badge"), "a badge while one is unread");
    let panel = get("/notifications/panel").await;
    assert!(panel.contains("Vinculum asks: one icon?") && panel.contains(">New<"), "{panel}");
    let res =
        s.http.post(s.url("/notifications/read")).header(COOKIE, &cookie).header(ORIGIN, &s.base).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(!get("/").await.contains("bell-badge"), "the badge is gone once it's opened");
    assert!(get("/notifications/panel").await.contains(">Earlier<"));
    // Read up to the newest the panel showed: one that comes in between the panel and the read stays
    // new (04-11).
    let panel = get("/notifications/panel").await;
    let upto = panel.split(r#"data-upto=""#).nth(1).and_then(|r| r.split('"').next()).unwrap().to_owned();
    s.db.run(async move |c| {
        crate::notifications::store(c, "build", "Lituus 0.4 is ready", "", "/p/lituus", None).await?;
        q!("UPDATE notifications SET at = at + 1000 WHERE title = 'Lituus 0.4 is ready'").exec(c).await?;
        Ok(())
    })
    .await
    .unwrap();
    let res = s
        .http
        .post(s.url(&format!("/notifications/read?upto={upto}")))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(get("/").await.contains("bell-badge"), "the one that came in meanwhile is still new");
    let panel = get("/notifications/panel").await;
    assert!(panel.find(">New<").unwrap() < panel.find("Lituus 0.4 is ready").unwrap(), "{panel}");
    assert!(panel.find("Lituus 0.4 is ready").unwrap() < panel.find(">Earlier<").unwrap(), "{panel}");
    let agent = s.token(TokenKind::Project, Some("vinculum")).await;
    let res = s.http.get(s.url("/notifications/panel")).bearer_auth(&agent).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN, "the owner's alone");
}

/// The overview (the owner, 2026-11-17, D-198): open questions on top with one-click answers, the
/// milestone under way large, planned ones as rows, closed ones folded.
#[tokio::test]
async fn the_overview_puts_questions_first_and_folds_closed_milestones() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    for (name, state) in [("M1", "closed"), ("M2", "active"), ("M3", "planned")] {
        mcp_tool(
            &s,
            &token,
            &sess,
            "add_milestone",
            json!({"name": name, "title": format!("Work {name}"), "state": state}),
        )
        .await;
    }
    mcp_tool(
        &s,
        &token,
        &sess,
        "ask_question",
        json!({"title": "A or B?", "options": [{"title": "Take A"}, {"title": "Take B"}], "recommended": 2}),
    )
    .await;
    // Five answers.
    mcp_tool(
        &s,
        &token,
        &sess,
        "ask_question",
        json!({"title": "Which?", "options": [{"title": "Opt one"}, {"title": "Opt two"}, {"title": "Opt three"}, {"title": "Opt four"}, {"title": "Opt five"}], "recommended": 5}),
    )
    .await;
    let cookie = s.owner_cookie().await;
    let page = s.http.get(s.url("/p/vinculum")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    // Only the question, the whole card a link to it on the Questions tab, where it opens as a
    // dialog (the owner, 2026-12-13, D-322: "lets remove the "answer" button and jjust make the
    // whole card clickable").
    assert!(page.contains("Waiting on you") && page.contains("A or B?") && page.contains("2 options"), "{page}");
    assert!(page.contains("5 options") && !page.contains("Take A") && !page.contains("Opt one"), "{page}");
    assert!(!page.contains("/Q-1/answer") && !page.contains("/Q-2/answer"), "no answering on the card: {page}");
    assert!(
        page.contains(r#"<article class="qc cardlink qc-more" aria-labelledby="qt-Q-1">"#)
            && page
                .contains(r#"<a class="cardlink-a" href="/p/vinculum?tab=questions&#38;open=Q-1#dq-Q-1">A or B?</a>"#),
        "{page}"
    );
    let tab = s
        .http
        .get(s.url("/p/vinculum?tab=questions&open=Q-1"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        tab.contains(r#"<article class="qc" id="dq-Q-1" aria-labelledby="dqt-Q-1" data-q="Q-1">"#)
            && tab.contains("Take A")
            && tab.contains(r#"class="choice rec""#),
        "{tab}"
    );
    // In the overview's order, newest first, so ‹ › in the dialog go the way its cards do.
    assert!(tab.find(r#"id="dq-Q-2""#).unwrap() < tab.find(r#"id="dq-Q-1""#).unwrap(), "{tab}");
    assert!(page.contains("data-qpage") && page.contains(r#"<div class="pager" hidden>"#), "{page}");
    // On the amber island the pager is warm, not the greys made for dark cards.
    assert!(page.contains(r#"class="ibtn warn pg-prev""#) && page.contains(r#"class="ibtn warn qp-prev""#), "{page}");
    assert!(!page.contains(r#"class="ibtn qp-"#) && !page.contains(r#"class="ibtn pg-"#), "{page}");
    // The overview has the milestone list in its own order, the one under way open (D-226).
    assert!(page.contains("1 done · 1 under way · 1 planned") && page.contains("Open in Plan"), "{page}");
    let (m1, m2, m3) = (page.find("Work M1").unwrap(), page.find("Work M2").unwrap(), page.find("Work M3").unwrap());
    assert!(m1 < m2 && m2 < m3, "done, under way, planned");
    assert!(page.contains(r#"<details class="ml-done" data-ml-done>"#), "the done ones folded on the overview");
    assert!(!page.contains("Open questions"), "the old card at the bottom is gone");
    // The state icons say what they mean on hover.
    for tip in [r#"title="Done""#, r#"title="Under way""#, r#"title="Planned"#] {
        assert!(page.contains(tip), "{tip}: {page}");
    }
    // One click answers, and the overview says so.
    let res = s
        .http
        .post(s.url("/p/vinculum/Q-1/answer"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("option", "2"), ("next", "/p/vinculum?answered=Q-1")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.headers()[LOCATION], "/p/vinculum?answered=Q-1");
    let page = s
        .http
        .get(s.url("/p/vinculum?answered=Q-1"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        page.contains(r#"<div class="toast ok" role="status" data-toast data-drop="ran ok tried answered dropped">"#),
        "a toast: {page}"
    );
    assert!(
        page.contains("Answered Q-1") && !page.contains(r#"id="qt-Q-1""#) && page.contains(r#"id="qt-Q-2""#),
        "{page}"
    );
    // Plan: the same list, the done ones listed (in its scroll box), the one under way picked; a
    // plain row, not opened to its step (the owner, 2026-12-07).
    let plan = owner_page(&s, &cookie, "/p/vinculum/plan").await;
    assert!(plan.contains(r#"<details class="ml-done" open data-ml-done>"#), "{plan}");
    assert!(
        plan.contains(r#"class="ml-row now picked" href="/p/vinculum/plan/M2" data-ms aria-current="true""#),
        "{plan}"
    );
    assert!(!plan.contains(r#"class="ml-open"#), "{plan}");
    // A closed milestone picked stays in its place, lit; the path ends at Plan (D-225).
    let plan = owner_page(&s, &cookie, "/p/vinculum/plan/M1").await;
    assert!(plan.contains(r#"class="ml-row done picked" href="/p/vinculum/plan/M1""#), "{plan}");
    assert!(plan.contains(r#"<span aria-current="page" title="Plan">Plan</span>"#), "the path ends at Plan: {plan}");
}

/// The owner, 2026-11-25: "this overflows". The featured question's chip names what it blocks by
/// id, the first three, with the titles on hover; whole titles ran out of the card.
#[tokio::test]
async fn the_featured_questions_blocks_chip_stays_short() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let long = "R1-1: lines across swimlanes route through the structure's own obstacles";
    let tasks: Vec<Value> = (0..5).map(|i| json!({"title": format!("{long} ({i})"), "estimate": "1h"})).collect();
    for (tool, args) in [
        ("add_milestone", json!({"name": "M4", "title": "Keybinds"})),
        ("add_milestone", json!({"name": "K1", "title": "Read binds", "step_of": "M4"})),
    ] {
        assert!(mcp_tool(&s, &token, &sess, tool, args).await.0);
    }
    let (ok, r) = mcp_tool(&s, &token, &sess, "add_tasks", json!({"milestone": "K1", "tasks": tasks})).await;
    assert!(ok, "{r}");
    let blocks = ["T-1", "T-2", "T-3", "T-4", "T-5"];
    let (ok, r) =
        mcp_tool(&s, &token, &sess, "ask_question", json!({"title": "Which fixes now?", "blocks": blocks})).await;
    assert!(ok, "{r}");
    let cookie = s.owner_cookie().await;
    let html = s.http.get(s.url("/")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    let chip = &html[html.find(r#"<span class="chip bad">Blocks<span>"#).expect("the chip")..];
    let chip = &chip[..chip.find("</span></span>").unwrap()];
    assert!(chip.contains(r#"<a href="/p/vinculum/T-1" title="R1-1: lines across"#), "{chip}");
    assert!(chip.contains(">T-1</a>, <a") && chip.contains(">T-3</a> +2 more"), "{chip}");
    assert!(!chip.contains(">R1-1") && !chip.contains("T-4"), "{chip}");
}

#[tokio::test]
async fn the_dashboard_features_a_question_and_answers_on_send() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let html = s.http.get(s.url("/")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(html.contains("Nothing is waiting on you"));

    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    mcp_tool(&s, &token, &sess, "ask_question", json!({"title": "Old question"})).await;
    mcp_tool(
        &s,
        &token,
        &sess,
        "ask_question",
        json!({"title": "Tabs A or B?", "options": [{"title": "A"}, {"title": "B"}], "urgent": true}),
    )
    .await;
    let html = s.http.get(s.url("/")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    // Choosing an option sends nothing: they're radio buttons, none chosen beforehand, in the same
    // form as the own words and the one Send button (the owner, 2026-11-11).
    let words = html.find(r#"name="words""#).unwrap();
    let form_start = html[..words].rfind("<form").unwrap();
    let form_end = words + html[words..].find("</form>").unwrap();
    let form = &html[form_start..form_end];
    assert!(form.contains(r#"type="radio" name="option""#) && !form.contains("checked"), "{form}");
    assert!(!form.contains(r#"type="submit" name="option""#), "an option button would send at once");
    // The urgent one is featured, the other is listed, and the badge counts both.
    let featured = html.find("Tabs A or B?").unwrap();
    assert!(featured < html.find("Old question").unwrap());
    assert!(html.contains("More questions · 1"));
    assert!(html.contains(r#"<b class="badge warn gbadge">2</b>"#));

    let res = s
        .http
        .post(s.url("/p/vinculum/Q-2/answer"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("option", "1"), ("next", "/?answered=vinculum/Q-2")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.headers()[LOCATION], "/?answered=vinculum/Q-2");
    let html = s
        .http
        .get(s.url("/?answered=vinculum/Q-2"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        html.contains(r#"<div class="toast ok" role="status" data-toast data-drop="answered">"#)
            && html.contains("<span>Sent to vinculum: vinculum/Q-2. The agent gets your answer word for word.</span>"),
        "a toast: {html}"
    );
    assert!(html.contains(r#"<b class="badge warn gbadge">1</b>"#));
}

/// A page's HTML, as the owner sees it.
/// The desktop bar (D-232): in a project the switcher names it and its tabs carry their counts;
/// on a global page the switcher says All projects and that page's icon is a pill with its name.
#[tokio::test]
async fn the_bar_shows_the_project_its_tabs_and_the_global_pages() {
    // The project's tabs are hidden on the phone (app.css, outside the desktop query) and shown
    // again on the desktop: that rule has to say display, or the hiding one wins over the
    // library's .tabs (it did in PR 7, 2026-11-24: the bar lost its tabs).
    let css = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.css")).unwrap();
    assert!(css.contains(".pswitch, .btabs, .btabs-more, .vsep { display: none; }"), "the phone hides them");
    let desk =
        css.lines().find(|l| l.trim_start().starts_with(".btabs { ")).expect("the desktop rule for the bar's tabs");
    assert!(desk.contains("display: flex"), "the desktop shows the bar's tabs: {desk}");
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
    s.token(TokenKind::Project, Some("lituus")).await;
    let cookie = s.owner_cookie().await;
    let page = owner_page(&s, &cookie, "/p/vinculum?tab=questions").await;
    let bar = &page[page.find("<header").unwrap()..page.find("</header>").unwrap()];
    // Switching projects keeps the page (the owner, 2026-11-25, D-280): from Vinculum's Questions to
    // Lituus's; from Plan to Plan; from Settings (a dialog) to the overview.
    assert!(bar.contains(r#"href="/p/lituus?tab=questions""#), "{bar}");
    for (from, to) in
        [("/p/vinculum/plan", "/p/lituus/plan"), ("/p/vinculum/settings", "/p/lituus"), ("/p/vinculum", "/p/lituus")]
    {
        let page = owner_page(&s, &cookie, from).await;
        let menu = &page[page.find("pswitch-menu").unwrap()..page.find("New project").unwrap()];
        assert!(menu.contains(&format!(r#"href="{to}">"#)), "{from}: {menu}");
    }
    assert!(bar.contains(r#"<summary class="pswitch-btn"><span>vinculum</span>"#), "{bar}");
    assert!(
        bar.contains(r#"href="/p/vinculum?tab=questions" aria-current="page""#),
        "the project is checked in the switcher"
    );
    // Questions and Decisions are one tab, Questions (Q-6, D-250): it counts the open question.
    assert!(bar.contains(
        r#"<a href="/p/vinculum?tab=questions" class="on" aria-current="page">Questions<span class="count warn">1</span></a>"#
    ));
    assert!(!bar.contains(">Decisions<"), "{bar}");
    assert!(bar.contains(r#"href="/p/vinculum/settings" data-dlg>Settings"#));
    assert!(bar.contains(r#"aria-label="Usage" data-name="Usage""#), "global pages are icons");

    let usage = owner_page(&s, &cookie, "/usage").await;
    let bar = &usage[usage.find("<header").unwrap()..usage.find("</header>").unwrap()];
    assert!(bar.contains("<span>All projects</span>"));
    assert!(!bar.contains("btabs"), "no project tabs on a global page");
    assert!(bar.contains(r#"<a href="/usage" class="on" aria-current="page">"#));
    assert!(bar.contains("<span>Usage</span>"), "the current page's icon carries its name");

    // The project last opened is kept in a cookie, and the bar outside the projects shows it,
    // drawn by the server (the owner, 2026-11-23: "lets do cookie").
    let set_cookie = |res: &reqwest::Response| {
        res.headers().get_all(SET_COOKIE).iter().map(|v| v.to_str().unwrap().to_owned()).collect::<Vec<_>>().join("\n")
    };
    let res = s.http.get(s.url("/p/vinculum?tab=prs")).header(COOKIE, &cookie).send().await.unwrap();
    let kept = set_cookie(&res);
    assert!(kept.contains("af_project=vinculum") && kept.contains("HttpOnly") && kept.contains("Path=/"), "{kept}");
    let with = format!("{cookie}; af_project=vinculum");
    let res = s.http.get(s.url("/p/vinculum")).header(COOKIE, &with).send().await.unwrap();
    assert!(set_cookie(&res).is_empty(), "already kept");
    let usage = owner_page(&s, &with, "/usage").await;
    let bar = &usage[usage.find("<header").unwrap()..usage.find("</header>").unwrap()];
    assert!(bar.contains(r#"<summary class="pswitch-btn"><span>vinculum</span>"#), "{bar}");
    assert!(bar.contains(r#"<a href="/p/vinculum">Overview</a>"#), "its tabs, none lit: {bar}");
    assert!(
        bar.contains(r#"href="/p/lituus">"#),
        "from a page outside the projects, the switcher goes to the overview"
    );
    assert!(bar.contains(r#"Questions<span class="count warn">1</span>"#), "with their counts");
    assert!(bar.contains(r#"<a href="/usage" class="on" aria-current="page">"#), "the page is still Usage");
    let unknown = owner_page(&s, &format!("{cookie}; af_project=nope"), "/usage").await;
    assert!(unknown.contains("<span>All projects</span>"), "a project that isn't there is ignored");
    // All projects forgets it.
    let res = s.http.get(s.url("/projects")).header(COOKIE, &with).send().await.unwrap();
    let gone = set_cookie(&res);
    assert!(gone.contains("af_project=;") && gone.contains("Max-Age=0"), "{gone}");
    let list = res.text().await.unwrap();
    assert!(list.contains("<span>All projects</span>"), "the projects list isn't one project's");
}

#[tokio::test]
async fn the_dashboard_has_an_overview_of_the_plan_today_the_machine_and_builds() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let html = s.http.get(s.url("/")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    for part in [
        "ov-plan",
        "No status line has sent the plan",
        "ov-today",
        "$0.00",
        "ov-machine",
        "Memory",
        "/tmp",
        "agents online",
    ] {
        assert!(html.contains(part), "{part}: {html}");
    }
    // With a plan sample, the windows show with the mark of their time.
    let now = crate::util::now_ms();
    s.db.run(async move |c| {
        let l = crate::plan::Limits {
            five_hour: Some(crate::plan::Window { used_percentage: 42.0, resets_at: now / 1000 + 3_600 }),
            seven_day: Some(crate::plan::Window { used_percentage: 71.0, resets_at: now / 1000 + 2 * 86_400 }),
        };
        crate::plan::store(c, &l, now, None, None, "m").await?;
        Ok(())
    })
    .await
    .unwrap();
    let html = s.http.get(s.url("/")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(
        html.contains("42% · ")
            && html.contains("71% · ")
            && html.contains("<span class=\"mark\" style=\"left: 80%\">"),
        "{html}"
    );
}

/// R1 09-2: the phone's Plan tile says "resets" only while the 5-hour window runs.
#[tokio::test]
async fn the_plan_tile_says_resets_only_with_a_time() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let now = crate::util::now_ms();
    s.db.run(async move |c| {
        let l = crate::plan::Limits {
            five_hour: Some(crate::plan::Window { used_percentage: 42.0, resets_at: now / 1000 - 3_600 }),
            seven_day: Some(crate::plan::Window { used_percentage: 71.0, resets_at: now / 1000 + 2 * 86_400 }),
        };
        crate::plan::store(c, &l, now - 2 * 3_600_000, None, None, "m").await?;
        Ok(())
    })
    .await
    .unwrap();
    let html = owner_page(&s, &cookie, "/").await;
    assert!(html.contains(r#"<span class="sub">week 71%</span>"#) && !html.contains("resets reset"), "{html}");
}

/// R1 09-8: the status line's warnings open the Log at them, not the whole Log.
#[tokio::test]
async fn the_dashboards_warnings_open_the_log_at_them() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    // An agent's refused request is a warning.
    let res = s.http.get(s.url("/log")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let html = owner_page(&s, &cookie, "/").await;
    assert!(html.contains(r#"<a href="/log?q=-severity:info&amp;range=24h" class="warn-text">"#), "{html}");
}

/// R1 09-10: the status line's cores are the Machine card's, not the load average.
#[tokio::test]
async fn the_dashboards_status_line_and_machine_card_agree() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let now = crate::util::now_ms();
    s.db.run(async move |c| {
        let t = crate::machine::Totals {
            at: now - 10_000,
            cpu: 57.3,
            mem_gb: 1.0,
            disk_free_gb: 10.0,
            tmp_free_gb: 1.0,
            load1: 0.0,
        };
        crate::machine::store_totals(c, &t).await
    })
    .await
    .unwrap();
    let html = owner_page(&s, &cookie, "/").await;
    assert!(html.contains(r#"<a href="/machines">machine 57.3 of "#), "{html}");
    assert!(html.contains(r#"<span class="v">57.3 of "#), "the Machine card: {html}");
}

/// R1 04-13: "N of M agents online" counts the same agents twice: an archived project's isn't.
#[tokio::test]
async fn the_dashboard_counts_online_only_the_agents_it_counts() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    s.token(TokenKind::Project, Some("imaginarium")).await;
    s.token(TokenKind::Project, Some("vinculum")).await;
    let now = crate::util::now_ms();
    s.db.run(async move |c| {
        q!("UPDATE projects SET agent_seen_at = ?1", now).exec(c).await?;
        q!("UPDATE projects SET status = 'archived' WHERE slug = 'vinculum'").exec(c).await?;
        Ok(())
    })
    .await
    .unwrap();
    let html = owner_page(&s, &cookie, "/").await;
    assert!(html.contains("<span>1 of 1 agents online</span>"), "{html}");
}

/// R1 04-14: a burst of events that aren't news (an import's PRs) doesn't empty the activity.
#[tokio::test]
async fn the_dashboards_activity_outlasts_a_burst_of_other_events() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    s.token(TokenKind::Project, Some("vinculum")).await;
    s.db.run(async |c| {
        let p: i64 = q!("SELECT id FROM projects WHERE slug = 'vinculum'").one(c).await?;
        crate::records::event(c, Some(p), None, "task.done", "probe task finished", "vinculum").await?;
        for i in 0..80 {
            crate::records::event(c, Some(p), None, "pr.created", &format!("PR {i} found on GitHub"), "vinculum")
                .await?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let html = owner_page(&s, &cookie, "/").await;
    assert!(html.contains("probe task finished") && !html.contains("found on GitHub"), "{html}");
}

#[tokio::test]
async fn only_the_owner_starts_a_project_and_slugs_stay_unique() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Admin, None).await;
    let res = s.http.get(s.url("/projects/new")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    s.token(TokenKind::Project, Some("vinculum")).await;
    let cookie = s.owner_cookie().await;
    // A taken slug is refused before anything is created; the form keeps what was typed.
    let html = s
        .http
        .post(s.url("/projects/new"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("name", "Vinculum"), ("folder", "~/x-agentflow-test-never-created"), ("description", "kept")])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains("exists already") && html.contains("kept"), "{html}");
    assert!(!crate::util::home_dir().join("x-agentflow-test-never-created").exists());
    // And from another site, not at all.
    let res = s
        .http
        .post(s.url("/projects/new"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, "https://evil.example")
        .form(&[("name", "Evil")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn projects_are_archived_and_restored() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let (ok, q) = mcp_tool(&s, &token, &sess, "ask_question", json!({"title": "Tabs or list?"})).await;
    assert!(ok, "{q}");
    let cookie = s.owner_cookie().await;
    let get = |path: &'static str| {
        let (http, url, cookie) = (s.http.clone(), s.url(path), cookie.clone());
        async move { http.get(url).header(COOKIE, cookie).send().await.unwrap().text().await.unwrap() }
    };
    let set = |status: &'static str| {
        let (http, url, cookie, origin) = (s.http.clone(), s.url("/p/vinculum/status"), cookie.clone(), s.base.clone());
        async move {
            http.post(url)
                .header(COOKIE, cookie)
                .header(ORIGIN, origin)
                .form(&[("status", status)])
                .send()
                .await
                .unwrap()
        }
    };
    let waiting = |s: &TestServer| {
        let db = s.state.db.clone();
        async move { db.run(async |c| crate::waiting::count(c).await).await.unwrap() }
    };
    assert_eq!(waiting(&s).await, 1);
    assert!(set("archived").await.status().is_redirection());
    assert_eq!(waiting(&s).await, 0, "an archived project waits for nothing");
    assert!(!get("/").await.contains("Tabs or list?"), "not on the Dashboard");
    let list = get("/projects").await;
    assert!(!list.contains("/p/vinculum\"") && list.contains("1 archived"), "{list}");
    assert!(get("/projects?archived=1").await.contains("/p/vinculum\""));
    assert!(get("/p/vinculum").await.contains("Restore it in Settings"));
    assert!(get("/p/vinculum/settings").await.contains("Restore the project"));
    // Only the owner, and only these two.
    let res = s
        .http
        .post(s.url("/p/vinculum/status"))
        .bearer_auth(&token)
        .form(&[("status", "active")])
        .send()
        .await
        .unwrap();
    assert!(res.status().is_client_error());
    assert!(set("deleted").await.status().is_client_error());
    assert!(set("active").await.status().is_redirection());
    assert_eq!(waiting(&s).await, 1);
}

#[tokio::test]
async fn the_demo_project_shows_on_every_tab() {
    let s = TestServer::start().await;
    let data = s.state.config.data_dir();
    s.state.db.run(async move |c| crate::demo::create(c, &data).await).await.unwrap();
    let cookie = s.owner_cookie().await;
    for tab in ["", "/plan", "/plan/none", "?tab=prs", "?tab=builds", "?tab=questions", "?tab=screenshots"] {
        let res = s.http.get(s.url(&format!("/p/lumen-demo{tab}"))).header(COOKIE, &cookie).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{tab}");
    }
    // Decisions is part of Questions (Q-6, D-250): its old links open Questions.
    let old = s.http.get(s.url("/p/lumen-demo?tab=decisions")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(old.headers()[LOCATION], "/p/lumen-demo?tab=questions");
    // The Tasks tab went (D-218): its old links open Plan, and so do the overview's old board links.
    let old = s.http.get(s.url("/p/lumen-demo?tab=tasks")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(old.headers()[LOCATION], "/p/lumen-demo/plan");
    let old = s.http.get(s.url("/p/lumen-demo?ms=M3&step=K2")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(old.headers()[LOCATION], "/p/lumen-demo/plan/M3?step=K2");
    let shots = s.http.get(s.url("/p/lumen-demo?tab=screenshots")).header(COOKIE, &cookie).send().await.unwrap();
    assert!(shots.text().await.unwrap().contains("Album sidebar, variant A"));
    let img = s.http.get(s.url("/p/lumen-demo/S-1/image")).header(COOKIE, &cookie).send().await.unwrap();
    assert_eq!(img.headers()["content-type"], "image/png");
}

#[tokio::test]
async fn the_owner_edits_a_projects_details() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let cookie = s.owner_cookie().await;
    let save = |fields: Vec<(&'static str, &'static str)>| {
        let (http, url, cookie, origin) =
            (s.http.clone(), s.url("/p/vinculum/settings"), cookie.clone(), s.base.clone());
        async move {
            let mut form: Vec<(&str, &str)> = vec![
                ("name", "Lituus"),
                ("description", "Settings app"),
                ("repo", "giosuel/vinculum"),
                ("checkout", "~/vinculum"),
                ("machine", "giosuel.ch"),
                ("stack", "Rust, Slint ,, zbus"),
                ("platform", "Linux"),
                ("model", "Claude Opus 5.5"),
                ("effort", "high"),
                ("pm_rules", "One rule\n\nAnother"),
                ("git_rules", "DCO"),
                ("ports", "21300 demo"),
                ("build_product", ""),
            ];
            for (k, v) in fields {
                form.retain(|(a, _)| *a != k);
                form.push((k, v));
            }
            http.post(url).header(COOKIE, cookie).header(ORIGIN, origin).form(&form).send().await.unwrap()
        }
    };
    let res = save(vec![]).await;
    assert_eq!(res.headers()[LOCATION], "/p/vinculum/settings?settings=saved");
    let p = s.state.db.run(async |c| crate::projects::require(c, "vinculum").await).await.unwrap();
    assert_eq!((p.name.as_str(), p.repo.as_str()), ("Lituus", "giosuel/vinculum"));
    // Stack and rules live in the project document now; the form doesn't touch them.
    assert!(p.stack.is_empty() && p.pm_rules.is_empty());
    assert_eq!(p.ports, ["21300 demo"]);
    // Refused: the form again with what was typed and why, marked unsaved so closing it asks; never
    // the stored values in its place (T-194).
    let refused = |fields: Vec<(&'static str, &'static str)>| {
        let res = save(fields);
        async move {
            let res = res.await;
            assert_eq!(res.status(), StatusCode::OK, "no redirect to the stored values");
            res.text().await.unwrap()
        }
    };
    let html = refused(vec![("name", " "), ("description", "Typed, not saved")]).await;
    assert!(html.contains("be empty. Nothing was saved.") && html.contains(r#"value="Typed, not saved""#), "{html}");
    assert!(html.contains(" data-unsaved>") && html.contains("<h1>Lituus: settings</h1>"), "{html}");
    let html = refused(vec![("repo", "not a repo"), ("description", "Typed, not saved")]).await;
    assert!(html.contains("owner/name") && html.contains(r#"value="not a repo""#), "{html}");
    assert!(html.contains(r#"value="Typed, not saved""#), "{html}");
    // All or nothing (NEW-3, 03-6): a build server that's gone keeps the rest from being saved too,
    // and is named as the reason.
    let html =
        refused(vec![("description", "Typed, not saved"), ("checkout", "~/elsewhere"), ("builders", "gone")]).await;
    assert!(html.contains("there any more. Nothing was saved."), "{html}");
    assert!(html.contains(r#"value="~/elsewhere""#), "{html}");
    let p = s.state.db.run(async |c| crate::projects::require(c, "vinculum").await).await.unwrap();
    assert_eq!((p.description.as_str(), p.checkout.as_str()), ("Settings app", "~/vinculum"));
    let page = s.http.get(s.url("/p/vinculum/settings")).header(COOKIE, &cookie).send().await.unwrap();
    let html = page.text().await.unwrap();
    assert!(html.contains(r#"value="Lituus""#) && !html.contains("data-unsaved"), "{html}");
    // Only the owner.
    let res =
        s.http.post(s.url("/p/vinculum/settings")).bearer_auth(&token).form(&[("name", "x")]).send().await.unwrap();
    assert!(res.status().is_client_error());
}

/// D-271: record ids written in a text link to their records when they exist, also into another
/// project; and a record's page lists them under Linked records, "Mentioned", without the ones
/// linked already.
#[tokio::test]
async fn record_ids_in_texts_link_to_their_records_and_show_as_mentioned() {
    use crate::records::{self, Kind, NewRecord};
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    s.db.run(async |c| {
        let im = crate::projects::create(c, "im", "Imaginarium", "test").await?;
        let li = crate::projects::create(c, "lituus", "Lituus", "test").await?;
        let new = |kind, title: &str, body: &str| NewRecord {
            kind: Some(kind),
            title: title.into(),
            body: body.into(),
            ..Default::default()
        };
        records::create(c, im.id, "im", new(Kind::Task, "Draw the tray icon", "")).await?;
        let d1 = records::create(c, im.id, "im", new(Kind::Decision, "Icons with labels", "")).await?;
        records::create(c, li.id, "lituus", new(Kind::Task, "Port the theme", "")).await?;
        let text = "See T-1, D-1 and lituus/T-1; not T-9, `T-1` or [T-1](https://example.com).";
        let note = records::create(c, im.id, "im", new(Kind::Note, "Handover", text)).await?;
        records::link(c, &note, &d1, "relates", "im").await?;
        let mut words = new(Kind::Decision, "Labels everywhere", "Why: D-1.");
        words.data.insert("owner_words".into(), json!("Yes, like T-1 <b>"));
        records::create(c, im.id, "im", words).await?;
        records::create(c, im.id, "im", new(Kind::Question, "Which icon?", "For T-1.")).await?;
        crate::projectdoc::set(c, im.id, "# Imaginarium\n\nStart with T-1 and lituus/T-1.\n", "im", "test").await?;
        Ok(())
    })
    .await
    .unwrap();
    let t1 = r#"<a href="/p/im/T-1" title="Draw the tray icon">T-1</a>"#;
    let lituus = r#"<a href="/p/lituus/T-1" title="Port the theme">lituus/T-1</a>"#;
    // Text of the group under its label, to the end of its list.
    let group = |page: &str, label: &str| -> String {
        let Some(at) = page.find(&format!(r#"<span class="sub">{label}</span>"#)) else { return String::new() };
        page[at..].split("</ul>").next().unwrap().to_owned()
    };

    let page = owner_page(&s, &cookie, "/p/im/N-1").await;
    assert!(page.contains(t1) && page.contains(lituus), "{page}");
    assert!(page.contains(r#"<a href="/p/im/D-1" title="Icons with labels">D-1</a>"#), "{page}");
    assert!(page.contains("not T-9, <code>T-1</code> or <a href=\"https://example.com\">T-1</a>."), "{page}");
    let mentioned = group(&page, "Mentioned");
    assert!(mentioned.contains(r#"href="/p/im/T-1""#) && mentioned.contains(r#"href="/p/lituus/T-1""#), "{page}");
    assert!(mentioned.contains(">lituus/T-1</span>"), "another project's by its full id: {mentioned}");
    assert!(!mentioned.contains("/p/im/D-1"), "D-1 is linked already: {mentioned}");
    assert!(group(&page, "Related").contains("/p/im/D-1"), "{page}");

    // The owner's words are escaped, their ids linked; the body is Markdown.
    let page = owner_page(&s, &cookie, "/p/im/D-2").await;
    assert!(page.contains(&format!("“Yes, like {t1} &lt;b&gt;”")), "{page}");
    assert!(page.contains(r#"Why: <a href="/p/im/D-1" title="Icons with labels">D-1</a>."#), "{page}");
    let mentioned = group(&page, "Mentioned");
    assert!(mentioned.contains("/p/im/T-1") && mentioned.contains("/p/im/D-1"), "{page}");
    // Nothing mentioned, no group; T-9 doesn't exist, so it's nowhere.
    let page = owner_page(&s, &cookie, "/p/im/T-1").await;
    assert!(group(&page, "Mentioned").is_empty() && page.contains("Nothing linked yet."), "{page}");
    // Linked records is a section like History, not a card, and History comes last, after the side
    // column (the owner, 2026-12-07: "history should always be last").
    let links = page.find(r#"<h2 class="label" id="links-h">Linked records</h2>"#).expect("{page}");
    let (aside, history) = (page.find("</aside>").unwrap(), page.find(r#"<section class="changes"#).unwrap());
    assert!(aside < links && links < history, "{page}");

    // The project document, and the question on the Dashboard.
    let page = owner_page(&s, &cookie, "/p/im/doc").await;
    assert!(page.contains(t1) && page.contains(lituus), "{page}");
    let page = owner_page(&s, &cookie, "/").await;
    assert!(page.contains(&format!("For {t1}.")), "{page}");
}
