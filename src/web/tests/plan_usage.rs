//! Usage: the plan, the week's pace and the counts.

use super::*;

/// M13: a status line's sample makes the Usage page's plan card, and the chart counts cost.
#[tokio::test]
async fn the_usage_page_shows_the_plan_and_the_cost() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let cookie = s.owner_cookie().await;
    let get = |path: &str| {
        let req = s.http.get(s.url(path)).header(COOKIE, &cookie);
        async move { req.send().await.unwrap().text().await.unwrap() }
    };
    assert!(get("/usage").await.contains("flow project setup"), "no samples yet: how to get them");
    let soon = crate::util::now_ms() / 1000 + 3 * 3600;
    let res = s
        .http
        .post(s.url("/api/usage/plan"))
        .bearer_auth(&token)
        .json(&json!({"rate_limits": {"five_hour": {"used_percentage": 42, "resets_at": soon}, "seven_day": {"used_percentage": 81, "resets_at": soon + 86400}}, "machine": "viber"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res = s
        .http
        .post(s.url("/api/usage/plan"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .json(&json!({"rate_limits": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN, "only a project's status line sends them");
    let page = get("/usage").await;
    // No subtitle saying what the page is; Reload is an icon on the right (the owner, 2026-11-23).
    assert!(page.contains(r#"<button class="ibtn" type="submit""#) && page.contains("newest call"), "{page}");
    assert!(!page.contains("Tokens and their cost at API prices"), "the subtitle is gone");
    assert!(
        !page.contains("at API prices ≈") && !page.contains("mp-est"),
        "no estimate box under the meters (D-296): {page}"
    );
    assert!(!page.contains("How big a window is") && !page.contains("est-h"), "no window card (D-297): {page}");
    assert!(
        page.contains("42%") && page.contains("81%") && page.contains(r#"<div class="meter" role="meter""#),
        "{page}"
    );
    assert!(page.contains("t-num warn-text"), "the week is past 80%: {page}");
    assert!(page.contains("pct-marks"), "the strip under the bars: {page}");
    // 81% used with 84% of the week gone: behind an even pace, and it lasts at this pace (D-295).
    assert!(page.contains(r#"<span class="chip ok pace-chip""#) && page.contains(">3 points behind<"), "{page}");
    assert!(page.contains("<strong>lasts until the reset</strong>, ending near 9"), "{page}");
    assert!(page.contains(r#"<span class="sub">resets <span class="ink">"#), "{page}");
    let page = get("/usage?metric=cost").await;
    assert!(page.contains("Cost per day") && page.contains(r#"aria-current="true">Cost<"#), "{page}");
    assert!(get("/usage?metric=total").await.contains("Total tokens per day"));
    // Agents ask too: flow usage's API and the usage tool.
    let v: serde_json::Value =
        s.http.get(s.url("/api/usage")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["plan"]["five_hour"]["used"], 42.0, "{v}");
    assert!(v["plan"]["week"]["resets_at"].as_str().is_some(), "{v}");
    let sess = mcp_session(&s, &token).await;
    let (ok, v) = mcp_tool(&s, &token, &sess, "usage", json!({"all": true})).await;
    assert!(ok && v["plan"]["week"]["used"] == 81.0, "{v}");
    // The week was past 80% with its first sample: one push, in the bell.
    let mut usage_pushes = Vec::new();
    for _ in 0..50 {
        let bell = s.db.run(async |c| crate::notifications::list(c, 1, 10).await).await.unwrap();
        usage_pushes = bell.into_iter().filter(|n| n.kind == "usage").collect();
        if !usage_pushes.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(usage_pushes.len(), 1);
    // In how long it resets: the server doesn't know the owner's time zone (04-5).
    assert!(usage_pushes[0].body.ends_with("of the plan used; it resets in 1 day."), "{}", usage_pushes[0].body);
}

/// A window that has reset with no sample since says "reset at 19:16", not "resets reset at 19:16".
#[tokio::test]
async fn a_plan_window_that_has_reset_says_so_once() {
    use crate::plan::{Limits, Window};
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let now = crate::util::now_ms();
    s.db.run(async move |c| {
        let l = Limits {
            five_hour: Some(Window { used_percentage: 70.0, resets_at: (now - 3_600_000) / 1000 }),
            seven_day: None,
        };
        crate::plan::store(c, &l, now - 7_200_000, None, None, "m").await?;
        Ok(())
    })
    .await
    .unwrap();
    let page = owner_page(&s, &cookie, "/usage").await;
    assert!(page.contains(r#"<span class="sub">reset at <span class="ink">"#), "{page}");
    assert!(!page.contains("resets reset") && page.contains("no session has reported since"), "{page}");
}

/// 04-2: the Week's number is the one its chip, chart and notice use, on Usage, for agents and on
/// the Dashboard.
#[tokio::test]
async fn the_weeks_number_and_its_pace_agree() {
    use crate::plan::{DAY, Limits, Window};
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let cookie = s.owner_cookie().await;
    let now = crate::util::now_ms();
    s.db.run(async move |c| {
        let reset = (now + 3 * DAY) / 60_000 * 60;
        let l =
            |pct: f64| Limits { five_hour: None, seven_day: Some(Window { used_percentage: pct, resets_at: reset }) };
        // One session says 50%; an idle one then sends the 30% of its last reply.
        assert!(crate::plan::store(c, &l(50.0), now - 2 * 3_600_000, None, None, "a").await?.kept);
        assert!(crate::plan::store(c, &l(30.0), now - 3_600_000, None, None, "b").await?.kept);
        Ok(())
    })
    .await
    .unwrap();
    let page = owner_page(&s, &cookie, "/usage").await;
    assert!(page.contains(r#"title="50% used with "#), "the pace takes the week's highest: {page}");
    let at = page.find(r#"<div class="mp-pct"><strong class="t-num"#).expect("the Week meter");
    let big: String = page[at..].chars().take(70).collect();
    assert!(big.contains(">50%</strong>"), "the big number beside it: {big}");
    let v: Value = s.http.get(s.url("/api/usage")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["plan"]["week"]["used"], 50.0, "{v}");
    let gone = v["plan"]["week"]["pace"]["week_gone"].as_f64().unwrap();
    let ahead = v["plan"]["week"]["pace"]["ahead_points"].as_f64().unwrap();
    assert!((50.0 - gone - ahead).abs() < 0.2, "{v}");
    let home = owner_page(&s, &cookie, "/").await;
    assert!(home.contains("50% · ") && !home.contains("30% · "), "{home}");
}

#[tokio::test]
async fn the_usage_page_draws_the_weeks_pace() {
    // The owner, 2026-11-27: "where we are in the weekly token budget compared where we are in the
    // week, if we are ahead or behind, and then also an indication when we will run out"; as a
    // burn-up chart (D-295).
    use crate::plan::{Limits, WEEK, Window};
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let cookie = s.owner_cookie().await;
    let (now, h, day) = (crate::util::now_ms(), 3_600_000_i64, 86_400_000_i64);
    // Half the week gone: 20% two days in, then 30 points in the last day, 60% now.
    // The status line sends whole seconds.
    let reset = (now + 3 * day + 12 * h) / 1000 * 1000;
    let start = reset - WEEK;
    s.db.run(async move |c| {
        for (at, pct) in [(start + 2 * day, 20.0), (now - day, 30.0), (now - 12 * h, 45.0), (now - 60_000, 60.0)] {
            let l =
                Limits { five_hour: None, seven_day: Some(Window { used_percentage: pct, resets_at: reset / 1000 }) };
            crate::plan::store(c, &l, at, None, None, "m").await?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let page = owner_page(&s, &cookie, "/usage").await;
    for part in [
        "used · 50% of the week gone",
        r#"<span class="chip warn pace-chip""#,
        ">10 points ahead<",
        r#"class="chart-marks burn-marks""#,
        r#"data-mode="points""#,
        "even pace",
        // At 30% a day the other 40% last 32 hours: 2 days 4 h before the reset.
        r#"<p class="notice warn burn-notice">"#,
        "(30% a day) it <strong>runs out ",
        ", 2 days 4 h before the reset.",
        "(17% a day): runs out ",
        r#"<span class="burn-dot warn""#,
        r#"<span class="swatch limit" style="--c: var(--warn)">"#,
        "Even pace",
    ] {
        assert!(page.contains(part), "{part}: {page}");
    }
    assert!(!page.contains(r#"aria-label="Week: 60% used""#), "no bar for the week: {page}");
    let days = page.split(r#"<div class="burn-x mono""#).nth(1).unwrap().split("</div>").next().unwrap();
    assert!(days.matches("<span").count() >= 6, "a name for each day: {days}");
    // Agents read the same: flow usage and the usage tool.
    let v: serde_json::Value =
        s.http.get(s.url("/api/usage")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    let pace = &v["plan"]["week"]["pace"];
    assert_eq!((pace["ahead_points"].as_f64(), pace["per_day_last_24h"].as_f64()), (Some(10.0), Some(30.0)), "{v}");
    assert!(pace["runs_out_at"].as_str().is_some() && pace["at_reset"].is_null(), "{v}");
}

#[tokio::test]
async fn a_reset_used_this_week_shows_on_every_page() {
    // The owner, 2026-12-27: "agentflow shows the wrong usage numbers since I manually used a reset
    // this week. is there any way we can detect this?"
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let cookie = s.owner_cookie().await;
    let (now, day) = (crate::util::now_ms(), 86_400_000_i64);
    let reset = (now + 2 * day) / 1000;
    s.db.run(async move |c| {
        let l = crate::plan::Limits {
            five_hour: None,
            seven_day: Some(crate::plan::Window { used_percentage: 94.0, resets_at: reset }),
        };
        crate::plan::store(c, &l, now - day, Some(now - day), None, "m").await
    })
    .await
    .unwrap();
    // As `flow statusline` sends it.
    let r = s
        .http
        .post(s.url("/api/usage/plan"))
        .bearer_auth(&token)
        .json(&json!({"rate_limits": {"seven_day": {"used_percentage": 12, "resets_at": reset}}, "replied_at": now - 1000, "machine": "m"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.json::<Value>().await.unwrap()["kept"], true);
    let page = owner_page(&s, &cookie, "/usage").await;
    assert!(page.contains("% of the week gone · reset used "), "{page}");
    assert!(page.contains("12% used since the reset, with an even pace at 0%"), "{page}");
    assert!(page.contains("The pace shows three hours after the reset."), "{page}");
    assert_eq!(page.matches(r#"class="even""#).count(), 2, "the even pace starts again: {page}");
    let home = owner_page(&s, &cookie, "/").await;
    assert!(home.contains("12% · ") && !home.contains("94% · "), "{home}");
    let v: Value = s.http.get(s.url("/api/usage")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["plan"]["week"]["used"], 12.0, "{v}");
    assert!(v["plan"]["week"]["pace"]["reset_used_at"].as_str().is_some(), "{v}");
}

#[tokio::test]
async fn usage_and_machine_pages_show_the_counts() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("imaginarium")).await;
    let sess = mcp_session(&s, &token).await;
    mcp_tool(&s, &token, &sess, "update_project", json!({"checkout": "/home/viber/office"})).await;
    let dir = std::path::PathBuf::from(&s.state.config.transcripts_dir).join("-home-viber-office");
    std::fs::create_dir_all(&dir).unwrap();
    let now = time::OffsetDateTime::now_utc().format(&time::format_description::well_known::Rfc3339).unwrap();
    std::fs::write(
        dir.join("s1.jsonl"),
        format!(
            "{{\"type\":\"assistant\",\"timestamp\":\"{now}\",\"sessionId\":\"s1\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":1200000,\"output_tokens\":5,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":9}}}}}}\n"
        ),
    )
    .unwrap();
    let stats = crate::web::usage_round(&s.state).await.unwrap();
    assert_eq!(stats.calls, 1);
    let cookie = s.owner_cookie().await;
    let get = |path: &'static str| {
        let (http, url, cookie) = (s.http.clone(), s.url(path), cookie.clone());
        async move { http.get(url).header(COOKIE, cookie).send().await.unwrap() }
    };
    let html = get("/usage").await.text().await.unwrap();
    assert!(html.contains("imaginarium") && html.contains("1.2 M"), "{html}");
    // One page (D-238): no Overview | Tasks tabs; the tasks are a card, all of them a dialog.
    assert!(!html.contains(r#"<nav class="tabs" aria-label="Usage">"#), "{html}");
    assert!(html.contains(r#"<h2 id="tasks-h">Tasks by cost</h2>"#), "{html}");
    assert!(html.contains("No tokens are counted against a task yet"), "{html}");
    assert!(html.contains(r#""Not in a task" $"#), "{html}");
    assert!(html.contains(r#"<a class="tk-all" href="/usage/tasks" data-dlg>"#), "{html}");
    assert!(html.contains(r#"href="/usage?days=14#tasks-h""#), "{html}");
    // Its tables sort by their headers (the table component): Per project, by cost too.
    assert!(html.contains(r#"<table class="table nums" data-sortable>"#), "{html}");
    assert!(html.contains(r#"<button type="button" class="th-sort" data-sort="num">Cost<span class="sort-i" aria-hidden="true"></span></button>"#), "{html}");
    let all = get("/usage/tasks").await.text().await.unwrap();
    assert!(
        all.contains("<div data-dlg-content data-dlg-size=\"lg\" class=\"tasks-all\">")
            && all.contains("Not in a task"),
        "{all}"
    );
    assert!(all.contains("in the last 7 days, last worked on first"), "{all}");
    assert!(all.contains(r#"<th scope="col" class="hide-phone tk-l" aria-sort="descending" data-default="descending"><button type="button" class="th-sort" data-sort="num">Worked"#), "{all}");
    assert!(all.contains("<tfoot><tr class=\"tk-out\">"), "Not in a task stays under the tasks: {all}");
    assert!(get("/usage/tasks?days=14").await.text().await.unwrap().contains("in the last 14 days"));
    // The old Tasks tab's address leads there.
    let old = get("/usage?tab=tasks&days=14").await;
    assert!(old.status().is_redirection());
    assert_eq!(old.headers()[reqwest::header::LOCATION], "/usage/tasks?days=14");
    // Days are the browser's: today's call is on today's local date at UTC+14 and at UTC−11 alike.
    for zone in ["Pacific/Kiritimati", "Pacific/Pago_Pago"] {
        let day = crate::tz::Tz::named(zone).unwrap().date(crate::util::now_ms());
        let res = s
            .http
            .get(s.url(&format!("/usage?day={day}")))
            .header(COOKIE, format!("{cookie}; af_tz={zone}"))
            .send()
            .await
            .unwrap();
        let html = res.text().await.unwrap();
        assert!(html.contains(&format!("Hours in {zone}")) && html.contains("1.2 M"), "{zone}: {html}");
    }
    // The phone's More tab lists the sections that don't fit in the tab bar.
    let more = get("/more").await.text().await.unwrap();
    assert!(more.contains("Conversations") && more.contains("class=\"tabbar\""), "{more}");
    let res = get("/machines").await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = res.text().await.unwrap();
    // AgentFlow's figures, live (machine.js swaps the parts marked data-live in).
    assert!(html.contains("GB free of") && html.matches(r#"<div class="card pad mtile"#).count() == 5, "{html}");
    assert!(html.contains(r#"<div class="mtiles" id="tiles" data-live"#), "{html}");
    let res = s.http.get(s.url("/machines")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let html = get("/p/imaginarium").await.text().await.unwrap();
    assert!(html.contains("Tokens, 7 days") && html.contains("1.2 M"));
    // Agents don't see it.
    let res = s.http.get(s.url("/usage")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

/// The owner, 2026-12-15: "let's replace Last 14 days in usage with last 30 days". A call 20 days
/// ago is in the 30-day tiles, one 40 days ago isn't, and neither is in the week.
#[tokio::test]
async fn the_usage_tiles_count_the_last_30_days() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("imaginarium")).await;
    let sess = mcp_session(&s, &token).await;
    mcp_tool(&s, &token, &sess, "update_project", json!({"checkout": "/home/viber/office"})).await;
    let dir = std::path::PathBuf::from(&s.state.config.transcripts_dir).join("-home-viber-office");
    std::fs::create_dir_all(&dir).unwrap();
    let ago = |days: i64| {
        (time::OffsetDateTime::now_utc() - time::Duration::days(days))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    };
    let line = |id: &str, at: String| {
        format!(
            "{{\"type\":\"assistant\",\"timestamp\":\"{at}\",\"sessionId\":\"s1\",\"message\":{{\"id\":\"{id}\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":1000000,\"output_tokens\":5,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":4000000}}}}}}\n"
        )
    };
    std::fs::write(dir.join("s1.jsonl"), line("m1", ago(20)) + &line("m2", ago(40))).unwrap();
    assert_eq!(crate::web::usage_round(&s.state).await.unwrap().calls, 2);
    let cookie = s.owner_cookie().await;
    let page = |path: String| {
        let req = s.http.get(s.url(&path)).header(COOKIE, &cookie);
        async move { req.send().await.unwrap().text().await.unwrap() }
    };
    // Each tile's (label, value), as the page shows them.
    let tiles = |html: &str| -> Vec<(String, String)> {
        html.split(r#"<div class="card pad tile"><span class="label">"#)
            .skip(1)
            .map(|t| {
                let (label, rest) = t.split_once("</span>").unwrap();
                let value = rest.split_once('>').unwrap().1.split_once("</strong>").unwrap().0;
                (label.to_string(), value.to_string())
            })
            .collect()
    };
    let html = page("/usage".into()).await;
    let t = tiles(&html);
    let labels: Vec<&str> = t.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(labels, ["Today", "Last 7 days", "Last 30 days", "Cache reads, 30 days"], "{html}");
    // What that one call cost, as its own day shows it.
    let day = crate::tz::Tz::named("UTC").unwrap().date(crate::util::now_ms() - 20 * 86_400_000);
    let one = tiles(&page(format!("/usage?day={day}")).await)[0].1.clone();
    assert!(one.starts_with('$') && one != t[1].1, "the call costs something: {one}, the week {}", t[1].1);
    assert_eq!(t[2].1, one, "only the call 20 days ago: {html}");
    assert_eq!(t[3].1, "4.0 M", "{html}");
}
