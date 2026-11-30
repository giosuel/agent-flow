//! Machines, builders and jobs.

use super::*;

#[tokio::test]
async fn jobs_run_on_a_builder_and_bring_back_what_was_asked() {
    use std::os::unix::fs::PermissionsExt;
    let s = TestServer::start().await;
    crate::remote::spawn(s.state.clone());
    let agent = s.token(TokenKind::Project, Some("imaginarium")).await;
    let other = s.token(TokenKind::Project, Some("vinculum")).await;
    // A real builder, in this process, in a home of its own; systemd-run and systemctl there just
    // run the command / do nothing. Its name is this test's alone: the hub is the process's.
    let name = "hq-jobs";
    let home = s.state.config.data_dir().join("hq-home");
    let bin = home.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let write = |file: &str, text: &str| {
        let p = bin.join(file);
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    write("systemd-run", "#!/bin/sh\nwhile [ \"$1\" != \"--\" ]; do shift; done\nshift\nexec \"$@\"\n");
    write("systemctl", "#!/bin/sh\nexit 0\n");
    write("nvidia-smi", "#!/bin/sh\nexit 1\n");
    let secret =
        s.db.call(move |c| {
            let tx = c.transaction()?;
            let b = crate::config::BuildServer {
                name: name.into(),
                min_threads: 0.0,
                min_memory_gb: 0.0,
                reserve_memory_gb: 0.0,
                ..Default::default()
            };
            crate::remote::add_daemon(&tx, &b)?;
            let (_, secret) = crate::auth::create_token(&tx, TokenKind::Builder, name, None)?;
            tx.commit()?;
            Ok(secret)
        })
        .await
        .unwrap();
    crate::remote::reload(&s.state).await;
    let token_file = home.join("builder.token");
    std::fs::write(&token_file, &secret).unwrap();
    let cfg = crate::builder::Config {
        url: s.base.clone(),
        name: name.into(),
        token_file: token_file.display().to_string(),
        home: Some(home.clone()),
    };
    let builder = tokio::spawn(crate::builder::run(cfg));
    for _ in 0..100 {
        if crate::builders::hub().is_online(name) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(crate::builders::hub().is_online(name), "the builder connected");

    // The agent's checkout: a commit, then a change and a new file not committed yet.
    let work = s.state.config.data_dir().join("checkout");
    std::fs::create_dir_all(work.join("crate")).unwrap();
    git_in(&work, &["init", "-q"]);
    std::fs::write(work.join("a.txt"), "committed\n").unwrap();
    std::fs::write(work.join(".gitignore"), "target/\n").unwrap();
    std::fs::write(work.join("crate/c.txt"), "c\n").unwrap();
    git_in(&work, &["add", "."]);
    git_in(&work, &["commit", "-q", "-m", "init"]);
    git_in(&work, &["tag", "v0.1.0"]);
    std::fs::write(work.join("a.txt"), "changed, not committed\n").unwrap();
    std::fs::write(work.join("new.txt"), "new\n").unwrap();
    std::fs::create_dir_all(work.join("crates/gone/src")).unwrap();
    std::fs::write(work.join("crates/gone/src/lib.rs"), "// a crate deleted later\n").unwrap();
    std::fs::create_dir_all(work.join("target")).unwrap();
    std::fs::write(work.join("target/junk"), "never sent").unwrap();

    let cmd = "cat ../a.txt ../new.txt; git describe --tags; echo 'warning: careful'; ls ../target 2>&1 | head -1; mkdir -p ../../target/release && echo built > ../../target/release/app";
    // What flow remote does: upload the snapshot (only what the server lacks), then start.
    let start = |dir: std::path::PathBuf, token: String| {
        let s = &s;
        async move {
            let (base, t2) = (s.base.clone(), token.clone());
            let d2 = dir.clone();
            let (top, sub, up) = tokio::task::spawn_blocking(move || {
                let client = crate::cli::Client::with_token(&base, &t2);
                let (top, sub) = crate::snapshot::top_of(&d2).unwrap();
                let up = match crate::snapshot::target(&client, None).unwrap() {
                    Some((_, true, base)) => Some(crate::snapshot::upload(&client, &top, &base).unwrap()),
                    _ => None,
                };
                (top, sub, up)
            })
            .await
            .unwrap();
            s.http
                .post(s.url("/api/remote/jobs"))
                .bearer_auth(token)
                .json(&json!({"name": "Snapshot check", "dir": top, "subdir": sub, "command": ["sh", "-c", cmd], "fetch": ["target/release/app"],
                    "manifest": up.as_ref().map(|u| u.manifest.clone()).unwrap_or_default(),
                    "bundle": up.as_ref().map(|u| u.bundle.clone()).unwrap_or_default()}))
                .send()
                .await
                .unwrap()
        }
    };
    // A project without a build server picked is told which builders are online (not "offline").
    let res = start(work.join("crate"), agent.clone()).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let v: Value = res.json().await.unwrap();
    assert_eq!(v["none_picked"], true, "{v}");
    assert!(v["online"].as_array().unwrap().iter().any(|n| n == name), "{v}");
    let hint =
        s.db.call(|c| crate::remote::build_hint(c, crate::projects::get(c, "imaginarium")?.unwrap().id)).await.unwrap();
    assert!(hint["how"].as_str().unwrap().contains("--server"), "{hint}");
    s.db.call(|c| {
        let p = crate::projects::get(c, "imaginarium")?.unwrap();
        crate::remote::set_project_server(c, p.id, name)
    })
    .await
    .unwrap();
    // Every job needs a name, its title (the owner, 2026-11-25, D-275).
    let unnamed = s
        .http
        .post(s.url("/api/remote/jobs"))
        .bearer_auth(&agent)
        .json(&json!({"dir": "/x", "command": ["true"], "setup": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(unnamed.status(), StatusCode::BAD_REQUEST);
    // A flow from before names can't add --name: it's told to update first (02-5).
    let why = unnamed.text().await.unwrap();
    assert!(why.contains("give the job a name") && why.contains("flow update"), "{why}");
    let empty = s
        .http
        .post(s.url("/api/remote/jobs"))
        .bearer_auth(&agent)
        .json(&json!({"name": " ", "dir": "/x", "command": ["true"], "setup": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
    let why = empty.text().await.unwrap();
    assert!(why.contains("give the job a name") && !why.contains("flow update"), "{why}");
    let res = start(work.join("crate"), agent.clone()).await;
    assert_eq!(res.status(), StatusCode::OK, "{}", res.text().await.unwrap());
    let id = res.json::<Value>().await.unwrap()["id"].as_i64().unwrap();

    // Another project's agent can't read or stop it.
    let res = s.http.get(s.url(&format!("/api/remote/jobs/{id}/output"))).bearer_auth(&other).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // Follow it as the CLI does.
    let mut text = String::new();
    let mut after = 0;
    let last = loop {
        let o: Value = s
            .http
            .get(s.url(&format!("/api/remote/jobs/{id}/output?after={after}")))
            .bearer_auth(&agent)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        text.push_str(o["text"].as_str().unwrap());
        after = o["next"].as_u64().unwrap();
        if o["finished"].as_bool().unwrap() && o["text"].as_str().unwrap().is_empty() {
            break o;
        }
        assert!(text.len() < 1_000_000);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    };
    assert_eq!(last["state"], "done", "{last}\n{text}");
    assert!(
        text.contains("changed, not committed") && text.contains("new\n"),
        "uncommitted changes went over:\n{text}"
    );
    assert!(text.contains("v0.1.0"), "tags went over:\n{text}");
    assert!(text.contains("No such file") || !text.contains("junk"), "ignored files stay here:\n{text}");
    // Its page (D-275): its name as the title, the command among its facts, the output numbered in
    // the code view a note's log uses, a warning in its tone.
    let cookie = s.owner_cookie().await;
    let page = owner_page(&s, &cookie, &format!("/machines/jobs/{id}")).await;
    assert!(page.contains(r#"<h1 class="rec-title note-title">Snapshot check</h1>"#), "{page}");
    assert!(
        page.contains("<dt>Command</dt>") && page.contains(r#"<div class="codeview cv-scroll" id="job-log""#),
        "{page}"
    );
    assert!(page.contains(r#"<span class="cv-t lv-warn">warning: careful</span>"#), "{page}");
    // Under its machine (D-277); what points somewhere is a chip (D-279).
    assert!(
        page.contains(&format!(
            r#"<li><a href="/machines" title="Machines">Machines</a></li><li><a href="/machines/{name}" title="{name}">{name}</a></li><li><span aria-current="page" title="Job #{id}">Job #{id}</span></li>"#
        )),
        "{page}"
    );
    assert!(
        page.contains(r#"<dt>Project</dt><dd><a class="chip link" href="/p/imaginarium"><svg class="i""#),
        "the project it belongs to: {page}"
    );
    assert!(page.contains(r#"<dt>Started by</dt><dd><span class="chip"><svg class="i""#), "{page}");
    assert!(page.contains(r#"s project agent</span></span></dd>"#), "{page}");
    assert!(
        page.contains(&format!(r#"<dt>Server</dt><dd><a class="chip link" href="/machines/{name}"><svg class="i""#)),
        "{page}"
    );
    assert!(page.contains(r#"<span class="cv-n">1</span>"#), "{page}");
    // flow remote fetches what came back.
    let job = s.db.call(move |c| crate::remote::get(c, id)).await.unwrap().unwrap();
    let (base, t2, w2) = (s.base.clone(), agent.clone(), work.clone());
    tokio::task::spawn_blocking(move || {
        let client = crate::cli::Client::with_token(&base, &t2);
        crate::snapshot::fetch_results(&client, id, &w2, &job.fetch, &job.artifacts).unwrap()
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(work.join("target/release/app")).unwrap(), "built\n", "brought back");
    assert_eq!(last["warnings"], 1);

    // The Log has the job's own entry with its lines worth seeing, the warning among them; the
    // lines themselves are in the job's file only (T-180).
    let rows: Vec<(String, String, String)> =
        s.db.call(|c| {
            let mut st = c.prepare("SELECT action, severity, summary FROM log WHERE via = 'build' ORDER BY seq")?;
            let r = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
            Ok(r)
        })
        .await
        .unwrap();
    assert!(rows.iter().all(|(a, _, _)| a != "output"), "{rows:?}");
    assert!(rows.iter().any(|(a, _, t)| a == "run" && t.contains(" · ok · ")), "{rows:?}");
    let detail: String =
        s.db.call(|c| {
            Ok(c.query_row("SELECT detail FROM log WHERE via = 'build' AND detail IS NOT NULL", [], |r| r.get(0))?)
        })
        .await
        .unwrap();
    let lines: Vec<String> = serde_json::from_str::<Value>(&detail).unwrap()["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap().to_owned())
        .collect();
    let mut unique = lines.clone();
    unique.dedup();
    assert_eq!(lines.len(), unique.len(), "no line twice: {lines:?}");
    assert!(lines.iter().any(|l| l == "warning: careful"));

    // A second run with nothing changed: nothing there is rewritten (so nothing is rebuilt).
    let there = s.state.config.data_dir().join("hq-home/agentflow/imaginarium/work");
    let mtime = |f: &str| std::fs::metadata(there.join(f)).unwrap().modified().unwrap();
    let before = (mtime("a.txt"), mtime("crate/c.txt"), mtime("new.txt"));
    // And a file deleted here goes there too, with folders it leaves empty.
    std::fs::remove_file(work.join("new.txt")).unwrap();
    std::fs::remove_dir_all(work.join("crates")).unwrap();
    assert!(there.join("crates/gone/src/lib.rs").exists());
    let res = start(work.clone(), agent.clone()).await;
    let id2 = res.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
    for _ in 0..200 {
        let j = s.db.call(move |c| crate::remote::get(c, id2)).await.unwrap().unwrap();
        if j.is_finished() {
            assert_eq!(j.state, "done", "{}", j.reason);
            assert_eq!(
                (mtime("a.txt"), mtime("crate/c.txt")),
                (before.0, before.1),
                "unchanged files keep their times"
            );
            assert!(!there.join("new.txt").exists(), "deleted here, deleted there");
            assert!(!there.join("crates").exists(), "no empty folders left behind");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    // Offline: refused at once, so the agent builds here.
    builder.abort();
    for _ in 0..100 {
        if !crate::builders::hub().is_online(name) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let res = start(work.clone(), agent.clone()).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// Machines (D-277): an overview without job tables, a card per build machine; a page per
/// machine with its history, filtered and paged; jobs under /machines; the old addresses lead
/// there; pausing is an icon button that comes back to the page it was pressed on (D-278).
#[tokio::test]
async fn machines_are_an_overview_and_a_page_each() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    s.token(TokenKind::Project, Some("vinculum")).await;
    // The jobs go back 29 minutes: just after midnight some would be yesterday's, and the overview
    // counts today's. Start them half an hour into the day at the earliest.
    let now = crate::util::now_ms().max(crate::tz::Tz::default().day_start(crate::util::now_ms()) + 31 * 60_000);
    s.db.call(move |c| {
        for name in ["hq", "box-2"] {
            crate::remote::add_daemon(c, &crate::config::BuildServer { name: name.into(), ..Default::default() })?;
        }
        let pid = crate::projects::get(c, "vinculum")?.unwrap().id;
        // 25 jobs on hq, the oldest first: every fifth failed, the newest still waiting.
        for i in 1..=25i64 {
            let state = if i == 25 {
                "queued"
            } else if i % 5 == 0 {
                "failed"
            } else {
                "done"
            };
            c.execute(
                "INSERT INTO remote_jobs (server, project_id, actor, dir, command, state, reason, created_at, started_at, finished_at, name)
                 VALUES ('hq', ?1, 'vinculum', '/w', '[\"cargo\",\"test\"]', ?2, ?3, ?4, ?4, ?5, ?6)",
                rusqlite::params![
                    pid,
                    state,
                    if state == "failed" { "exit code 101" } else { "" },
                    now - (30 - i) * 60_000,
                    if state == "queued" { None } else { Some(now - (30 - i) * 60_000 + 30_000) },
                    format!("Job number {i}")
                ],
            )?;
        }
        Ok(())
    })
    .await
    .unwrap();
    crate::remote::reload(&s.state).await;
    let ids: Vec<i64> =
        s.db.call(|c| {
            let mut st = c.prepare("SELECT id FROM remote_jobs ORDER BY id")?;
            let r = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
            Ok(r)
        })
        .await
        .unwrap();
    let get = |path: &str| {
        let (http, url, cookie) = (s.http.clone(), s.url(path), cookie.clone());
        async move { http.get(url).header(COOKIE, cookie).send().await.unwrap() }
    };

    // The overview: AgentFlow's figures and a card per build machine, no job tables.
    let html = get("/machines").await.text().await.unwrap();
    assert!(html.contains("<h1>Machines</h1>") && html.contains("AgentFlow runs on "), "{html}");
    assert!(html.contains("2 build machines, 0 online") && html.contains("nothing running, 1 waiting"), "{html}");
    assert_eq!(html.matches(r#"<section class="card mcard off""#).count(), 2, "dimmed while offline: {html}");
    assert!(html.contains(r#""><a href="/machines/hq">hq</a></h2><span class="sub">offline</span>"#), "{html}");
    assert!(html.contains(r#"<a class="act ilink" href="/machines/box-2"><span>Its builds</span>"#), "{html}");
    assert!(html.contains("Today 25 jobs, 4 failed") && html.contains("No jobs today"), "{html}");
    assert!(!html.contains("<table") && !html.contains("data-sortable"), "no job tables: {html}");
    assert!(!html.contains("By project") && !html.contains("Claimed ports"), "D-283: {html}");
    // The nav says Machines, lit here.
    assert!(
        html.contains(r#"<a href="/machines" class="on" aria-current="page">"#)
            && html.contains("<span>Machines</span>"),
        "{html}"
    );
    let dash = get("/").await.text().await.unwrap();
    assert!(dash.contains(r#"<a href="/machines" aria-label="Machines" data-name="Machines">"#), "{dash}");
    assert!(!dash.contains(r#"href="/machine""#), "{dash}");
    assert!(get("/more").await.text().await.unwrap().contains(r#"<a href="/machines">"#));

    // Pausing: an icon button, back to the page it was pressed on (only a Machines page).
    let post = |path: &str, next: &str| {
        let (http, url, cookie, base) = (s.http.clone(), s.url(path), cookie.clone(), s.base.clone());
        let form = vec![("next", next.to_owned())];
        async move {
            let res = http.post(url).header(COOKIE, cookie).header(ORIGIN, base).form(&form).send().await.unwrap();
            assert_eq!(res.status(), StatusCode::SEE_OTHER);
            res.headers()[LOCATION].to_str().unwrap().to_owned()
        }
    };
    assert_eq!(post("/machines/hq/pause", "/machines/hq?show=failed").await, "/machines/hq?show=failed");
    let html = get("/machines").await.text().await.unwrap();
    assert!(
        html.contains(
            r#"<button class="ibtn" type="submit" title="Resume builds on hq" aria-label="Resume builds on hq">"#
        ) && html.contains("Builds are paused"),
        "{html}"
    );
    assert_eq!(post("/machines/hq/resume", "https://evil.example/").await, "/machines", "no open redirects");
    // A page open from before posts to the old address.
    assert_eq!(post("/machine/servers/hq/pause", "").await, "/machines");
    assert_eq!(post("/machine/servers/hq/resume", "").await, "/machines");
    assert_eq!(get("/machines/nowhere/pause").await.status(), StatusCode::METHOD_NOT_ALLOWED);

    // A machine's page: its path, its history 20 a page, newest first, with the pager.
    let html = get("/machines/hq").await.text().await.unwrap();
    assert!(
        html.contains(r#"<li><a href="/machines" title="Machines">Machines</a></li><li><span aria-current="page" title="hq">hq</span></li>"#)
            && html.contains(r#"<h1 class="rec-title note-title">hq</h1>"#),
        "{html}"
    );
    assert!(
        html.contains("25 jobs since ")
            && html.contains(r#"<h2 id="hist-h">Build history</h2><span class="sub">25 jobs</span>"#),
        "{html}"
    );
    assert!(html.contains(r#"<table class="table jobs" data-sortable>"#), "the table component: {html}");
    assert_eq!(html.matches(r#"<tr><th scope="row" data-v=""#).count(), 20, "{html}");
    assert!(html.contains(&format!(r#"<a href="/machines/jobs/{}">#{}</a>"#, ids[24], ids[24])), "the newest: {html}");
    assert!(!html.contains(&format!(r#"<a href="/machines/jobs/{}">#{}</a></th>"#, ids[4], ids[4])), "{html}");
    assert!(
        html.contains(r#"<span class="sub pager-range">1–20 of 25</span><span class="sub mono">page 1 of 2</span>"#)
            && html.contains(
                r##"<a class="ibtn" href="/machines/hq?page=2#history" title="Older jobs" aria-label="Older jobs">"##
            ),
        "{html}"
    );
    // Right now: the waiting job.
    assert!(html.contains("offline · 1 waiting") && html.contains("Job number 25"), "{html}");
    assert!(html.contains(r#"<dt>Starts a job</dt><dd>while 8 threads and 16 GB are free</dd>"#), "{html}");
    assert!(html.contains(r#"href="/settings?s=builders" data-settings"#), "{html}");
    let html = get("/machines/hq?page=2").await.text().await.unwrap();
    assert_eq!(html.matches(r#"<tr><th scope="row" data-v=""#).count(), 5, "{html}");
    assert!(
        html.contains("21–25 of 25") && html.contains(r##"href="/machines/hq#history" title="Newer jobs""##),
        "{html}"
    );
    // Filters: failed, then running or waiting; a page past the end is the last one.
    let html = get("/machines/hq?show=failed&page=9").await.text().await.unwrap();
    assert_eq!(html.matches(r#"<tr><th scope="row" data-v=""#).count(), 4, "{html}");
    assert!(
        html.contains("4 failed of 25") && html.contains(r#"<span class="sub pager-range">1–4 of 4</span></nav>"#),
        "{html}"
    );
    assert!(
        html.contains(r##"<a class="on" aria-current="true" href="/machines/hq?show=failed#history">Failed</a>"##),
        "{html}"
    );
    let html = get("/machines/hq?show=running&page=x").await.text().await.unwrap();
    assert_eq!(html.matches(r#"<tr><th scope="row" data-v=""#).count(), 1, "{html}");
    assert!(html.contains(r#"<span class="chip ">waiting</span>"#), "{html}");
    let html = get("/machines/box-2").await.text().await.unwrap();
    // The command as it works: every job needs a name (D-275).
    assert!(html.contains("No jobs yet: agents build here with flow remote --server box-2 --name … -- …"), "{html}");
    assert_eq!(get("/machines/nowhere").await.status(), StatusCode::NOT_FOUND);

    // The old addresses lead to the new ones.
    for (old, new) in [
        ("/machine", "/machines".to_owned()),
        ("/machine/now", "/machines".to_owned()),
        ("/machine/builds", "/machines".to_owned()),
        (&*format!("/machine/jobs/{}", ids[0]), format!("/machines/jobs/{}", ids[0])),
    ] {
        let res = get(old).await;
        assert!(res.status().is_redirection(), "{old}");
        assert_eq!(res.headers()[LOCATION], new.as_str(), "{old}");
    }
    let page = get(&format!("/machines/jobs/{}", ids[0])).await.text().await.unwrap();
    assert!(page.contains(r#"<li><a href="/machines/hq" title="hq">hq</a></li>"#), "{page}");
    // Its output answers at both addresses (a page open from before follows it there).
    for path in [format!("/machines/jobs/{}/output", ids[0]), format!("/machine/jobs/{}/output", ids[0])] {
        assert_eq!(get(&path).await.status(), StatusCode::OK, "{path}");
    }
    // Agents don't see the pages.
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let res = s.http.get(s.url("/machines/hq")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn builders_are_taken_over_and_picked_per_project() {
    let s = TestServer::start().await;
    crate::remote::spawn(s.state.clone());
    let cookie = s.owner_cookie().await;
    s.token(TokenKind::Project, Some("vinculum")).await;
    let post = |path: &str, form: Vec<(&'static str, String)>| {
        let s = &s;
        let (path, cookie) = (path.to_owned(), cookie.clone());
        async move {
            let res = s
                .http
                .post(s.url(&path))
                .header(COOKIE, &cookie)
                .header(ORIGIN, &s.base)
                .form(&form)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::SEE_OTHER, "{path}");
            res.headers()[LOCATION].to_str().unwrap().to_owned()
        }
    };
    // A former SSH builder: no token yet, so the card says to run flow builder add on it, and
    // flow builder add takes it over; one with a token can't be taken.
    s.db.call(|c| {
        c.execute(
            "INSERT INTO build_servers (name, ssh, key_file, root, min_threads, min_memory_gb, reserve_memory_gb, keep_days, created_at, kind)
             VALUES ('hq', 'builder@10.0.8.2', '', 'agentflow', 8, 16, 8, 14, 1, 'ssh')",
            [],
        )?;
        c.execute_batch(include_str!("../../../migrations/024_no_ssh_builders.sql"))?;
        Ok(())
    })
    .await
    .unwrap();
    crate::remote::reload(&s.state).await;
    let page =
        s.http.get(s.url("/settings?s=builders")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("waiting for flow builder add") && !page.contains("builder@10.0.8.2"), "no SSH left");
    assert!(!page.contains("Add a build server"), "no SSH form");
    s.db.call(|c| {
        // "HQ" from flow builder add takes over "hq", whatever the case.
        assert_eq!(crate::remote::same_name(c, "HQ")?.as_deref(), Some("hq"));
        let b = crate::config::BuildServer { name: "hq".into(), ..Default::default() };
        crate::remote::add_daemon(c, &b)?;
        crate::auth::create_token(c, TokenKind::Builder, "hq", None)?;
        assert!(crate::remote::add_daemon(c, &b).is_err(), "taken once it has a token");
        Ok(())
    })
    .await
    .unwrap();
    // A project picks it in its Settings; the Settings card lists the project.
    let page =
        s.http.get(s.url("/p/vinculum/settings")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("<option value=\"hq\""));
    let form = vec![
        ("name", "Vinculum".into()),
        ("description", String::new()),
        ("repo", String::new()),
        ("checkout", String::new()),
        ("machine", String::new()),
        ("stack", String::new()),
        ("platform", String::new()),
        ("model", String::new()),
        ("effort", String::new()),
        ("pm_rules", String::new()),
        ("git_rules", String::new()),
        ("ports", String::new()),
        ("build_product", String::new()),
        ("build_server", "hq".into()),
    ];
    assert!(post("/p/vinculum/settings", form).await.contains("settings=saved"));
    let pick =
        s.db.call(|c| crate::remote::project_server(c, crate::projects::get(c, "vinculum")?.unwrap().id))
            .await
            .unwrap();
    assert_eq!(pick.as_deref(), Some("hq"));
    let page =
        s.http.get(s.url("/settings?s=builders")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains(r#"<span class="chip">Vinculum</span>"#), "the project in the builder's Used by");
    // Limits, then removal: its token goes, the project builds locally again.
    assert!(
        post(
            "/settings/build-servers/hq/limits",
            vec![
                ("min_threads", "4".into()),
                ("min_memory_gb", "8".into()),
                ("reserve_memory_gb", "4".into()),
                ("keep_days", "7".into())
            ]
        )
        .await
        .contains("bs=saved")
    );
    assert_eq!(crate::remote::servers(&s.state)[0].min_threads, 4.0);
    assert!(post("/settings/build-servers/hq/remove", vec![]).await.contains("bs=removed"));
    assert!(crate::remote::servers(&s.state).is_empty());
    assert!(!s.db.call(|c| crate::remote::has_token(c, "hq")).await.unwrap(), "its token is revoked");
    let pick =
        s.db.call(|c| crate::remote::project_server(c, crate::projects::get(c, "vinculum")?.unwrap().id))
            .await
            .unwrap();
    assert_eq!(pick, None);
}

/// T-180, 02-7: a job's output is one file, kept a month after the job ended. Its page shows a long
/// output's tail numbered as in the whole, the whole is a link away, and the cleanup removes old
/// jobs' output (and the Log's single lines from before), never a running job's.
#[tokio::test]
async fn job_output_is_one_file_kept_a_month() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let agent = s.token(TokenKind::Project, Some("vinculum")).await;
    let other = s.token(TokenKind::Project, Some("imaginarium")).await;
    let (now, day) = (crate::util::now_ms(), 86_400_000);
    // A job that ended 40 days ago, one that ended yesterday, one that has run for 40 days.
    let ids: Vec<i64> =
        s.db.call(move |c| {
            crate::remote::add_daemon(c, &crate::config::BuildServer { name: "hq-out".into(), ..Default::default() })?;
            let pid = crate::projects::get(c, "vinculum")?.unwrap().id;
            let mut ids = Vec::new();
            for (state, ended) in [("done", Some(now - 40 * day)), ("failed", Some(now - day)), ("running", None)] {
                c.execute(
                    "INSERT INTO remote_jobs (server, project_id, actor, dir, command, state, reason, created_at, started_at, finished_at, name, lines)
                     VALUES ('hq-out', ?1, 'vinculum', '/w', '[\"cargo\",\"test\"]', ?2, '', ?3, ?3, ?4, 'Tests', 60000)",
                    rusqlite::params![pid, state, now - 41 * day, ended],
                )?;
                ids.push(c.last_insert_rowid());
            }
            // Single lines in the Log, as jobs wrote them before: one old, one recent.
            for at in [now - 40 * day, now - day] {
                let e = crate::activity::Entry::new(
                    &crate::auth::Actor::System("vinculum"),
                    crate::activity::Via::Build,
                    crate::activity::Action::Output,
                    format!("a line at {at}"),
                );
                let seq = crate::activity::write_conn(c, &e)?;
                c.execute("UPDATE log SET at = ?1 WHERE seq = ?2", [at, seq])?;
            }
            Ok(ids)
        })
        .await
        .unwrap();
    let data = s.state.config.data_dir();
    let whole: String = (1..=60000).map(|i| format!("line {i}\n")).collect();
    for id in &ids {
        let p = crate::remote::log_path(&data, *id);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, &whole).unwrap();
    }
    let get = |path: String, auth: (&'static str, String)| {
        let (http, url) = (s.http.clone(), s.url(&path));
        async move {
            let req = http.get(url);
            let req = if auth.0 == "cookie" { req.header(COOKIE, auth.1) } else { req.bearer_auth(auth.1) };
            req.send().await.unwrap()
        }
    };

    // Its page: the last 512 KB, numbered as in the whole; the line it starts in gives way to a note.
    let page = owner_page(&s, &cookie, &format!("/machines/jobs/{}", ids[1])).await;
    assert!(page.contains(r#"<span class="cv-n">60000</span><span class="cv-t">line 60000</span>"#), "{page}");
    let first = page.split(r#"<span class="cv-t">line "#).nth(1).unwrap().split('<').next().unwrap();
    assert!(first.parse::<usize>().unwrap() > 1, "{first}");
    assert!(
        page.contains(&format!(
            r#"<span class="cv-n"></span><span class="cv-t cv-dim">· … the start is in the whole output</span><span class="cv-n">{first}</span><span class="cv-t">line {first}</span>"#
        )),
        "{page}"
    );
    assert!(page.contains(r#"data-n="60000""#), "the page's script numbers on from there: {page}");
    assert!(
        page.contains(&format!(
            r#"<a class="act hide-phone" href="/machines/jobs/{}/output.txt" title="The whole output as text">Whole output</a>"#,
            ids[1]
        )),
        "{page}"
    );
    // The whole, as text: for those who may read the job.
    let res = get(format!("/machines/jobs/{}/output.txt", ids[1]), ("cookie", cookie.clone())).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[CONTENT_TYPE], "text/plain; charset=utf-8");
    assert_eq!(res.text().await.unwrap(), whole);
    let res = get(format!("/machines/jobs/{}/output.txt", ids[1]), ("bearer", agent.clone())).await;
    assert_eq!(res.status(), StatusCode::OK);
    let res = get(format!("/machines/jobs/{}/output.txt", ids[1]), ("bearer", other.clone())).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // The cleanup: the job that ended 40 days ago loses its output; the others keep theirs.
    let d2 = data.clone();
    let removed = s.db.call(move |c| crate::remote::remove_old_output(c, &d2, now)).await.unwrap();
    assert_eq!(removed, 1);
    let kept: Vec<bool> = ids.iter().map(|id| crate::remote::log_path(&data, *id).exists()).collect();
    assert_eq!(kept, [false, true, true], "a running job's file stays whatever its age");
    let lines: Vec<String> =
        s.db.call(|c| {
            let mut st = c.prepare("SELECT summary FROM log WHERE action = 'output'")?;
            let r = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
            Ok(r)
        })
        .await
        .unwrap();
    assert_eq!(lines, [format!("a line at {}", now - day)]);
    let page = owner_page(&s, &cookie, &format!("/machines/jobs/{}", ids[0])).await;
    assert!(page.contains("Its output was removed 30 days after it ended."), "{page}");
    let res = get(format!("/machines/jobs/{}/output.txt", ids[0]), ("cookie", cookie.clone())).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    // flow remote reads on from where it was, whatever the age.
    let o: Value = get(format!("/api/remote/jobs/{}/output?after=0", ids[2]), ("bearer", agent.clone()))
        .await
        .json()
        .await
        .unwrap();
    assert!(o["text"].as_str().unwrap().starts_with("line 1\nline 2\n"), "{o}");
}

/// 02-3, 05-8, 02-8: asking for a job's output keeps the job alive (see remote::ORPHANED_AFTER_MS)
/// only when its own project asks, while it runs: not another project's poll, not a number that
/// isn't a job, not a job that's over.
#[tokio::test]
async fn only_a_jobs_own_poll_keeps_it_alive() {
    let s = TestServer::start().await;
    let agent = s.token(TokenKind::Project, Some("vinculum")).await;
    let other = s.token(TokenKind::Project, Some("imaginarium")).await;
    let now = crate::util::now_ms();
    let ids: Vec<i64> =
        s.db.call(move |c| {
            crate::remote::add_daemon(c, &crate::config::BuildServer { name: "hq-poll".into(), ..Default::default() })?;
            let pid = crate::projects::get(c, "vinculum")?.unwrap().id;
            let mut ids = Vec::new();
            for state in ["running", "done"] {
                c.execute(
                    "INSERT INTO remote_jobs (server, project_id, actor, dir, command, state, reason, created_at, name)
                     VALUES ('hq-poll', ?1, 'vinculum', '/w', '[\"cargo\",\"test\"]', ?2, '', ?3, 'Tests')",
                    rusqlite::params![pid, state, now],
                )?;
                ids.push(c.last_insert_rowid());
            }
            Ok(ids)
        })
        .await
        .unwrap();
    let poll = |id: i64, token: String| {
        let (http, url) = (s.http.clone(), s.url(&format!("/api/remote/jobs/{id}/output?after=0")));
        async move { http.get(url).bearer_auth(token).send().await.unwrap().status() }
    };
    let followed = || s.state.remote.lock().unwrap().followed.keys().copied().collect::<Vec<i64>>();
    assert_eq!(poll(ids[0], other.clone()).await, StatusCode::FORBIDDEN);
    assert_eq!(poll(ids[1] + 1000, other.clone()).await, StatusCode::NOT_FOUND);
    assert_eq!(poll(ids[1], agent.clone()).await, StatusCode::OK);
    assert!(followed().is_empty(), "{:?}", followed());
    assert_eq!(poll(ids[0], agent.clone()).await, StatusCode::OK);
    assert_eq!(followed(), [ids[0]]);
}

/// T-178: snapshot uploads and the results builders send keep the free-space floor, as builds,
/// notes and screenshots do.
#[tokio::test]
async fn blob_uploads_keep_the_free_space_floor() {
    // A floor no disk has free.
    let s = TestServer::start_with(|c, _| c.build_free_gb = 1 << 20).await;
    let agent = s.token(TokenKind::Project, Some("vinculum")).await;
    let data = vec![0u8; 1 << 20];
    let mut pack = Vec::new();
    crate::blobs::pack_bytes(&[(crate::blobs::sha_of(&data), data)], &mut pack).unwrap();
    let res = s.http.post(s.url("/api/remote/blobs")).bearer_auth(&agent).body(pack.clone()).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(res.json::<Value>().await.unwrap()["error"], "the server's disk is nearly full; not storing it");
    // A builder's result for one of its jobs.
    let (secret, id) =
        s.db.call(move |c| {
            crate::remote::add_daemon(c, &crate::config::BuildServer { name: "hq-full".into(), ..Default::default() })?;
            let (_, secret) = crate::auth::create_token(c, TokenKind::Builder, "hq-full", None)?;
            let pid = crate::projects::get(c, "vinculum")?.unwrap().id;
            c.execute(
                "INSERT INTO remote_jobs (server, project_id, actor, dir, command, state, reason, created_at, name)
                 VALUES ('hq-full', ?1, 'vinculum', '/w', '[\"cargo\",\"build\"]', 'running', '', 0, 'Build')",
                [pid],
            )?;
            Ok((secret, c.last_insert_rowid()))
        })
        .await
        .unwrap();
    let res = s
        .http
        .post(s.url(&format!("/api/builders/results/{id}/target_release_app.tar.zst")))
        .bearer_auth(&secret)
        .body(pack)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::INSUFFICIENT_STORAGE, "{}", res.text().await.unwrap());
}
