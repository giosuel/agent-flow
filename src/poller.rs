//! Keeps AgentFlow in step with GitHub. Every three minutes: each active project's open PRs and
//! every PR AgentFlow still thinks is open, and releases whose PRs are all merged. Every 30
//! minutes: contributions on other people's repositories. Merges, closes, CI
//! failures and contribution news become events for the project's agent; a PR or release
//! that becomes ready is a "something to review" notification.

use std::time::Duration;

use serde_json::Value;

use crate::activity::{self, Action, Entry, Via};
use crate::auth::Actor;
use crate::github::PrInfo;
use crate::push::{self, Notification};
use crate::records::{self, Kind, Query};
use crate::web::AppState;
use crate::{projects, prs};

pub const EVERY: Duration = Duration::from_secs(180);

pub fn spawn(state: AppState) {
    crate::background::supervise(state, "GitHub poller", Some(EVERY), |state, beat| async move {
        let mut tick = tokio::time::interval(EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut round: u64 = 0;
        loop {
            tick.tick().await;
            if let Err(e) = poll_once(&state).await {
                tracing::warn!("GitHub poll: {e:#}");
            }
            // Other people's repositories change slowly: every tenth round (30 minutes).
            if round.is_multiple_of(10)
                && let Err(e) = poll_contributions(&state).await
            {
                tracing::warn!("contribution watch: {e:#}");
            }
            round += 1;
            beat.round();
        }
    });
}

/// A failed check, in the log as a warning of the project's; the round goes on.
async fn warn(state: &AppState, project: &str, what: String) {
    let e = Entry::new(&Actor::System("poller"), Via::Poller, Action::System, what)
        .project(project.to_owned())
        .severity("warn");
    activity::write(&state.db, e).await;
}

/// One round over every active project with a repository.
pub async fn poll_once(state: &AppState) -> anyhow::Result<()> {
    let list = state.db.call(|c| projects::sync::list(c)).await?;
    for p in list.into_iter().filter(|p| p.status == "active" && !p.repo.is_empty()) {
        if let Err(e) = poll_project(state, &p).await {
            warn(state, &p.slug, format!("GitHub poll of {} failed: {e:#}", p.repo)).await;
        }
    }
    check_pushed_tags(state).await?;
    check_releases(state).await
}

pub async fn poll_project(state: &AppState, p: &projects::Project) -> anyhow::Result<()> {
    let infos = state.github.open_prs(&p.repo).await?;
    // A PR that can't be stored doesn't stop the others: one whose number is the record of another
    // repository's PR (T-157), say. The round's refusals go to the Log in one line.
    let (mut listed, mut refused) = (Vec::new(), Vec::new());
    for info in infos {
        let n = info.number;
        match apply(state, p, &p.repo, info).await {
            Ok(()) => listed.push(n),
            Err(e) => refused.push(format!("{e:#}")),
        }
    }
    // A PR that isn't followed (T-157) is refused every round for as long as it's open, but it's
    // news once: an event for the agent and a line in the Log the first time, not a warning every
    // three minutes (480 a day). The Pull requests tab shows what this round found. Any other
    // failure is logged as it comes.
    let (unfollowed, failed): (Vec<String>, Vec<String>) =
        refused.into_iter().partition(|why| why.contains(prs::NOT_FOLLOWED));
    let (pid, lines) = (p.id, unfollowed.clone());
    let mut news: Vec<String> = state
        .db
        .write(move |c| {
            let mut new = Vec::new();
            for line in lines {
                let told: bool = c.query_row(
                    "SELECT EXISTS (SELECT 1 FROM events WHERE project_id = ?1 AND kind = 'pr.not_followed' AND summary = ?2)",
                    rusqlite::params![pid, line],
                    |r| r.get(0),
                )?;
                if !told {
                    records::sync::event(c, Some(pid), None, "pr.not_followed", &line, prs::GITHUB)?;
                    new.push(line);
                }
            }
            Ok(new)
        })
        .await?;
    news.extend(failed);
    if !news.is_empty() {
        warn(state, &p.slug, format!("GitHub poll of {}: {}", p.repo, news.join("; "))).await;
    }
    {
        let mut all = state.unfollowed.lock().unwrap_or_else(|e| e.into_inner());
        if unfollowed.is_empty() {
            all.remove(&p.slug);
        } else {
            all.insert(p.slug.clone(), unfollowed);
        }
    }
    // PRs still open here that GitHub no longer lists (or whose number is another repository's PR
    // now): fetch each from its own repository to learn merged or closed. One that fails is logged
    // and retried next round; the others go on.
    let pid = p.id;
    let known_open: Vec<(i64, String)> = state
        .db
        .call(move |c| {
            let open = records::sync::query(
                c,
                &Query {
                    project_id: Some(pid),
                    kinds: vec![Kind::Pr],
                    states: vec!["open".into()],
                    ..Default::default()
                },
            )?;
            Ok(open.into_iter().map(|r| (r.number, r.str("repo").to_owned())).collect())
        })
        .await?;
    for (n, repo) in known_open.into_iter().filter(|(n, _)| !listed.contains(n)) {
        let repo = if repo.is_empty() { p.repo.clone() } else { repo };
        let fetched = state.github.pr(&repo, n).await;
        match fetched {
            Ok(info) => apply(state, p, &repo, info).await?,
            Err(e) => warn(state, &p.slug, format!("GitHub poll of {repo}#{n} failed: {e:#}")).await,
        }
    }
    // The repository's tags, for the Pull requests tab; kept as they were when GitHub doesn't answer.
    match state.github.tags(&p.repo).await {
        Ok(tags) => {
            let repo = p.repo.clone();
            state.db.call(move |c| prs::sync::set_repo_tags(c, pid, &repo, &tags)).await?
        }
        Err(e) => warn(state, &p.slug, format!("reading the tags of {} failed: {e:#}", p.repo)).await,
    }
    Ok(())
}

/// Stores one PR's state (with its events) and tells the owner when it became mergeable.
pub async fn apply(state: &AppState, p: &projects::Project, repo: &str, info: PrInfo) -> anyhow::Result<()> {
    let (project, repo) = (p.clone(), repo.to_owned());
    let (r, res) = state
        .db
        .call(move |c| {
            let tx = c.transaction()?;
            let out = prs::sync::upsert(&tx, &project, &repo, &info, prs::GITHUB)?;
            tx.commit()?;
            Ok(out)
        })
        .await?;
    if res.became_mergeable {
        notify_ready(state, &p.name, &r);
    }
    Ok(())
}

/// The repository's PRs a project's last poll couldn't follow, each with its reason.
pub fn unfollowed(state: &AppState, slug: &str) -> Vec<String> {
    state.unfollowed.lock().unwrap_or_else(|e| e.into_inner()).get(slug).cloned().unwrap_or_default()
}

pub fn notify_ready(state: &AppState, project_name: &str, pr: &records::Record) {
    state.push.spawn(
        push::Kind::Review,
        Notification {
            title: format!("{project_name}: ready to merge"),
            body: format!("{} {}", pr.short_id(), pr.title),
            url: format!("/p/{}?tab=prs", pr.project),
            tag: Some(pr.ref_id.clone()),
        },
    );
}

/// Waiting releases whose tag is on GitHub already (pushed by hand, outside AgentFlow): marked
/// tagged like after their button, so the button can't be pressed into a collision (the
/// consultant, 2026-11-19: Imaginarium's R-1 still waited after the owner pushed its tag).
pub async fn check_pushed_tags(state: &AppState) -> anyhow::Result<()> {
    let waiting = state
        .db
        .call(|c| {
            let list = records::sync::query(
                c,
                &Query { kinds: vec![Kind::Release], states: vec!["waiting".into()], limit: 0, ..Default::default() },
            )?;
            let mut out = Vec::new();
            for r in list.into_iter().filter(|r| !r.str("tag").is_empty()) {
                let repo = projects::sync::get_by_id(c, r.project_id)?.repo.trim().to_owned();
                if projects::looks_like_repo(&repo) {
                    out.push((repo, r));
                }
            }
            Ok(out)
        })
        .await?;
    for (repo, r) in waiting {
        let tag = r.str("tag").to_owned();
        match state.github.tag_exists(&repo, &tag).await {
            Ok(false) => {}
            Ok(true) => {
                state
                    .db
                    .write(move |c| {
                        // Still waiting: a press may have finished meanwhile. And not while its
                        // Push tag button runs: that tag is the button's, and its `finish` marks
                        // the release in a moment (this would call it "pushed outside AgentFlow").
                        let r = records::sync::get(c, r.id)?;
                        let pressed: bool = c.query_row(
                            "SELECT EXISTS (SELECT 1 FROM actions WHERE record_id = ?1 AND kind = 'tag' AND state = 'running')",
                            [r.id],
                            |row| row.get(0),
                        )?;
                        if r.state == "waiting" && !pressed {
                            crate::actions::sync::mark_tagged(c, &r, prs::GITHUB)?;
                            records::sync::event(
                                c,
                                Some(r.project_id),
                                Some(r.id),
                                "release.tagged",
                                &format!("{tag} is on GitHub already (pushed outside AgentFlow): marked tagged"),
                                prs::GITHUB,
                            )?;
                        }
                        Ok(())
                    })
                    .await?;
            }
            Err(e) => warn(state, &r.project, format!("checking tag {tag} of {repo} failed: {e:#}")).await,
        }
    }
    Ok(())
}

/// Releases whose PRs are all merged now: tell the owner once.
async fn check_releases(state: &AppState) -> anyhow::Result<()> {
    let ready = state
        .db
        .write(|c| {
            let waiting = records::sync::query(
                c,
                &Query { kinds: vec![Kind::Release], states: vec!["waiting".into()], limit: 0, ..Default::default() },
            )?;
            let mut out = Vec::new();
            for r in waiting {
                if r.data.get("notified_ready").and_then(Value::as_bool).unwrap_or(false)
                    || !prs::sync::release_ready(c, &r)?
                {
                    continue;
                }
                let mut data = serde_json::Map::new();
                data.insert("notified_ready".into(), true.into());
                let (r, _) = records::sync::update(
                    c,
                    &r,
                    prs::GITHUB,
                    records::Patch { data, quiet: true, ..Default::default() },
                )?;
                let name = projects::sync::get_by_id(c, r.project_id)?.name;
                records::sync::event(
                    c,
                    Some(r.project_id),
                    Some(r.id),
                    "release.ready",
                    &format!("{} can be tagged: every PR is merged", r.str("tag")),
                    prs::GITHUB,
                )?;
                out.push((name, r));
            }
            Ok(out)
        })
        .await?;
    for (name, r) in ready {
        state.push.spawn(
            push::Kind::Review,
            Notification {
                title: format!("{name}: ready to tag"),
                body: format!("{} {}", r.str("tag"), r.title),
                url: r.url(),
                tag: Some(r.ref_id.clone()),
            },
        );
    }
    Ok(())
}

/// Checks every watched PR and issue on other people's repositories.
pub async fn poll_contributions(state: &AppState) -> anyhow::Result<()> {
    let list = state.db.call(|c| crate::contributions::sync::watched(c)).await?;
    for r in list {
        let (repo, number) =
            (r.str("repo").to_owned(), r.data.get("number").and_then(serde_json::Value::as_i64).unwrap_or(0));
        let project = r.project.clone();
        let result = match state.github.item(&repo, number).await {
            // Compared with the record as it is now: GitHub took its time, and the agent may have
            // drafted a reply (or the owner sent one) since the list was read.
            Ok(info) => state
                .db
                .write(move |c| crate::contributions::sync::update(c, &records::sync::get(c, r.id)?, &info))
                .await
                .map(|_| ()),
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            warn(state, &project, format!("watching {repo}#{number} failed: {e:#}")).await;
        }
    }
    Ok(())
}
