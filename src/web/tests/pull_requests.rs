//! Pull requests, tags, buttons and contributions.

use super::*;
use crate::q;

/// PRs are merged on GitHub (the owner, 2026-11-26, Q-37, D-294): the Pull requests tab lists them
/// read-only in merge order, with the next release and the repository's tags beside them; agents
/// can't add Merge buttons, and a release's Push tag still runs once its PRs are merged.
#[tokio::test]
async fn prs_are_listed_read_only_and_merged_on_github() {
    use crate::github::{RepoTag, fake::pr};
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };
    assert!(!call("update_pr", json!({"number": 48})).await.0, "no repo yet");
    call("update_project", json!({"repo": "giosuel/vinculum"})).await;
    assert!(call("add_milestone", json!({"name": "M3", "title": "Network"})).await.0);
    assert!(call("update_milestone", json!({"milestone": "M3", "state": "closed", "tag": "v0.0.4-m3"})).await.0);
    // A milestone tagged without a version (as AgentFlow's own m20, p11).
    assert!(call("add_milestone", json!({"name": "M2", "title": "Bindings"})).await.0);
    assert!(call("update_milestone", json!({"milestone": "M2", "state": "closed", "tag": "m2"})).await.0);
    let mut draft = pr(50, "main", "b50");
    draft.draft = true;
    let mut conflicting = pr(51, "main", "b51");
    conflicting.mergeable = "conflicting".into();
    for p in [pr(48, "main", "b48"), pr(49, "b48", "b49"), draft, conflicting] {
        s.github.set("giosuel/vinculum", p);
    }
    s.github.tag_list.lock().unwrap().insert(
        "giosuel/vinculum".into(),
        vec![
            RepoTag { name: "v0.0.5-m4".into(), at: 1_795_000_000_000, title: "M4: Keybinds".into() },
            RepoTag { name: "v0.0.4-m3".into(), at: 1_794_000_000_000, title: String::new() },
            RepoTag { name: "m2".into(), at: 1_793_000_000_000, title: String::new() },
        ],
    );
    crate::poller::poll_once(&s.state).await.unwrap();

    // Readiness is GitHub's draft flag (D-233): the old field is refused with the gh command.
    let (ok, r) = call("update_pr", json!({"number": 48, "ready": false})).await;
    assert!(!ok && r.to_string().contains("gh pr ready --undo"), "{r}");
    let (ok, r) =
        call("add_button", json!({"record": "PR-48", "label": "Merge", "kind": "merge", "command": "echo merged"}))
            .await;
    assert!(!ok && r.to_string().contains("merges PRs on GitHub"), "no Merge buttons: {r}");
    let dir = tempfile::tempdir().unwrap();
    let wd = dir.path().display().to_string();
    let (ok, r) = call(
        "add_release",
        json!({"tag": "v0.0.6-m5", "title": "M5: Lituus rename", "waits_for": ["PR-48", "PR-49"], "tag_button": false}),
    )
    .await;
    assert!(ok, "{r}");
    call("add_button", json!({"record": "R-1", "label": "Push tag v0.0.6-m5", "kind": "tag", "command": "echo tagged > tagged", "workdir": wd, "requires": ["PR-49"]})).await;

    let (_, order) = call("pull_requests", json!({})).await;
    assert_eq!(order["merge_order"][0]["mergeable_now"], true);
    assert_eq!(order["merge_order"][1]["after"], "PR-48");
    assert!(order["merge_order"][0].get("buttons").is_none(), "{order}");
    assert_eq!(order["releases"][0]["buttons"][0]["label"], "Push tag v0.0.6-m5");

    let cookie = s.owner_cookie().await;
    let html = owner_page(&s, &cookie, "/p/vinculum?tab=prs").await;
    assert!(!html.contains(">Merge</button>") && !html.contains("merge-up-to"), "nothing merges here");
    assert!(html.contains(r#"<a class="mono pr-num" href="https://github.com/o/r/pull/48">#48</a>"#), "{html}");
    assert!(html.contains(r#"after <a class="mono" href="https://github.com/o/r/pull/48">#48</a>"#), "#49 is stacked");
    assert!(html.contains(r#"<span class="chip bad">conflicts</span><span class="sub">· the agent was told</span>"#));
    assert!(html.contains("<span>1 draft</span>"), "drafts fold away");
    // The one with conflicts has no place in the order, and the heading counts as the list does.
    assert!(html.contains("3 · 2 can be merged on GitHub, from the top"), "{html}");
    assert!(html.contains(r#"href="https://github.com/giosuel/vinculum/pulls""#));
    // Releases: the next one with its button, the repository's tags; a tag without a message of
    // its own takes its milestone's title.
    assert!(html.contains(">v0.0.6-m5</a><span class=\"chip warn\">waiting</span>"), "{html}");
    assert!(html.contains("Push tag v0.0.6-m5"));
    assert!(html.contains(r#"href="https://github.com/giosuel/vinculum/releases/tag/v0.0.5-m4">v0.0.5-m4</a><span class="ttl"><span>M4: Keybinds</span>"#));
    assert!(html.contains(r#">v0.0.4-m3</a><span class="ttl"><span>Network</span>"#), "{html}");
    assert!(!html.contains("releases</a>"), "all of them are shown");
    // A tag that isn't a version goes under Milestone tags, with its milestone (D-319); the
    // versions stay under Releases.
    let (rel, ms) = html.split_once(r#"<h2 id="mstag-h">Milestone tags</h2>"#).expect("a Milestone tags card");
    assert!(rel.contains(">v0.0.4-m3</a>") && !rel.contains(">m2</a>"), "{rel}");
    assert!(
        ms.contains(r#"<a class="mono rel-tag" href="https://github.com/giosuel/vinculum/tree/m2">m2</a><span class="ttl"><a href="/p/vinculum/plan/M2">Bindings</a>"#),
        "{ms}"
    );
    assert!(!ms.contains("v0.0."), "{ms}");
    // The overview counts them on the tab; the old route is gone.
    let overview = owner_page(&s, &cookie, "/p/vinculum").await;
    assert!(overview.contains(r#"?tab=prs">Releases <span class="count">4</span>"#), "the tab, its count: {overview}");
    let res = s
        .http
        .post(s.url("/p/vinculum/merge-up-to/49"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("actions", "1:x")])
        .send()
        .await
        .unwrap();
    assert!(!res.status().is_success() && !res.status().is_redirection(), "{}", res.status());

    // Merged on GitHub: the release unlocks; its tag button runs and marks it tagged; the agent
    // hears about all of it.
    for n in [48, 49] {
        s.github.prs.lock().unwrap().get_mut(&("giosuel/vinculum".to_owned(), n)).unwrap().state = "merged".into();
    }
    crate::poller::poll_once(&s.state).await.unwrap();
    wait_for_records(&s, "vinculum", &[48, 49], "merged").await;
    let html = owner_page(&s, &cookie, "/p/vinculum/R-1").await;
    let hstart = html.find(r#"name="hash" value=""#).unwrap() + r#"name="hash" value=""#.len();
    let hash = html[hstart..].split('"').next().unwrap().to_owned();
    let tag_id = {
        let i = html.find("/actions/").unwrap() + "/actions/".len();
        html[i..].split('/').next().unwrap().to_owned()
    };
    let res = s
        .http
        .post(s.url(&format!("/actions/{tag_id}/run")))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&[("hash", hash.as_str()), ("next", "/p/vinculum/R-1")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.headers()[LOCATION], format!("/p/vinculum/R-1?ran={tag_id}&ok=1"));
    let html = owner_page(&s, &cookie, &format!("/p/vinculum/R-1?ran={tag_id}&ok=1")).await;
    assert!(
        html.contains(r#"<div class="toast ok" role="status" data-toast data-drop="draft tried ran ok">"#)
            && html.contains("<span>Done. The agent has been told.</span>"),
        "{html}"
    );
    assert!(dir.path().join("tagged").exists());
    let (_, rel) = call("get_record", json!({"id": "R-1"})).await;
    assert_eq!(rel["state"], "tagged");
    let (_, news) = call("since_last_check", json!({})).await;
    let what = news.to_string();
    assert!(what.contains("#48 merged") && what.contains("Push tag v0.0.6-m5") && what.contains("done"), "{what}");
}

/// A PR stacked on one that can't be merged yet (a draft, failing CI) waits for it: no place in
/// the order and no "ready", or merging it first would put it into that PR's branch (03-1). "The
/// agent was told" only when it was (03-5).
#[tokio::test]
async fn a_pr_stacked_on_a_draft_waits_for_it() {
    use crate::github::fake::pr;
    let db = crate::db::Db::open_memory();
    db.run(async |c| {
        let p = crate::projects::create(c, "v", "V", "t").await?;
        let mut draft = pr(10, "main", "b10");
        draft.draft = true;
        let mut failing = pr(20, "main", "b20");
        failing.ci = "failing".into();
        for info in
            [draft, pr(11, "b10", "b11"), pr(12, "b11", "b12"), failing, pr(21, "b20", "b21"), pr(30, "main", "b30")]
        {
            crate::prs::upsert(c, &p, "o/r", &info, "poller").await?;
        }
        // An older PR, imported: no news of its conflicts.
        let mut imported = pr(40, "main", "b40");
        imported.mergeable = "conflicting".into();
        crate::prs::upsert(c, &p, "o/r", &imported, "import").await?;
        let lines = crate::web::buttons::pr_lines(c, p.id).await?;
        let line = |n: i64| lines.iter().find(|l| l.number == n).unwrap();
        let shown = |n: i64| (line(n).position, line(n).chip.clone());
        assert_eq!(shown(11), (0, "waits for #10".to_owned()));
        assert_eq!(shown(12), (0, "waits for #10".to_owned()), "down the whole stack");
        // Review of #192, item 1: a PR that can't be merged itself has no number either.
        assert_eq!(shown(20), (0, "CI failing".to_owned()));
        assert_eq!(shown(21), (0, "waits for #20".to_owned()));
        assert_eq!(shown(30), (1, "ready".to_owned()));
        assert_eq!(shown(10), (0, "draft".to_owned()));
        assert_eq!(line(20).note, "the agent was told");
        assert_eq!((shown(40), line(40).note.as_str()), ((0, "conflicts".to_owned()), ""));
        Ok(())
    })
    .await
    .unwrap();
}

/// Review of #192, item 1: a PR left on a merged branch isn't first in line under "merge them
/// from the top": merged first, it would go into that dead branch (03-3).
#[tokio::test]
async fn a_pr_left_on_a_merged_branch_has_no_place_in_the_order() {
    use crate::github::fake::pr;
    let db = crate::db::Db::open_memory();
    db.run(async |c| {
        let p = crate::projects::create(c, "v", "V", "t").await?;
        crate::prs::upsert(c, &p, "o/r", &pr(10, "main", "b10"), "poller").await?;
        crate::prs::upsert(c, &p, "o/r", &pr(11, "b10", "b11"), "poller").await?;
        crate::prs::upsert(c, &p, "o/r", &pr(12, "main", "b12"), "poller").await?;
        let mut merged = pr(10, "main", "b10");
        merged.state = "merged".into();
        crate::prs::upsert(c, &p, "o/r", &merged, "poller").await?;
        let lines = crate::web::buttons::pr_lines(c, p.id).await?;
        let shown: Vec<(usize, i64)> = lines.iter().map(|l| (l.position, l.number)).collect();
        assert_eq!(shown, [(0, 11), (1, 12)], "{:?}", lines.iter().map(|l| &l.chip).collect::<Vec<_>>());
        assert!(lines[0].chip.contains("retarget it to main"), "{}", lines[0].chip);
        Ok(())
    })
    .await
    .unwrap();
}

/// Review of #192, item 3: a draft first seen with failing CI and conflicts, then made ready with
/// both still there: its agent hears of them then (03-5), once.
#[tokio::test]
async fn a_draft_made_ready_with_its_problems_is_news() {
    use crate::github::fake::pr;
    let db = crate::db::Db::open_memory();
    db.run(async |c| {
        let p = crate::projects::create(c, "v", "V", "t").await?;
        let mut info = pr(48, "main", "b48");
        (info.ci, info.mergeable, info.draft) = ("failing".into(), "conflicting".into(), true);
        crate::prs::upsert(c, &p, "o/r", &info, "poller").await?;
        let told = async |c: &mut crate::sql::Conn| -> anyhow::Result<Vec<String>> {
            Ok(crate::records::recent_events(c, Some(p.id), 20)
                .await?
                .into_iter()
                .map(|e| e.kind)
                .filter(|k| ["pr.ci_failed", "pr.conflicting"].contains(&k.as_str()))
                .collect())
        };
        assert!(told(c).await?.is_empty(), "a draft's problems aren't news");
        info.draft = false;
        crate::prs::upsert(c, &p, "o/r", &info, "poller").await?;
        let mut kinds = told(c).await?;
        kinds.sort();
        assert_eq!(kinds, ["pr.ci_failed", "pr.conflicting"]);
        let lines = crate::web::buttons::pr_lines(c, p.id).await?;
        assert_eq!((lines[0].chip.as_str(), lines[0].note.as_str()), ("CI failing", "the agent was told"));
        // The next round says nothing again.
        crate::prs::upsert(c, &p, "o/r", &info, "poller").await?;
        assert_eq!(told(c).await?.len(), 2);
        Ok(())
    })
    .await
    .unwrap();
}

/// Review of #192, item 2: a PR of the project's new repository whose number is an old record's
/// (T-157) is refused every round, but it's news once: one line in the Log and one event for the
/// agent. The Pull requests tab says it isn't followed for as long as that's so.
#[tokio::test]
async fn a_pr_that_isnt_followed_is_news_once_and_shows_on_the_tab() {
    use crate::github::fake::pr;
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    assert!(mcp_tool(&s, &token, &sess, "update_project", json!({"repo": "giosuel/vinculum"})).await.0);
    let mut old = pr(12, "main", "undo");
    s.github.set("giosuel/vinculum", old.clone());
    crate::poller::poll_once(&s.state).await.unwrap();
    old.state = "merged".into();
    s.github.set("giosuel/vinculum", old);
    crate::poller::poll_once(&s.state).await.unwrap();
    assert!(mcp_tool(&s, &token, &sess, "update_project", json!({"repo": "giosuel/lituus"})).await.0);
    let mut other = pr(12, "main", "redo");
    other.title = "Redo".into();
    s.github.set("giosuel/lituus", other.clone());
    for _ in 0..3 {
        crate::poller::poll_once(&s.state).await.unwrap();
    }
    let rows = s.log_summaries().await;
    assert_eq!(rows.iter().filter(|l| l.contains("isn't followed")).count(), 1, "{rows:?}");
    let (_, news) = mcp_tool(&s, &token, &sess, "since_last_check", json!({})).await;
    let news = news.to_string();
    assert_eq!(news.matches("giosuel/lituus#12 isn't followed here").count(), 1, "{news}");
    let cookie = s.owner_cookie().await;
    let page = owner_page(&s, &cookie, "/p/vinculum?tab=prs").await;
    assert!(page.contains("giosuel/lituus#12 isn&#39;t followed here"), "{page}");
    // Once that PR is closed there, the tab says nothing any more.
    other.state = "closed".into();
    s.github.set("giosuel/lituus", other);
    crate::poller::poll_once(&s.state).await.unwrap();
    let page = owner_page(&s, &cookie, "/p/vinculum?tab=prs").await;
    assert!(!page.contains("followed here"), "{page}");
}

/// A release's tag pushed by hand, outside AgentFlow: the poller sees it on GitHub, marks the
/// release tagged, closes its milestone and withdraws the Push tag button, which would collide
/// (the consultant, 2026-11-19: Imaginarium's R-1).
#[tokio::test]
async fn a_tag_pushed_by_hand_marks_its_release_tagged() {
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |tool: &'static str, args: Value| {
        let (s, token, sess) = (&s, &token, &sess);
        async move { mcp_tool(s, token, sess, tool, args).await }
    };
    assert!(call("update_project", json!({"repo": "giosuel/vinculum"})).await.0);
    assert!(call("add_milestone", json!({"name": "M4", "title": "Keybinds"})).await.0);
    let (ok, r) = call("add_release", json!({"tag": "v0.0.10-m4", "title": "M4", "milestone": "M4"})).await;
    assert!(ok, "{r}");
    let (id, button) = (r["id"].as_str().unwrap().to_owned(), r["tag_button"]["id"].as_i64().unwrap());

    // Not on GitHub yet: it waits.
    s.github.tags.lock().unwrap().insert(("giosuel/vinculum".into(), "v0.0.9-m3".into()));
    crate::poller::check_pushed_tags(&s.state).await.unwrap();
    assert_eq!(call("get_record", json!({"id": id})).await.1["state"], "waiting");

    // On GitHub while its Push tag button runs: that's the button's tag, and the press marks the
    // release when it finishes. The poller doesn't call it "pushed outside AgentFlow".
    s.github.tags.lock().unwrap().insert(("giosuel/vinculum".into(), "v0.0.10-m4".into()));
    let set = |state: &'static str| {
        s.state
            .db
            .run(async move |c| Ok(q!("UPDATE actions SET state = ?1 WHERE id = ?2", state, button).exec(c).await?))
    };
    set("running").await.unwrap();
    crate::poller::check_pushed_tags(&s.state).await.unwrap();
    assert_eq!(call("get_record", json!({"id": id})).await.1["state"], "waiting");
    set("waiting").await.unwrap();

    crate::poller::check_pushed_tags(&s.state).await.unwrap();
    let (_, got) = call("get_record", json!({"id": id})).await;
    assert_eq!(got["state"], "tagged", "{got}");
    let (_, m) = call("get_milestone", json!({"milestone": "M4"})).await;
    assert_eq!(m["state"], "closed", "{m}");
    let row = s.state.db.run(async move |c| crate::actions::get(c, button).await).await.unwrap().unwrap();
    assert_eq!(row.state, "withdrawn");
}

/// D-263: a button's confirmation says a command runs. AgentFlow's own Push tag says what it does
/// (the same command every time), with the agent's message.
#[tokio::test]
async fn confirmations_say_what_runs() {
    use crate::github::fake::pr;
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };
    call("update_project", json!({"repo": "giosuel/vinculum"})).await;
    s.github.set("giosuel/vinculum", pr(48, "main", "b48"));
    s.github.set("giosuel/vinculum", pr(49, "b48", "b49"));
    crate::poller::poll_once(&s.state).await.unwrap();
    let (ok, r) = call(
        "add_release",
        json!({"tag": "v0.1.0", "title": "Vinculum 0.1.0", "body": "Keybinds.\n\n- Saved per app"}),
    )
    .await;
    assert!(ok, "{r}");
    let cookie = s.owner_cookie().await;
    let html =
        s.http.get(s.url("/p/vinculum?tab=prs")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(html.contains(r#"data-confirm="Push tag v0.1.0?" data-confirm-body>"#));
    assert!(html.contains("Message, written by vinculum"));
    assert!(
        html.contains("<pre class=\"cmd wrap msg\">Vinculum 0.1.0\n\nKeybinds.\n\n- Saved per app</pre>"),
        "{html}"
    );
    assert!(html.contains("<summary class=\"sub\">The exact command</summary>"));
}

/// PR numbers are per repository (T-157): after the project moved to another repository, the new
/// one's #12 doesn't take over PR-12, the round goes on with its other PRs, and the Log says why
/// #12 isn't followed. The old repository's tags aren't listed as the new one's (03-4).
#[tokio::test]
async fn a_new_repository_doesnt_take_over_the_old_ones_prs() {
    use crate::github::{RepoTag, fake::pr};
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    assert!(mcp_tool(&s, &token, &sess, "update_project", json!({"repo": "giosuel/vinculum"})).await.0);
    s.github.set("giosuel/vinculum", pr(12, "main", "undo"));
    let tag = RepoTag { name: "v0.1.0".into(), at: 1_795_000_000_000, title: "Vinculum 0.1.0".into() };
    s.github.tag_list.lock().unwrap().insert("giosuel/vinculum".into(), vec![tag]);
    crate::poller::poll_once(&s.state).await.unwrap();
    let cookie = s.owner_cookie().await;
    assert!(owner_page(&s, &cookie, "/p/vinculum?tab=prs").await.contains("Vinculum 0.1.0"));

    assert!(mcp_tool(&s, &token, &sess, "update_project", json!({"repo": "giosuel/lituus"})).await.0);
    let html = owner_page(&s, &cookie, "/p/vinculum?tab=prs").await;
    assert!(!html.contains("v0.1.0") && html.contains("No releases yet."), "{html}");
    let mut other = pr(12, "main", "redo");
    other.title = "Redo".into();
    s.github.set("giosuel/lituus", other);
    s.github.set("giosuel/lituus", pr(13, "main", "b13"));
    crate::poller::poll_once(&s.state).await.unwrap();
    let get = |id: &'static str| s.state.db.run(async move |c| crate::records::find_str(c, id, None).await);
    let (twelve, thirteen) = (get("vinculum/PR-12").await.unwrap(), get("vinculum/PR-13").await.unwrap());
    assert_eq!((twelve.title.as_str(), twelve.str("repo")), ("PR 12", "giosuel/vinculum"));
    assert_eq!(thirteen.str("repo"), "giosuel/lituus", "the round went on");
    assert!(s.log_summaries().await.iter().any(|l| l.contains("giosuel/lituus#12 isn't followed")));
}

#[tokio::test]
async fn one_broken_pr_doesnt_stop_the_poll() {
    use crate::github::fake::pr;
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    mcp_tool(&s, &token, &sess, "update_project", json!({"repo": "giosuel/vinculum"})).await;
    s.github.set("giosuel/vinculum", pr(70, "main", "b70"));
    s.github.set("giosuel/vinculum", pr(71, "main", "b71"));
    crate::poller::poll_once(&s.state).await.unwrap();
    // #70 vanishes from GitHub entirely (the fake can't answer for it); #71 gets merged.
    s.github.prs.lock().unwrap().remove(&("giosuel/vinculum".to_owned(), 70));
    let mut merged = pr(71, "main", "b71");
    merged.state = "merged".into();
    s.github.set("giosuel/vinculum", merged);
    crate::poller::poll_once(&s.state).await.unwrap();
    let (_, r) = mcp_tool(&s, &token, &sess, "get_record", json!({"id": "PR-71"})).await;
    assert_eq!(r["state"], "merged", "the other PR was still synced");
    assert!(s.log_summaries().await.iter().any(|l| l.contains("giosuel/vinculum#70 failed")));
}

#[tokio::test]
async fn contributions_are_watched_for_their_project() {
    use crate::github::ItemInfo;
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("imaginarium")).await;
    let consultant = s.token(TokenKind::Admin, None).await;
    let item = |state: &str, comments| ItemInfo {
        title: "Undo leaves content behind".into(),
        url: "https://github.com/loro-dev/loro/issues/1255".into(),
        is_pr: false,
        state: state.into(),
        comments,
        ..Default::default()
    };
    s.github.items.lock().unwrap().insert(("loro-dev/loro".into(), 1255), item("open", 0));
    let cs = mcp_session(&s, &consultant).await;
    let (ok, r) = mcp_tool(
        &s,
        &consultant,
        &cs,
        "track_contribution",
        json!({"project": "imaginarium", "repo": "loro-dev/loro", "number": 1255}),
    )
    .await;
    assert!(ok, "{r}");
    assert_eq!(r["id"], "imaginarium/C-1");
    let (ok, _) = mcp_tool(
        &s,
        &consultant,
        &cs,
        "track_contribution",
        json!({"project": "imaginarium", "repo": "bad repo", "number": 1}),
    )
    .await;
    assert!(!ok);

    s.github.items.lock().unwrap().insert(("loro-dev/loro".into(), 1255), item("open", 1));
    crate::poller::poll_contributions(&s.state).await.unwrap();
    let ts = mcp_session(&s, &token).await;
    let (_, news) = mcp_tool(&s, &token, &ts, "since_last_check", json!({})).await;
    assert!(news.to_string().contains("1 new comment"), "{news}");
}

#[tokio::test]
async fn drafts_for_other_repositories_go_out_only_when_the_owner_sends_them() {
    let s = TestServer::start().await;
    let agent = s.token(TokenKind::Project, Some("imaginarium")).await;
    let other = s.token(TokenKind::Project, Some("vinculum")).await;
    let cookie = s.owner_cookie().await;

    // "GitHub": their repository (with a PR template) and the owner's fork, as bare repositories.
    let gh = s.state.config.data_dir().join("gh");
    let theirs = gh.join("ophymx/formulary.git");
    let fork = gh.join("giosuel/formulary.git");
    for dir in [&theirs, &fork] {
        std::fs::create_dir_all(dir).unwrap();
        git_in(dir, &["init", "-q", "--bare"]);
    }
    let up = s.state.config.data_dir().join("upstream-work");
    std::fs::create_dir_all(up.join(".github")).unwrap();
    git_in(&up, &["init", "-q"]);
    std::fs::write(up.join(".github/pull_request_template.md"), "## Summary\n\n## Testing\n").unwrap();
    std::fs::write(up.join("fence.rs"), "let shift = h / 2.0;\n").unwrap();
    git_in(&up, &["add", "."]);
    git_in(&up, &["commit", "-q", "-m", "init"]);
    git_in(&up, &["push", "-q", theirs.to_str().unwrap(), "HEAD:refs/heads/main"]);
    let base = git_in(&up, &["rev-parse", "HEAD"]);
    // The agent's commit on top.
    std::fs::write(up.join("fence.rs"), "let shift = center - axis;\n").unwrap();
    git_in(&up, &["commit", "-q", "-am", "Center fences on the math axis"]);

    let post_draft = |token: String, body: Value| {
        let s = &s;
        async move { s.http.post(s.url("/api/contributions")).bearer_auth(token).json(&body).send().await.unwrap() }
    };
    let pr = |revise: &str, text: &str| {
        json!({"type": "pr", "repo": "ophymx/formulary", "base": "main", "branch": "center-fences",
               "title": "Center fence delimiters", "body": text, "why": "Tall parentheses sat low.",
               "revise": revise, "bundle": bundle_b64(&up, &base)})
    };
    let res = post_draft(agent.clone(), pr("", "## Summary\nCenters them.")).await;
    assert_eq!(res.status(), StatusCode::OK, "{}", res.text().await.unwrap());
    // Nothing went out; the owner has something waiting.
    assert!(s.poster.posted.lock().unwrap().is_empty());
    assert_eq!(git_in(&fork, &["for-each-ref"]), "", "nothing pushed");
    let count = s.db.run(async |c| crate::waiting::count(c).await).await.unwrap();
    assert_eq!(count, 1);

    // The page shows what AgentFlow read from the bundle, and the checks.
    let page =
        s.http.get(s.url("/p/imaginarium/C-1")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("Send the PR") && page.contains("+let shift = center - axis;"), "{page}");
    assert!(page.contains("has headings the text doesn") && page.contains("t: Testing"), "the template check");
    assert!(page.contains("No decision of yours is linked"));
    let fp = page.split("name=\"fp\" value=\"").nth(1).unwrap().split('"').next().unwrap().to_owned();
    let form = |title: &str, note: &str, fp: &str| {
        vec![
            ("title", title.to_owned()),
            ("body", "## Summary\nCenters them.\n\n## Testing\nA test.".to_owned()),
            ("note", note.to_owned()),
            ("fp", fp.to_owned()),
        ]
    };
    let owner_post = |path: &str, f: Vec<(&'static str, String)>| {
        let s = &s;
        let (path, cookie) = (path.to_owned(), cookie.clone());
        async move {
            let res = s
                .http
                .post(s.url(&path))
                .header(COOKIE, &cookie)
                .header(ORIGIN, &s.base)
                .form(&f)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::SEE_OTHER);
            res.headers()[LOCATION].to_str().unwrap().to_owned()
        }
    };

    // Only the owner presses the buttons; another project can't touch the draft.
    let res = s
        .http
        .post(s.url("/p/imaginarium/C-1/send"))
        .bearer_auth(&agent)
        .form(&form("x", "", &fp))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let res = post_draft(other.clone(), pr("C-1", "mine now")).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    // Ask for changes: the note and the owner's edits reach the agent.
    assert_eq!(
        owner_post("/p/imaginarium/C-1/changes", form("Center fences", "", &fp)).await,
        "/p/imaginarium/C-1?draft=nonote"
    );
    assert_eq!(
        owner_post("/p/imaginarium/C-1/changes", form("Center fences", "add a test", &fp)).await,
        "/p/imaginarium/C-1?draft=asked"
    );
    let ts = mcp_session(&s, &agent).await;
    let (_, news) = mcp_tool(&s, &agent, &ts, "since_last_check", json!({})).await;
    assert!(news.to_string().contains("add a test"), "{news}");
    assert_eq!(s.db.run(async |c| crate::waiting::count(c).await).await.unwrap(), 0, "back with the agent");
    let r =
        s.db.run(async |c| {
            Ok(crate::records::try_find(c, &crate::records::RecordRef::parse("imaginarium/C-1")?, None).await?.unwrap())
        })
        .await
        .unwrap();
    assert_eq!(r.title, "Center fences", "the owner's edit is kept");

    // A new version; the old page's fingerprint no longer sends anything.
    let res = post_draft(agent.clone(), pr("C-1", "## Summary\nCenters them.\n\n## Testing\nA test.")).await;
    assert_eq!(res.status(), StatusCode::OK, "{}", res.text().await.unwrap());
    assert_eq!(
        owner_post("/p/imaginarium/C-1/send", form("Center fences", "", &fp)).await,
        "/p/imaginarium/C-1?draft=changed"
    );
    assert!(s.poster.posted.lock().unwrap().is_empty());

    // Send: pushed to the fork, the PR opened with the owner's words, watched from now on.
    let page =
        s.http.get(s.url("/p/imaginarium/C-1")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    let fp2 = page.split("name=\"fp\" value=\"").nth(1).unwrap().split('"').next().unwrap().to_owned();
    assert_eq!(
        owner_post("/p/imaginarium/C-1/send", form("Center fence delimiters on the axis", "", &fp2)).await,
        "/p/imaginarium/C-1?draft=sent"
    );
    let head = git_in(&up, &["rev-parse", "HEAD"]);
    assert_eq!(git_in(&fork, &["rev-parse", "refs/heads/center-fences"]), head);
    match &s.poster.posted.lock().unwrap()[0] {
        crate::outgoing::Post::Pr { repo, base, head, title, body } => {
            assert_eq!(
                (repo.as_str(), base.as_str(), head.as_str()),
                ("ophymx/formulary", "main", "giosuel:center-fences")
            );
            assert_eq!(title, "Center fence delimiters on the axis");
            assert!(body.contains("## Testing"));
        }
        p => panic!("{p:?}"),
    }
    let r =
        s.db.run(async |c| {
            Ok(crate::records::try_find(c, &crate::records::RecordRef::parse("imaginarium/C-1")?, None).await?.unwrap())
        })
        .await
        .unwrap();
    assert_eq!(r.state, "sent");
    assert_eq!(r.title, "ophymx/formulary#41: Center fence delimiters on the axis");
    assert_eq!(r.str("fork"), "giosuel/formulary");
    // A second press sends nothing more.
    assert_eq!(owner_post("/p/imaginarium/C-1/send", form("x", "", &fp2)).await, "/p/imaginarium/C-1?draft=changed");
    assert_eq!(s.poster.posted.lock().unwrap().len(), 1);

    // A reply to a maintainer, through MCP; then new commits on top of the PR's branch.
    let (ok, r) = mcp_tool(
        &s,
        &agent,
        &ts,
        "draft_contribution",
        json!({"type": "comment", "on": "C-1", "body": "Yes, still on 1.17."}),
    )
    .await;
    assert!(ok, "{r}");
    let page =
        s.http.get(s.url("/p/imaginarium/C-1")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("Post the comment"));
    let fp3 = page.split("name=\"fp\" value=\"").nth(1).unwrap().split('"').next().unwrap().to_owned();
    owner_post("/p/imaginarium/C-1/send", vec![("body", "Yes, still on 1.17.0.".into()), ("fp", fp3)]).await;
    assert_eq!(
        s.poster.posted.lock().unwrap()[1],
        crate::outgoing::Post::Comment {
            repo: "ophymx/formulary".into(),
            number: 41,
            body: "Yes, still on 1.17.0.".into()
        }
    );
    std::fs::write(up.join("fence.rs"), "let shift = center - axis; // rule 19\n").unwrap();
    git_in(&up, &["commit", "-q", "-am", "Cite the rule"]);
    let res = post_draft(
        agent.clone(),
        json!({"type": "commits", "on": "C-1", "body": "", "bundle": bundle_b64(&up, &head)}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK, "{}", res.text().await.unwrap());
    let page =
        s.http.get(s.url("/p/imaginarium/C-1")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("Push the commits") && page.contains("Cite the rule"));
    let fp4 = page.split("name=\"fp\" value=\"").nth(1).unwrap().split('"').next().unwrap().to_owned();
    owner_post("/p/imaginarium/C-1/send", vec![("body", String::new()), ("fp", fp4)]).await;
    assert_eq!(git_in(&fork, &["rev-parse", "refs/heads/center-fences"]), git_in(&up, &["rev-parse", "HEAD"]));
    assert_eq!(s.poster.posted.lock().unwrap().len(), 2, "no note, no comment");

    // An issue the owner drops: nothing is posted, the agent hears it.
    let (ok, r) = mcp_tool(
        &s,
        &agent,
        &ts,
        "draft_contribution",
        json!({"type": "issue", "repo": "loro-dev/loro", "title": "Slow redo", "body": "Redo gets slower."}),
    )
    .await;
    assert!(ok, "{r}");
    let id = r["id"].as_str().unwrap().split('/').nth(1).unwrap().to_owned();
    owner_post(&format!("/p/imaginarium/{id}/drop"), vec![("note", "not yet".into())]).await;
    let (_, news) = mcp_tool(&s, &agent, &ts, "since_last_check", json!({})).await;
    assert!(news.to_string().contains("not yet"), "{news}");
    assert_eq!(s.poster.posted.lock().unwrap().len(), 2);
}

/// Review of #195, item 2: "AgentFlow restarted while this was being sent" goes with the next
/// version of a new issue or PR, as it does for a comment.
#[tokio::test]
async fn a_new_version_of_an_interrupted_draft_has_no_restart_note() {
    let s = TestServer::start().await;
    let agent = s.token(TokenKind::Project, Some("imaginarium")).await;
    let cookie = s.owner_cookie().await;
    let ts = mcp_session(&s, &agent).await;
    let draft = json!({"type": "issue", "repo": "loro-dev/loro", "title": "Slow redo", "body": "Redo gets slower."});
    let (ok, r) = mcp_tool(&s, &agent, &ts, "draft_contribution", draft.clone()).await;
    assert!(ok, "{r}");
    // AgentFlow restarted while it was being sent: back with the owner, with the note.
    s.db.run(async |c| {
        q!("UPDATE records SET state = 'approved' WHERE kind = 'contribution'").exec(c).await?;
        assert_eq!(crate::outgoing::recover_interrupted(c).await?, 1);
        Ok(())
    })
    .await
    .unwrap();
    let page = owner_page(&s, &cookie, "/p/imaginarium/C-1").await;
    assert!(page.contains("AgentFlow restarted while"), "{page}");
    // The agent sends a new version.
    let mut again = draft;
    again["revise"] = "C-1".into();
    again["body"] = "Redo gets slower with every undo.".into();
    let (ok, r) = mcp_tool(&s, &agent, &ts, "draft_contribution", again).await;
    assert!(ok, "{r}");
    let page = owner_page(&s, &cookie, "/p/imaginarium/C-1").await;
    assert!(page.contains("with every undo") && !page.contains("AgentFlow restarted while"), "{page}");
}

/// The owner presses Send on the phone and the connection drops while GitHub is still answering:
/// the send finishes anyway and is recorded, like a button press (A-8, T-172). Before, the
/// request's future was dropped with the connection, and the draft said "being sent" for good.
/// A second press meanwhile posts nothing (NEW-1).
#[tokio::test]
async fn a_send_finishes_when_the_browser_goes_away() {
    let s = TestServer::start().await;
    let agent = s.token(TokenKind::Project, Some("imaginarium")).await;
    let cookie = s.owner_cookie().await;
    let ts = mcp_session(&s, &agent).await;
    let (ok, r) = mcp_tool(
        &s,
        &agent,
        &ts,
        "draft_contribution",
        json!({"type": "issue", "repo": "loro-dev/loro", "title": "Slow redo", "body": "Redo gets slower."}),
    )
    .await;
    assert!(ok, "{r}");
    let page =
        s.http.get(s.url("/p/imaginarium/C-1")).header(COOKIE, &cookie).send().await.unwrap().text().await.unwrap();
    let fp = page.split("name=\"fp\" value=\"").nth(1).unwrap().split('"').next().unwrap().to_owned();
    let form = [("title", "Slow redo"), ("body", "Redo gets slower."), ("fp", fp.as_str())];

    // GitHub is slow to answer; the phone gives up first and closes the connection.
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    *s.poster.gate.lock().unwrap() = Some(gate.clone());
    let phone = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    let press =
        phone.post(s.url("/p/imaginarium/C-1/send")).header(COOKIE, &cookie).header(ORIGIN, &s.base).form(&form).send();
    assert!(tokio::time::timeout(std::time::Duration::from_millis(500), press).await.is_err(), "still sending");
    drop(phone);
    assert_eq!(s.poster.posted.lock().unwrap().len(), 1, "the issue was handed to GitHub");

    // Another tab presses Send meanwhile: nothing more is posted, and the page says why.
    let res = s
        .http
        .post(s.url("/p/imaginarium/C-1/send"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &s.base)
        .form(&form)
        .send();
    let res = res.await.unwrap();
    assert_eq!(res.headers()[LOCATION].to_str().unwrap(), "/p/imaginarium/C-1?draft=sending");
    assert_eq!(s.poster.posted.lock().unwrap().len(), 1);
    let page = s
        .http
        .get(s.url("/p/imaginarium/C-1?draft=sending"))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("being sent already: a press a moment ago did it"), "{page}");

    // GitHub answers: the issue is open there, and the draft and the Log say so.
    gate.add_permits(1);
    let state = || async {
        s.db.run(async |c| Ok(crate::records::find_str(c, "imaginarium/C-1", None).await?.state)).await.unwrap()
    };
    let logged = || async { s.log_summaries().await.iter().any(|l| l.starts_with("sent C-1: https://github.com/")) };
    for _ in 0..100 {
        if state().await == "sent" && logged().await {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(state().await, "sent", "the issue is on GitHub, but the draft still says it's being sent");
    assert!(logged().await, "{:?}", s.log_summaries().await);
}

/// The owner drops a release that won't be tagged with its trash button (the owner, 2026-12-13:
/// "lets also make it so the interface has a trash can icon button to drop a tag"): it leaves the
/// Releases list and the overview, its Push tag is withdrawn, the agent hears of it, and the
/// button says just "Push tag" ("lets also rename the button to simply "push tag"").
#[tokio::test]
async fn the_owner_drops_a_release_with_its_trash_button() {
    use crate::github::fake::pr;
    let s = TestServer::start().await;
    let token = s.token(TokenKind::Project, Some("vinculum")).await;
    let sess = mcp_session(&s, &token).await;
    let call = |name: &'static str, args: Value| {
        let (s, token, sess) = (&s, token.clone(), sess.clone());
        async move { mcp_tool(s, &token, &sess, name, args).await }
    };
    call("update_project", json!({"repo": "giosuel/vinculum"})).await;
    s.github.set("giosuel/vinculum", pr(48, "main", "b48"));
    crate::poller::poll_once(&s.state).await.unwrap();
    let (ok, r) = call("add_release", json!({"tag": "v0.1.0+fix", "title": "Obsolete fix", "body": "Old."})).await;
    assert!(ok, "{r}");
    let button = r["tag_button"]["id"].as_i64().unwrap();
    let cookie = s.owner_cookie().await;
    for path in ["/p/vinculum?tab=prs", "/p/vinculum"] {
        let html = owner_page(&s, &cookie, path).await;
        assert!(
            html.contains(r#"<form class="rel-drop" method="post" action="/p/vinculum/R-1/drop-release">"#),
            "{html}"
        );
        assert!(
            html.contains(r#"aria-label="Drop v0.1.0+fix""#) && html.contains("data-confirm-ok=\"Drop\" data-danger>")
        );
    }
    let html = owner_page(&s, &cookie, "/p/vinculum?tab=prs").await;
    assert!(html.contains(r#"data-confirm-body>Push tag</button>"#), "{html}");
    assert!(
        html.contains(r#"data-confirm="Push tag v0.1.0+fix?" data-confirm-body>"#),
        "the tag stays in the question"
    );

    // Only the owner: an agent's token can't drop it.
    let res = s
        .http
        .post(s.url("/p/vinculum/R-1/drop-release"))
        .bearer_auth(&token)
        .header(ORIGIN, &s.base)
        .form(&[("next", "/p/vinculum?tab=prs")])
        .send()
        .await
        .unwrap();
    assert!(!res.status().is_success() && !res.status().is_redirection(), "{}", res.status());

    let drop = async |next: &str| {
        s.http
            .post(s.url("/p/vinculum/R-1/drop-release"))
            .header(COOKIE, &cookie)
            .header(ORIGIN, &s.base)
            .form(&[("next", next)])
            .send()
            .await
            .unwrap()
    };
    let res = drop("/p/vinculum?tab=prs").await;
    assert_eq!(res.headers()[LOCATION], "/p/vinculum?tab=prs&dropped=v0.1.0%2Bfix");
    let html = owner_page(&s, &cookie, "/p/vinculum?tab=prs&dropped=v0.1.0%2Bfix").await;
    assert!(
        html.contains("<span>Dropped v0.1.0+fix: it won&#39;t be tagged. The agent has been told.</span>"),
        "{html}"
    );
    assert!(!html.contains("rel-drop") && !html.contains("Obsolete fix"), "{html}");
    assert!(!owner_page(&s, &cookie, "/p/vinculum").await.contains("Obsolete fix"));

    let (_, rel) = call("get_record", json!({"id": "R-1"})).await;
    assert_eq!(rel["state"], "dropped", "{rel}");
    let row = s.state.db.run(async move |c| crate::actions::get(c, button).await).await.unwrap().unwrap();
    assert_eq!(row.state, "withdrawn");
    let (_, news) = call("since_last_check", json!({})).await;
    assert!(news.to_string().contains("The owner dropped the release R-1 (v0.1.0+fix)"), "{news}");
    // Once more: it isn't waiting any more, and nothing changes.
    assert_eq!(drop("/p/vinculum?tab=prs").await.status(), 400);
}
