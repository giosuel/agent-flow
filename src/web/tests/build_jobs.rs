//! Machines, builders and jobs.

use super::*;
use crate::q;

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
    write("systemd-run", SYSTEMD_RUN);
    write("systemctl", SYSTEMCTL);
    write("nvidia-smi", "#!/bin/sh\nexit 1\n");
    let secret =
        s.db.run(async move |c| {
            let mut tx = crate::sql::tx(c).await?;
            let b = crate::config::BuildServer {
                name: name.into(),
                min_threads: 0.0,
                min_memory_gb: 0.0,
                reserve_memory_gb: 0.0,
                ..Default::default()
            };
            crate::remote::add_daemon(&mut tx, &b).await?;
            let (_, secret) = crate::auth::create_token(&mut tx, TokenKind::Builder, name, None).await?;
            tx.commit().await?;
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
    // A project without a build server is told so (78, not "offline": it builds here), and may
    // not use one that's online but not its own (D-327).
    let res = start(work.join("crate"), agent.clone()).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let v: Value = res.json().await.unwrap();
    assert_eq!(v["none_picked"], true, "{v}");
    let hint =
        s.db.run(async |c| {
            let id = crate::projects::get(c, "imaginarium").await?.unwrap().id;
            crate::remote::build_hint(c, id).await
        })
        .await
        .unwrap();
    assert!(hint["how"].as_str().unwrap().contains("build here"), "{hint}");
    s.db.run(async |c| {
        let p = crate::projects::get(c, "imaginarium").await?.unwrap();
        crate::remote::set_project_builders(c, p.id, &[name.to_owned()], name).await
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
    let job = s.db.run(async move |c| crate::remote::get(c, id).await).await.unwrap().unwrap();
    let (base, t2, w2) = (s.base.clone(), agent.clone(), work.clone());
    tokio::task::spawn_blocking(move || {
        let client = crate::cli::Client::with_token(&base, &t2);
        crate::snapshot::fetch_results(&client, id, &w2, &job.fetch, &job.artifacts).unwrap()
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(work.join("target/release/app")).unwrap(), "built\n", "brought back");
    // Sent in full, it goes an hour later; asked for after that, the answer says why it's gone.
    let results = crate::results::dir(&s.state.config.data_dir());
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(2 * 3600);
    assert_eq!(crate::results::clean(&results, later).0, 1, "marked as sent");
    let res = s
        .http
        .get(s.url(&format!("/api/remote/jobs/{id}/results/target_release_app.tar.zst")))
        .bearer_auth(&agent)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::GONE);
    assert_eq!(last["warnings"], 1);

    // The Log has the job's own entry with its lines worth seeing, the warning among them; the
    // lines themselves are in the job's file only (T-180).
    let rows: Vec<(String, String, String)> =
        s.db.run(async |c| {
            let r = q!("SELECT action, severity, summary FROM log WHERE via = 'build' ORDER BY seq")
                .rows(c)
                .await
                .map(|v| {
                    v.into_iter().map(|r| -> anyhow::Result<_> {
                        let r = &r;
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                })?
                .collect::<Result<_, _>>()?;
            Ok(r)
        })
        .await
        .unwrap();
    assert!(rows.iter().all(|(a, _, _)| a != "output"), "{rows:?}");
    assert!(rows.iter().any(|(a, _, t)| a == "run" && t.contains(" · ok · ")), "{rows:?}");
    let detail: String =
        s.db.run(async |c| Ok(q!("SELECT detail FROM log WHERE via = 'build' AND detail IS NOT NULL").one(c).await?))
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
        let j = s.db.run(async move |c| crate::remote::get(c, id2).await).await.unwrap().unwrap();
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
    s.db.run(async move |c| {
        for name in ["hq", "box-2"] {
            crate::remote::add_daemon(c, &crate::config::BuildServer { name: name.into(), ..Default::default() }).await?;
        }
        let pid = crate::projects::get(c, "vinculum").await?.unwrap().id;
        // 25 jobs on hq, the oldest first: every fifth failed, the newest still waiting.
        for i in 1..=25i64 {
            let state = if i == 25 {
                "queued"
            } else if i % 5 == 0 {
                "failed"
            } else {
                "done"
            };
            q!("INSERT INTO remote_jobs (server, project_id, actor, dir, command, state, reason, created_at, started_at, finished_at, name)
                 VALUES ('hq', ?1, 'vinculum', '/w', '[\"cargo\",\"test\"]', ?2, ?3, ?4, ?4, ?5, ?6)", pid, state, if state == "failed" { "exit code 101" } else { "" }, now - (30 - i) * 60_000, if state == "queued" { None } else { Some(now - (30 - i) * 60_000 + 30_000) }, format!("Job number {i}")).exec(c).await?;
        }
        Ok(())
    })
    .await
    .unwrap();
    crate::remote::reload(&s.state).await;
    let ids: Vec<i64> =
        s.db.run(async |c| {
            let r = q!("SELECT id FROM remote_jobs ORDER BY id")
                .col(c)
                .await
                .map(|v| v.into_iter().map(anyhow::Ok))?
                .collect::<Result<_, _>>()?;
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
    s.db.run(async |c| {
        q!("INSERT INTO build_servers (name, ssh, key_file, root, min_threads, min_memory_gb, reserve_memory_gb, keep_days, created_at, kind)
             VALUES ('hq', 'builder@10.0.8.2', '', 'agentflow', 8, 16, 8, 14, 1, 'ssh')").exec(c).await?;
        q!(include_str!("../../../migrations/024_no_ssh_builders.sql")).exec(c).await?;
        Ok(())
    })
    .await
    .unwrap();
    crate::remote::reload(&s.state).await;
    let page =
        s.http.get(s.url("/settings?s=builders")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("waiting for flow builder add") && !page.contains("builder@10.0.8.2"), "no SSH left");
    assert!(!page.contains("Add a build server"), "no SSH form");
    s.db.run(async |c| {
        // "HQ" from flow builder add takes over "hq", whatever the case.
        assert_eq!(crate::remote::same_name(c, "HQ").await?.as_deref(), Some("hq"));
        let b = crate::config::BuildServer { name: "hq".into(), ..Default::default() };
        crate::remote::add_daemon(c, &b).await?;
        crate::auth::create_token(c, TokenKind::Builder, "hq", None).await?;
        assert!(crate::remote::add_daemon(c, &b).await.is_err(), "taken once it has a token");
        Ok(())
    })
    .await
    .unwrap();
    // A project picks it in its Settings; the Settings card lists the project.
    let page =
        s.http.get(s.url("/p/vinculum/settings")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains(r#"name="builders" value="hq""#), "the builder as a checkbox");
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
        ("builders", "hq".into()),
        ("default_builder", "hq".into()),
    ];
    assert!(post("/p/vinculum/settings", form).await.contains("settings=saved"));
    let pick =
        s.db.run(async |c| {
            let id = crate::projects::get(c, "vinculum").await?.unwrap().id;
            crate::remote::project_server(c, id).await
        })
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
    assert!(!s.db.run(async |c| crate::remote::has_token(c, "hq").await).await.unwrap(), "its token is revoked");
    let pick =
        s.db.run(async |c| {
            let id = crate::projects::get(c, "vinculum").await?.unwrap().id;
            crate::remote::project_server(c, id).await
        })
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
        s.db.run(async move |c| {
            crate::remote::add_daemon(c, &crate::config::BuildServer { name: "hq-out".into(), ..Default::default() }).await?;
            let pid = crate::projects::get(c, "vinculum").await?.unwrap().id;
            let mut ids = Vec::new();
            for (state, ended) in [("done", Some(now - 40 * day)), ("failed", Some(now - day)), ("running", None)] {
                let new_id = q!("INSERT INTO remote_jobs (server, project_id, actor, dir, command, state, reason, created_at, started_at, finished_at, name, output_lines)
                     VALUES ('hq-out', ?1, 'vinculum', '/w', '[\"cargo\",\"test\"]', ?2, '', ?3, ?3, ?4, 'Tests', 60000)", pid, state, now - 41 * day, ended).insert(c).await?;
                ids.push(new_id);
            }
            // Single lines in the Log, as jobs wrote them before: one old, one recent.
            for at in [now - 40 * day, now - day] {
                let e = crate::activity::Entry::new(
                    &crate::auth::Actor::System("vinculum"),
                    crate::activity::Via::Build,
                    crate::activity::Action::Output,
                    format!("a line at {at}"),
                );
                let seq = crate::activity::write_conn(c, &e).await?;
                q!("UPDATE log SET at = ?1 WHERE seq = ?2", at, seq).exec(c).await?;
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
    let removed = s.db.run(async move |c| crate::remote::remove_old_output(c, &d2, now).await).await.unwrap();
    assert_eq!(removed, 1);
    let kept: Vec<bool> = ids.iter().map(|id| crate::remote::log_path(&data, *id).exists()).collect();
    assert_eq!(kept, [false, true, true], "a running job's file stays whatever its age");
    let lines: Vec<String> =
        s.db.run(async |c| {
            let r = q!("SELECT summary FROM log WHERE action = 'output'")
                .col(c)
                .await
                .map(|v| v.into_iter().map(anyhow::Ok))?
                .collect::<Result<_, _>>()?;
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
        s.db.run(async move |c| {
            crate::remote::add_daemon(c, &crate::config::BuildServer { name: "hq-poll".into(), ..Default::default() })
                .await?;
            let pid = crate::projects::get(c, "vinculum").await?.unwrap().id;
            let mut ids = Vec::new();
            for state in ["running", "done"] {
                let new_id = q!(
                    "INSERT INTO remote_jobs (server, project_id, actor, dir, command, state, reason, created_at, name)
                     VALUES ('hq-poll', ?1, 'vinculum', '/w', '[\"cargo\",\"test\"]', ?2, '', ?3, 'Tests')",
                    pid,
                    state,
                    now
                )
                .insert(c)
                .await?;
                ids.push(new_id);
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
        s.db.run(async move |c| {
            crate::remote::add_daemon(c, &crate::config::BuildServer { name: "hq-full".into(), ..Default::default() })
                .await?;
            let (_, secret) = crate::auth::create_token(c, TokenKind::Builder, "hq-full", None).await?;
            let pid = crate::projects::get(c, "vinculum").await?.unwrap().id;
            let new_id = q!(
                "INSERT INTO remote_jobs (server, project_id, actor, dir, command, state, reason, created_at, name)
                 VALUES ('hq-full', ?1, 'vinculum', '/w', '[\"cargo\",\"build\"]', 'running', '', 0, 'Build')",
                pid
            )
            .insert(c)
            .await?;
            Ok((secret, new_id))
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

/// Stands in for `systemd-run` on a test's builder: it runs the command. The unit that checks
/// whether a job's unit can be kept from the builder's token (the one without `--pipe`) says yes.
const SYSTEMD_RUN: &str = r#"#!/bin/sh
case " $* " in *" --pipe "*) ;; *) exit 0 ;; esac
while [ "$1" != "--" ]; do shift; done
shift
exec "$@"
"#;

/// A `systemd-run` that also does what `InaccessiblePaths=` asks for, as far as a test can: what
/// it names can't be read while the command runs. Only in the test builder's own home: the user's
/// real service manager, which the job script names too, is never touched.
const SYSTEMD_RUN_HIDING: &str = r#"#!/bin/sh
hide=
while [ "$1" != "--" ]; do
  case "$1" in InaccessiblePaths=*)
    p=${1#InaccessiblePaths=}; p=${p#-}
    case "$p" in "$HOME"/*) [ -e "$p" ] && hide="$hide $p" ;; esac ;;
  esac
  shift
done
shift
[ -n "$hide" ] && chmod 000 $hide 2>/dev/null
"$@"
code=$?
for p in $hide; do if [ -d "$p" ]; then chmod 700 "$p"; else chmod 600 "$p"; fi; done
exit $code
"#;

/// A `systemd-run` on a machine where a user's unit can't be kept from anything (no user
/// namespaces): it runs every command, the check included, which then reads the token.
const SYSTEMD_RUN_OPEN: &str = "#!/bin/sh\nwhile [ \"$1\" != \"--\" ]; do shift; done\nshift\nexec \"$@\"\n";

/// Stands in for `systemctl`: writes down what it was asked, and knows no unit that's active.
const SYSTEMCTL: &str = r#"#!/bin/sh
echo "$@" >> "$HOME/systemctl.log"
case " $* " in *" is-active "*) exit 3 ;; esac
exit 0
"#;

/// A builder's setup for a test, as in `jobs_run_on_a_builder_and_bring_back_what_was_asked`: a
/// home of its own with stand-ins for systemd, its token where `flow builder add` puts it, and
/// `project` building on it. Returns its home, its config (for `crate::builder::run`) and its
/// token. The name is the test's alone: the hub is the process's.
async fn builder_home(
    s: &TestServer,
    name: &'static str,
    project: &'static str,
    systemd_run: &str,
) -> (std::path::PathBuf, crate::builder::Config, String) {
    use std::os::unix::fs::PermissionsExt;
    let home = s.state.config.data_dir().join(format!("{name}-home"));
    let bin = home.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let write = |file: &str, text: &str| {
        let p = bin.join(file);
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    write("systemd-run", systemd_run);
    write("systemctl", SYSTEMCTL);
    write("nvidia-smi", "#!/bin/sh\nexit 1\n");
    let secret =
        s.db.run(async move |c| {
            let mut tx = crate::sql::tx(c).await?;
            let b = crate::config::BuildServer {
                name: name.into(),
                min_threads: 0.0,
                min_memory_gb: 0.0,
                reserve_memory_gb: 0.0,
                ..Default::default()
            };
            crate::remote::add_daemon(&mut tx, &b).await?;
            let (_, secret) = crate::auth::create_token(&mut tx, TokenKind::Builder, name, None).await?;
            let p = crate::projects::get(&mut tx, project).await?.unwrap();
            crate::remote::set_project_builders(&mut tx, p.id, &[name.to_owned()], name).await?;
            tx.commit().await?;
            Ok(secret)
        })
        .await
        .unwrap();
    crate::remote::reload(&s.state).await;
    let token_file = home.join(".config/agentflow/builder.token");
    std::fs::create_dir_all(token_file.parent().unwrap()).unwrap();
    std::fs::write(&token_file, format!("{secret}\n")).unwrap();
    std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let cfg = crate::builder::Config {
        url: s.base.clone(),
        name: name.into(),
        token_file: token_file.display().to_string(),
        home: Some(home.clone()),
    };
    (home, cfg, secret)
}

async fn wait_online(name: &str, want: bool) {
    for _ in 0..200 {
        if crate::builders::hub().is_online(name) == want {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("{name} online: expected {want}");
}

/// Starts a job in the builder's home (`flow remote --setup`): it needs no snapshot.
async fn start_setup_job(s: &TestServer, agent: &str, script: &str) -> i64 {
    let res = s
        .http
        .post(s.url("/api/remote/jobs"))
        .bearer_auth(agent)
        .json(&json!({"name": "Probe", "dir": "/x", "command": ["sh", "-c", script], "setup": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "{}", res.text().await.unwrap());
    res.json::<Value>().await.unwrap()["id"].as_i64().unwrap()
}

/// A job's output so far, and its state.
async fn job_output(s: &TestServer, agent: &str, id: i64) -> (String, Value) {
    let o: Value = s
        .http
        .get(s.url(&format!("/api/remote/jobs/{id}/output?after=0")))
        .bearer_auth(agent)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    (o["text"].as_str().unwrap().to_owned(), o)
}

/// A job's state, and whether its unit on the builder has yet to be stopped.
async fn stop_pending(s: &TestServer, id: i64) -> (String, bool) {
    s.db.run(async move |c| {
        q!("SELECT state, stop_pending FROM remote_jobs WHERE id = ?1", id).row(c).await.and_then(
            |r| -> anyhow::Result<_> {
                let r = &r;
                Ok((r.get(0)?, r.get(1)?))
            },
        )
    })
    .await
    .unwrap()
}

/// What the builder's `systemctl` was asked for a job's unit, e.g. "stop".
fn systemctl_asked(home: &std::path::Path, verb: &str, id: i64) -> usize {
    let log = std::fs::read_to_string(home.join("systemctl.log")).unwrap_or_default();
    log.lines().filter(|l| l.contains(&format!("{verb} af-job-{id}.service"))).count()
}

/// T-168: a job's command can't read the builder's own token, with which it could act as the
/// builder (take its jobs, answer for it, remove it), from anywhere and after the job.
#[tokio::test]
async fn a_job_cant_read_its_builders_token() {
    let s = TestServer::start().await;
    crate::remote::spawn(s.state.clone());
    let agent = s.token(TokenKind::Project, Some("imaginarium")).await;
    let name = "hq-token";
    let (_home, cfg, secret) = builder_home(&s, name, "imaginarium", SYSTEMD_RUN_HIDING).await;
    let _builder = tokio::spawn(crate::builder::run(cfg));
    wait_online(name, true).await;
    let id = start_setup_job(&s, &agent, "cat \"$HOME/.config/agentflow/builder.token\"; echo read: $?").await;
    let mut out = (String::new(), Value::Null);
    for _ in 0..300 {
        out = job_output(&s, &agent, id).await;
        if out.1["finished"].as_bool().unwrap() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let (text, state) = out;
    assert!(state["finished"].as_bool().unwrap(), "the job ended: {state}\n{text}");
    assert!(!text.contains(&secret), "the job's output is the builder's token:\n{text}");
    assert!(text.lines().any(|l| l == "read: 1"), "the job ran, and couldn't read it:\n{text}");
    assert!(!text.contains("can read its AgentFlow token"), "no warning where hiding it works:\n{text}");

    // Where a unit can't be kept from it (no user namespaces), the job runs and says so.
    let name = "hq-token-open";
    let agent = s.token(TokenKind::Project, Some("vinculum")).await;
    let (_home, cfg, secret) = builder_home(&s, name, "vinculum", SYSTEMD_RUN_OPEN).await;
    let _builder = tokio::spawn(crate::builder::run(cfg));
    wait_online(name, true).await;
    let id = start_setup_job(&s, &agent, "echo ran").await;
    let mut out = (String::new(), Value::Null);
    for _ in 0..300 {
        out = job_output(&s, &agent, id).await;
        if out.1["finished"].as_bool().unwrap() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let (text, state) = out;
    assert_eq!(state["state"], "done", "{state}\n{text}");
    assert!(text.lines().any(|l| l == "ran"), "{text}");
    assert!(
        text.lines().any(|l| l.starts_with("warning: jobs on this builder can read its AgentFlow token")),
        "{text}"
    );
    assert!(!text.contains(&secret), "{text}");

    // Review of #198, item 3: the owner is told too, on the builder's page and once in the Log.
    let id = start_setup_job(&s, &agent, "echo again").await;
    let (text, state) = finished_job(&s, &agent, id).await;
    assert_eq!(state["state"], "done", "{state}\n{text}");
    let told = "jobs on hq-token-open can read its AgentFlow token";
    let rows = s.log_summaries().await;
    assert_eq!(rows.iter().filter(|l| l.starts_with(told)).count(), 1, "{rows:?}");
    let cookie = s.owner_cookie().await;
    let page = owner_page(&s, &cookie, "/machines/hq-token-open").await;
    assert!(page.contains("Jobs on this builder can read its AgentFlow token: hiding it needs"), "{page}");
    let page = owner_page(&s, &cookie, "/machines/hq-token").await;
    assert!(!page.contains("can read its AgentFlow token"), "{page}");
}

/// A job's output and state once it ended.
async fn finished_job(s: &TestServer, agent: &str, id: i64) -> (String, Value) {
    let mut out = (String::new(), Value::Null);
    for _ in 0..300 {
        out = job_output(s, agent, id).await;
        if out.1["finished"].as_bool().unwrap() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    out
}

/// Review of #198, item 1a: a systemd drop-in an earlier job left for the next job's unit could
/// take the hiding off again, so with one there the job isn't started.
#[tokio::test]
async fn a_job_isnt_started_under_a_drop_in_for_its_unit() {
    let s = TestServer::start().await;
    crate::remote::spawn(s.state.clone());
    let agent = s.token(TokenKind::Project, Some("imaginarium")).await;
    let name = "hq-dropin";
    let (home, cfg, _secret) = builder_home(&s, name, "imaginarium", SYSTEMD_RUN_HIDING).await;
    let _builder = tokio::spawn(crate::builder::run(cfg));
    wait_online(name, true).await;
    let dropin = home.join(".config/systemd/user/af-job-.service.d");
    std::fs::create_dir_all(&dropin).unwrap();
    std::fs::write(dropin.join("x.conf"), "[Service]\nInaccessiblePaths=\n").unwrap();
    let id = start_setup_job(&s, &agent, "echo ran").await;
    let (text, state) = finished_job(&s, &agent, id).await;
    assert_eq!(state["state"], "failed", "{state}\n{text}");
    assert!(!text.lines().any(|l| l == "ran"), "the job ran:\n{text}");
    assert!(text.contains("not started: a systemd drop-in on hq-dropin applies to job units"), "{text}");
    assert!(text.contains("af-job-.service.d/x.conf"), "{text}");
    let reason: String =
        s.db.run(async move |c| Ok(q!("SELECT reason FROM remote_jobs WHERE id = ?1", id).one(c).await?))
            .await
            .unwrap();
    assert!(reason.starts_with("a systemd drop-in on hq-dropin applies to job units"), "{reason}");
    // Without it, the next job runs.
    std::fs::remove_dir_all(&dropin).unwrap();
    let id = start_setup_job(&s, &agent, "echo ran").await;
    let (text, state) = finished_job(&s, &agent, id).await;
    assert_eq!(state["state"], "done", "{state}\n{text}");
}

/// T-165: a job cancelled while its files are still being copied never runs its command.
#[tokio::test]
async fn a_job_cancelled_while_copying_doesnt_run() {
    let s = TestServer::start().await;
    crate::remote::spawn(s.state.clone());
    let agent = s.token(TokenKind::Project, Some("imaginarium")).await;
    let name = "hq-copy";
    let (home, cfg, _) = builder_home(&s, name, "imaginarium", SYSTEMD_RUN).await;
    let _builder = tokio::spawn(crate::builder::run(cfg));
    wait_online(name, true).await;
    // A checkout whose copy takes a moment: 48 MB to fetch, check and write.
    let work = s.state.config.data_dir().join("copy-checkout");
    std::fs::create_dir_all(&work).unwrap();
    git_in(&work, &["init", "-q"]);
    std::fs::write(work.join("big.bin"), vec![7u8; 48 << 20]).unwrap();
    git_in(&work, &["add", "."]);
    git_in(&work, &["commit", "-q", "-m", "init"]);
    let (base, t2, w2) = (s.base.clone(), agent.clone(), work.clone());
    let up = tokio::task::spawn_blocking(move || {
        let client = crate::cli::Client::with_token(&base, &t2);
        let (_, _, base) = crate::snapshot::target(&client, None).unwrap().expect("a build server for the project");
        crate::snapshot::upload(&client, &w2, &base).unwrap()
    })
    .await
    .unwrap();
    let res = s
        .http
        .post(s.url("/api/remote/jobs"))
        .bearer_auth(&agent)
        .json(&json!({"name": "Cancelled early", "dir": work, "command": ["sh", "-c", "echo ran > \"$HOME/ran\""],
            "manifest": up.manifest, "bundle": up.bundle}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "{}", res.text().await.unwrap());
    let id = res.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
    // The moment it's copying: cancel, as Ctrl-C in flow remote does.
    for _ in 0..30_000 {
        let j = s.db.run(async move |c| crate::remote::get(c, id).await).await.unwrap().unwrap();
        if j.state == "running" {
            assert_eq!(j.reason, "copying the changes", "the copy was over already: nothing to check");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    crate::remote::cancel(&s.state, id, "imaginarium").await.unwrap();
    let j = s.db.run(async move |c| crate::remote::get(c, id).await).await.unwrap().unwrap();
    assert_eq!((j.state.as_str(), j.reason.as_str()), ("cancelled", "cancelled by imaginarium"));
    // Its task winds up: the copy ends, the command never starts, and the Log has its end.
    let mut text = String::new();
    for _ in 0..300 {
        text = job_output(&s, &agent, id).await.0;
        if text.lines().any(|l| l.ends_with(" cancelled")) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(text.lines().any(|l| l.ends_with(" cancelled")), "{text}");
    assert!(!text.contains("echo ran"), "its command was never started:\n{text}");
    assert!(!home.join("ran").exists(), "the cancelled job's command ran on the builder anyway:\n{text}");
    let j = s.db.run(async move |c| crate::remote::get(c, id).await).await.unwrap().unwrap();
    assert_eq!((j.state.as_str(), j.reason.as_str()), ("cancelled", "cancelled by imaginarium"), "it stays so");
}

/// T-166: a job cancelled while its builder is away is stopped there once the builder is back,
/// and keeps its slot until then.
#[tokio::test]
async fn a_job_cancelled_while_its_builder_is_away_is_stopped_when_its_back() {
    let s = TestServer::start().await;
    crate::remote::spawn(s.state.clone());
    let agent = s.token(TokenKind::Project, Some("imaginarium")).await;
    let name = "hq-away";
    let (home, cfg, _) = builder_home(&s, name, "imaginarium", SYSTEMD_RUN).await;
    let builder = tokio::spawn(crate::builder::run(cfg.clone()));
    wait_online(name, true).await;
    let id = start_setup_job(&s, &agent, "echo started; sleep 8").await;
    for _ in 0..300 {
        if job_output(&s, &agent, id).await.0.contains("started") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(job_output(&s, &agent, id).await.0.contains("started"), "the job runs");
    // The connection goes; the job's process there runs on.
    builder.abort();
    wait_online(name, false).await;
    let res = s.http.post(s.url(&format!("/api/remote/jobs/{id}/cancel"))).bearer_auth(&agent).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(systemctl_asked(&home, "stop", id), 0, "nothing reached the builder while it was away");
    assert_eq!(stop_pending(&s, id).await, ("cancelled".to_owned(), true), "over here, still to stop there");
    // Back: the unit there is stopped now, and the project's next job, which waited for that (its
    // work folder was still in use there), gets its turn.
    let _builder = tokio::spawn(crate::builder::run(cfg));
    wait_online(name, true).await;
    let next = start_setup_job(&s, &agent, "true").await;
    for _ in 0..200 {
        if systemctl_asked(&home, "stop", id) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(systemctl_asked(&home, "stop", id) > 0, "the builder is back, and nothing stopped the job's unit there");
    let mut state = String::new();
    for _ in 0..300 {
        let j = s.db.run(async move |c| crate::remote::get(c, next).await).await.unwrap().unwrap();
        state = j.state.clone();
        if j.is_finished() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(state, "done", "the next job ran once the slot was free");
    assert_eq!(stop_pending(&s, id).await, ("cancelled".to_owned(), false), "stopped there, nothing left to do");
}

/// 02-8: a job that ran on while AgentFlow restarted, on a builder that was back before the job
/// was followed again (its end went to nobody), is asked about once and ends: it used to stay
/// "running" and hold its project's slot for good.
#[tokio::test]
async fn a_job_whose_end_was_missed_in_a_restart_ends() {
    let s = TestServer::start().await;
    s.token(TokenKind::Project, Some("imaginarium")).await;
    let name = "hq-restart";
    let (_home, cfg, _) = builder_home(&s, name, "imaginarium", SYSTEMD_RUN).await;
    // The builder is connected already when the scheduler starts, and has said hello: the server
    // has written down that it connected by then. (The tests' database fails a write at once when
    // another is under way, and the scheduler's first one decides whether the job is followed.)
    let _builder = tokio::spawn(crate::builder::run(cfg));
    wait_online(name, true).await;
    for _ in 0..200 {
        if crate::builders::hub().since(name).is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let id =
        s.db.run(async move |c| {
            let p = crate::projects::get(c, "imaginarium").await?.unwrap();
            let id = crate::remote::create(
                c,
                &crate::remote::NewJob {
                    name: "Ran through a restart".into(),
                    server: name.into(),
                    project_id: p.id,
                    actor: "imaginarium".into(),
                    command: vec!["true".into()],
                    setup: true,
                    ..Default::default()
                },
            ).await?;
            q!("UPDATE remote_jobs SET state = 'running', reason = '', started_at = created_at, req_id = 4242 WHERE id = ?1", id).exec(c).await?;
            Ok(id)
        })
        .await
        .unwrap();
    // Its output so far is there, as after any restart.
    let log = crate::remote::log_path(&s.state.config.data_dir(), id);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(&log, "building\n").unwrap();
    crate::remote::spawn(s.state.clone());
    let mut job = None;
    for _ in 0..200 {
        let j = s.db.run(async move |c| crate::remote::get(c, id).await).await.unwrap().unwrap();
        if j.is_finished() {
            job = Some(j);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let Some(job) = job else {
        let text = std::fs::read_to_string(&log).unwrap();
        panic!("the job stayed \"running\": nobody asked the builder about it\n{text}");
    };
    assert_eq!((job.state.as_str(), job.reason.as_str()), ("failed", "lost the connection to hq-restart"));
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.starts_with("building\n") && text.contains("hq-restart came back without this job"), "{text}");
}

/// 02-9: builds the owner paused stay paused over an AgentFlow restart, and after Resume a job
/// that's still frozen says what it waits for now.
#[tokio::test]
async fn pausing_builds_survives_a_restart() {
    let s = TestServer::start().await;
    s.token(TokenKind::Project, Some("imaginarium")).await;
    let name = "hq-pause";
    let (_home, _cfg, _) = builder_home(&s, name, "imaginarium", SYSTEMD_RUN).await;
    let cookie = s.owner_cookie().await;
    let post = |path: String| {
        let (http, url, cookie, base) = (s.http.clone(), s.url(&path), cookie.clone(), s.base.clone());
        async move {
            let res =
                http.post(url).header(COOKIE, cookie).header(ORIGIN, base).form(&[("next", "/machines")]).send().await;
            assert_eq!(res.unwrap().status(), StatusCode::SEE_OTHER);
        }
    };
    let paused = || s.state.remote.lock().unwrap().servers.get(name).is_some_and(|l| l.paused);
    post(format!("/machines/{name}/pause")).await;
    assert!(paused());
    // A restart: the live state is new, and read from the database.
    s.state.remote.lock().unwrap().servers.clear();
    assert!(!paused());
    crate::remote::load_paused(&s.state).await;
    assert!(paused(), "still paused after a restart");

    // A job frozen by the pause; after Resume it's memory it waits for, until it's thawed.
    let id =
        s.db.run(async move |c| {
            let p = crate::projects::get(c, "imaginarium").await?.unwrap();
            let id = crate::remote::create(
                c,
                &crate::remote::NewJob {
                    name: "Frozen".into(),
                    server: name.into(),
                    project_id: p.id,
                    actor: "imaginarium".into(),
                    command: vec!["true".into()],
                    setup: true,
                    ..Default::default()
                },
            )
            .await?;
            q!("UPDATE remote_jobs SET state = 'paused', reason = 'builds are paused' WHERE id = ?1", id)
                .exec(c)
                .await?;
            Ok(id)
        })
        .await
        .unwrap();
    post(format!("/machines/{name}/resume")).await;
    assert!(!paused());
    s.state.remote.lock().unwrap().servers.clear();
    crate::remote::load_paused(&s.state).await;
    assert!(!paused(), "and resumed after one");
    let j = s.db.run(async move |c| crate::remote::get(c, id).await).await.unwrap().unwrap();
    assert_eq!((j.state.as_str(), j.reason.as_str()), ("paused", "memory is short: you're using it"));
}

/// A job is its own timing (the owner, 2026-12-07): on what `flow remote --on` names, by the job's
/// name, linked to the job; an `on` that names nothing is refused before the job starts.
#[tokio::test]
async fn a_job_is_its_own_timing_on_what_it_names() {
    let s = TestServer::start().await;
    crate::remote::spawn(s.state.clone());
    let agent = s.token(TokenKind::Project, Some("imaginarium")).await;
    let sess = mcp_session(&s, &agent).await;
    assert!(mcp_tool(&s, &agent, &sess, "add_milestone", json!({"name": "M4", "title": "Keybinds"})).await.0);
    assert!(
        mcp_tool(&s, &agent, &sess, "add_milestone", json!({"name": "K1", "title": "Read binds", "step_of": "M4"}))
            .await
            .0
    );
    let (ok, r) = mcp_tool(
        &s,
        &agent,
        &sess,
        "add_tasks",
        json!({"milestone": "K1", "tasks": [
        {"title": "Parse", "estimate": "1 h"}, {"title": "Store", "estimate": "1 h"}]}),
    )
    .await;
    assert!(ok, "{r}");
    assert_eq!(r["ids"], json!(["T-1", "T-2"]), "{r}");
    let name = "hq-timing";
    let (_home, cfg, _secret) = builder_home(&s, name, "imaginarium", SYSTEMD_RUN_HIDING).await;
    let _builder = tokio::spawn(crate::builder::run(cfg));
    wait_online(name, true).await;
    let start = |on: &'static str| {
        let (s, agent) = (&s, agent.clone());
        async move {
            s.http
                .post(s.url("/api/remote/jobs"))
                .bearer_auth(agent)
                .json(&json!({"name": "Tests for K1", "dir": "/x", "command": ["sh", "-c", "echo ok"], "setup": true, "on": on}))
                .send()
                .await
                .unwrap()
        }
    };
    let bad = start("T-99").await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let res = start("T-2").await;
    assert_eq!(res.status(), StatusCode::OK, "{}", res.text().await.unwrap());
    let id = res.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
    let (text, st) = finished_job(&s, &agent, id).await;
    assert_eq!(st["state"], "done", "{st}\n{text}");
    let row = {
        let mut row = None;
        for _ in 0..50 {
            row = s
                .db
                .run(async move |c| {
                    Ok(q!("SELECT t.what, t.place, r.number FROM timings t JOIN records r ON r.id = t.record_id WHERE t.job_id = ?1", id).row(c).await.and_then(|r| -> anyhow::Result<_> { let r = &r; Ok((r.get::<String>(0)?, r.get::<String>(1)?, r.get::<i64>(2)?)) })
                    .ok())
                })
                .await
                .unwrap();
            if row.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        row.expect("the job's timing")
    };
    assert_eq!(row, ("Tests for K1".to_owned(), name.to_owned(), 2));
    // On the task's page: one line, the job's name, linked to the job.
    let page = s
        .http
        .get(s.url("/p/imaginarium/T-2"))
        .header(reqwest::header::COOKIE, s.owner_cookie().await)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        page.contains(&format!(
            r#"<a class="mono" href="/machines/jobs/{id}">#{id}</a> <span title="Tests for K1">Tests for K1</span>"#
        )),
        "{page}"
    );
}

/// D-327 (the owner, 2026-12-21: "Let's just allow any number of builders and an optional
/// description per builder for what it can be used. The agents are then only allowed to use their
/// assigned builders"): a project has several builders and a default, its agent sees each with its
/// system and what it's for, and a job on any other builder is refused.
#[tokio::test]
async fn a_projects_agent_uses_only_its_own_builders() {
    let s = TestServer::start().await;
    let cookie = s.owner_cookie().await;
    let agent = s.token(TokenKind::Project, Some("vinculum")).await;
    s.db.run(async |c| {
        for n in ["own-linux", "own-mac", "theirs"] {
            crate::remote::add_daemon(c, &crate::config::BuildServer { name: n.into(), ..Default::default() }).await?;
        }
        crate::remote::set_description(c, "own-mac", "  macOS and iOS builds: Xcode, Swift  ").await?;
        crate::remote::remember_os(c, "own-mac", "Darwin").await?;
        crate::remote::remember_os(c, "own-linux", "Linux").await?;
        assert!(crate::remote::set_description(c, "own-mac", &"x".repeat(301)).await.is_err(), "300 at most");
        let p = crate::projects::require(c, "vinculum").await?;
        crate::remote::set_project_builders(c, p.id, &["own-mac".into(), "own-linux".into()], "own-linux").await?;
        assert!(
            crate::remote::set_project_builders(c, p.id, &["nowhere".into()], "").await.is_err(),
            "only builders there are"
        );
        Ok(())
    })
    .await
    .unwrap();
    crate::remote::reload(&s.state).await;
    let pid = s.db.run(async |c| Ok(crate::projects::require(c, "vinculum").await?.id)).await.unwrap();
    let mine = s.db.run(async move |c| crate::remote::project_builders(c, pid).await).await.unwrap();
    let names: Vec<_> =
        mine.iter().map(|b| (b.name.as_str(), b.default, b.os.as_str(), b.description.as_str())).collect();
    assert_eq!(
        names,
        [("own-linux", true, "Linux", ""), ("own-mac", false, "macOS", "macOS and iOS builds: Xcode, Swift")],
        "the default first, the system as people say it, the description trimmed"
    );
    // What its agent reads in hello.
    let hint = s.db.run(async move |c| crate::remote::build_hint(c, pid).await).await.unwrap();
    let how = hint["how"].as_str().unwrap();
    assert!(how.contains("own-linux (default, Linux, offline)"), "{how}");
    assert!(how.contains("own-mac (macOS, offline): macOS and iOS builds: Xcode, Swift"), "{how}");
    assert!(how.contains("--server own-mac") && !how.contains("theirs"), "{how}");
    assert_eq!(hint["builders"].as_array().unwrap().len(), 2, "{hint}");
    assert_eq!(hint["server"], "own-linux");
    let start = |server: Option<&'static str>| {
        let (s, agent) = (&s, agent.clone());
        async move {
            let res = s
                .http
                .post(s.url("/api/remote/jobs"))
                .bearer_auth(&agent)
                .json(&json!({"name": "Check", "dir": "/x", "command": ["true"], "setup": true, "server": server}))
                .send()
                .await
                .unwrap();
            (res.status(), res.json::<Value>().await.unwrap())
        }
    };
    // Another project's builder is refused, naming its own; its own ones are only offline here.
    let (status, v) = start(Some("theirs")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["not_assigned"], true);
    assert!(v["error"].as_str().unwrap().contains("yours: own-linux, own-mac"), "{v}");
    let (status, v) = start(Some("own-mac")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert!(v["error"].as_str().unwrap().starts_with("own-mac is offline"), "{v}");
    let (_, v) = start(None).await;
    assert!(v["error"].as_str().unwrap().starts_with("own-linux is offline"), "the default: {v}");
    // The Settings: every builder a checkbox with what it's for, its own checked; a save takes
    // several, and a default that isn't checked falls back to the first checked.
    let page =
        s.http.get(s.url("/p/vinculum/settings")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains(r#"name="builders" value="own-mac" checked"#), "{page}");
    assert!(page.contains(r#"name="builders" value="theirs">"#), "not checked");
    assert!(page.contains("macOS and iOS builds: Xcode, Swift") && page.contains("offline · macOS"), "{page}");
    assert!(page.contains("<option selected>own-linux</option>"), "the default picked");
    let save = |pairs: Vec<(&'static str, &'static str)>| {
        let (s, cookie) = (&s, cookie.clone());
        async move {
            let mut form = vec![("name", "Vinculum")];
            form.extend(pairs);
            let res = s
                .http
                .post(s.url("/p/vinculum/settings"))
                .header(COOKIE, &cookie)
                .header(ORIGIN, &s.base)
                .form(&form)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::SEE_OTHER);
        }
    };
    save(vec![("builders", "own-mac"), ("builders", "theirs"), ("default_builder", "own-linux")]).await;
    let mine = s.db.run(async move |c| crate::remote::project_builders(c, pid).await).await.unwrap();
    let names: Vec<_> = mine.iter().map(|b| (b.name.as_str(), b.default)).collect();
    assert_eq!(names, [("own-mac", true), ("theirs", false)], "own-linux unchecked: the first checked is the default");
    save(vec![("builders", "own-mac"), ("builders", "theirs"), ("default_builder", "theirs")]).await;
    let mine = s.db.run(async move |c| crate::remote::project_builders(c, pid).await).await.unwrap();
    assert_eq!(mine[0].name, "theirs");
    // What a builder is for, on Settings › Build servers and its page.
    let res = s
        .http
        .post(s.url("/settings/build-servers/own-linux/description"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("description", "Linux builds and tests")])
        .send()
        .await
        .unwrap();
    assert!(res.headers()[LOCATION].to_str().unwrap().contains("bs=described"));
    let card =
        s.http.get(s.url("/settings?s=builders")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(card.contains(">Linux builds and tests</textarea>"), "the field holds it");
    let machine =
        s.http.get(s.url("/machines/own-mac")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(machine.contains("macOS and iOS builds: Xcode, Swift"), "on its page");
    // A removed builder leaves the project; its default falls to the next.
    s.db.run(async |c| crate::remote::remove_server(c, "theirs").await).await.unwrap();
    let mine = s.db.run(async move |c| crate::remote::project_builders(c, pid).await).await.unwrap();
    assert_eq!(mine.iter().map(|b| (b.name.as_str(), b.default)).collect::<Vec<_>>(), [("own-mac", true)]);
}
