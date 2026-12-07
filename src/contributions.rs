//! PRs and issues on other people's repositories, kept as records of the project they came from
//! and watched: a new comment, a merge or a close is told to that project's agent. (This replaces
//! the consultant's external-watch timer once the agents move over.)

use serde_json::{Map, Value};

use crate::github::ItemInfo;
use crate::records::{self, Kind, NewRecord, Patch, Query, Record};
use crate::sql::Conn;

/// The state of one still open on GitHub, so still watched.
const WATCHING: &str = "sent";

/// The record's state for what GitHub says, when it's finished there; None while it's open.
fn finished_state(github_state: &str) -> Option<&'static str> {
    match github_state {
        "merged" => Some("merged"),
        "closed" => Some("closed"),
        _ => None,
    }
}

/// Most contributions a project can have watched at once: each costs GitHub calls every round.
pub const MAX_WATCHED: usize = 50;

/// Refuses a new one when the project watches MAX_WATCHED already.
pub async fn check_room(conn: &mut Conn, project_id: i64) -> anyhow::Result<()> {
    let open = records::query(
        conn,
        &Query {
            project_id: Some(project_id),
            kinds: vec![Kind::Contribution],
            states: vec![WATCHING.into()],
            limit: 0,
            ..Default::default()
        },
    )
    .await?
    .len();
    if open >= MAX_WATCHED {
        anyhow::bail!("this project watches {open} contributions already; that's the most at once");
    }
    Ok(())
}

/// Starts watching `repo#number` for a project. Idempotent.
pub async fn track(
    conn: &mut Conn,
    project_id: i64,
    repo: &str,
    number: i64,
    info: &ItemInfo,
    author: &str,
) -> anyhow::Result<Record> {
    let existing = records::query(
        conn,
        &Query { project_id: Some(project_id), kinds: vec![Kind::Contribution], ..Default::default() },
    )
    .await?
    .into_iter()
    .find(|r| r.str("repo") == repo && r.data.get("number").and_then(Value::as_i64) == Some(number));
    if let Some(r) = existing {
        return Ok(r);
    }
    // The draft of this PR or issue, when it was sent some other way (its Send failed and the
    // agent opened it with the owner's go): it becomes the watched record instead of waiting on
    // the owner for good next to a second one (imaginarium/C-2 and C-3, 2026-11-24).
    if let Some(d) = unsent_draft(conn, project_id, repo, info).await? {
        let mut data = Map::new();
        data.insert("number".into(), number.into());
        data.insert("url".into(), info.url.clone().into());
        data.insert("sent_title".into(), d.title.clone().into());
        data.insert("sent_body".into(), d.body.clone().into());
        data.insert("sent_at".into(), crate::util::now_ms().into());
        data.insert("sent_by".into(), author.into());
        data.insert("comments".into(), info.comments.into());
        data.insert("reviews".into(), info.reviews.into());
        data.insert("review_comments".into(), info.review_comments.into());
        let state = finished_state(&info.state).unwrap_or(WATCHING);
        let (r, _) = records::update(
            conn,
            &d,
            author,
            Patch {
                title: Some(format!("{repo}#{number}: {}", info.title)),
                state: Some(state.into()),
                data,
                note: format!("sent outside AgentFlow: {}", info.url),
                ..Default::default()
            },
        )
        .await?;
        return Ok(r);
    }
    check_room(conn, project_id).await?;
    let mut data = Map::new();
    data.insert("repo".into(), repo.into());
    data.insert("number".into(), number.into());
    data.insert("url".into(), info.url.clone().into());
    data.insert("type".into(), if info.is_pr { "pr" } else { "issue" }.into());
    data.insert("comments".into(), info.comments.into());
    data.insert("reviews".into(), info.reviews.into());
    data.insert("review_comments".into(), info.review_comments.into());
    let state = finished_state(&info.state).unwrap_or(WATCHING);
    records::create(
        conn,
        project_id,
        author,
        NewRecord {
            kind: Some(Kind::Contribution),
            title: format!("{repo}#{number}: {}", info.title),
            state: Some(state.into()),
            data,
            ..Default::default()
        },
    )
    .await
}

/// A draft PR or issue of the project, not sent yet, for the same repository with GitHub's title.
async fn unsent_draft(conn: &mut Conn, project_id: i64, repo: &str, info: &ItemInfo) -> anyhow::Result<Option<Record>> {
    let kind = if info.is_pr { "pr" } else { "issue" };
    let title = info.title.trim();
    Ok(records::query(
        conn,
        &Query {
            project_id: Some(project_id),
            kinds: vec![Kind::Contribution],
            states: vec!["draft".into(), "shown".into(), "approved".into()],
            limit: 0,
            ..Default::default()
        },
    )
    .await?
    .into_iter()
    .find(|r| {
        r.str("repo").eq_ignore_ascii_case(repo)
            && r.str("type") == kind
            && r.data.get("number").is_none()
            && r.title.trim().eq_ignore_ascii_case(title)
    }))
}

/// Applies what GitHub says now; returns what to tell the agent, if anything changed.
pub async fn update(conn: &mut Conn, r: &Record, info: &ItemInfo) -> anyhow::Result<Option<String>> {
    let state = finished_state(&info.state).unwrap_or(r.state.as_str());
    let counts = [
        ("comments", info.comments, "new comment", "new comments"),
        ("reviews", info.reviews, "new review", "new reviews"),
        ("review_comments", info.review_comments, "new comment on the code", "new comments on the code"),
    ];
    let mut news = Vec::new();
    let mut moved = false;
    for (key, now, one, many) in counts {
        // A record from before a count was kept starts from today's number, quietly.
        let Some(before) = r.data.get(key).and_then(Value::as_i64) else {
            moved = true;
            continue;
        };
        if now > before {
            let n = now - before;
            news.push(format!("{n} {}", if n == 1 { one } else { many }));
        }
        moved |= now != before;
    }
    if state != r.state {
        news.push(format!("now {state}"));
    }
    if news.is_empty() && !moved {
        return Ok(None);
    }
    let mut data = Map::new();
    for (key, now, ..) in counts {
        data.insert(key.into(), now.into());
    }
    let (r, _) = records::update(
        conn,
        r,
        "github",
        // Only a state GitHub reports is written: "the state I read" would undo a change since.
        Patch { state: finished_state(&info.state).map(Into::into), data, quiet: true, ..Default::default() },
    )
    .await?;
    if news.is_empty() {
        return Ok(None);
    }
    let what = format!("{}: {} ({})", r.title, news.join(", "), r.str("url"));
    records::event(conn, Some(r.project_id), Some(r.id), "contribution.updated", &what, "github").await?;
    Ok(Some(what))
}

/// Contributions still worth watching: not merged or closed.
pub async fn watched(conn: &mut Conn) -> anyhow::Result<Vec<Record>> {
    records::query(
        conn,
        &Query { kinds: vec![Kind::Contribution], states: vec![WATCHING.into()], ..Default::default() },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn item(state: &str, comments: i64) -> ItemInfo {
        ItemInfo {
            title: "Undo leaves content".into(),
            url: "https://github.com/loro-dev/loro/issues/1255".into(),
            is_pr: false,
            state: state.into(),
            comments,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn reviews_and_code_comments_count_too() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "imaginarium", "Imaginarium", "t").await?;
            let pr = |reviews, review_comments| ItemInfo {
                title: "Fix the parser".into(),
                url: "https://github.com/ophymx/formulary/pull/4".into(),
                is_pr: true,
                state: "open".into(),
                comments: 0,
                reviews,
                review_comments,
            };
            let r = super::track(c, p.id, "ophymx/formulary", 4, &pr(0, 0), "consultant").await?;
            let news = super::update(c, &r, &pr(1, 3)).await?.unwrap();
            assert!(news.contains("1 new review") && news.contains("3 new comments on the code"), "{news}");
            let r = records::get(c, r.id).await?;
            assert_eq!(super::update(c, &r, &pr(1, 3)).await?, None, "nothing new");
            // A record from before reviews were counted takes today's numbers without news.
            let mut data = Map::new();
            data.insert("reviews".into(), Value::Null);
            let (old, _) = records::update(c, &r, "t", Patch { data, quiet: true, ..Default::default() }).await?;
            assert_eq!(super::update(c, &old, &pr(2, 3)).await?, None);
            assert_eq!(records::get(c, r.id).await?.data.get("reviews").and_then(Value::as_i64), Some(2));
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_draft_sent_another_way_becomes_the_watched_record() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "imaginarium", "Imaginarium", "t").await?;
            let mut data = Map::new();
            data.insert("repo".into(), "bjornharrtell/plantuml-rs".into());
            data.insert("type".into(), "pr".into());
            data.insert("branch".into(), "optional-graphviz".into());
            let draft = records::create(
                c,
                p.id,
                "imaginarium",
                NewRecord {
                    kind: Some(Kind::Contribution),
                    title: "feat(core): optional graphviz feature".into(),
                    body: "Two small changes".into(),
                    state: Some("shown".into()),
                    data,
                    ..Default::default()
                },
            )
            .await?;
            let pr = ItemInfo {
                title: "feat(core): optional graphviz feature".into(),
                url: "https://github.com/bjornharrtell/plantuml-rs/pull/5".into(),
                is_pr: true,
                state: "merged".into(),
                ..Default::default()
            };
            let r = super::track(c, p.id, "bjornharrtell/plantuml-rs", 5, &pr, "imaginarium").await?;
            assert_eq!(r.id, draft.id, "the draft itself, not a second record");
            assert_eq!(r.state, "merged");
            assert_eq!(r.title, "bjornharrtell/plantuml-rs#5: feat(core): optional graphviz feature");
            assert_eq!(r.data.get("number").and_then(Value::as_i64), Some(5));
            assert_eq!(r.str("branch"), "optional-graphviz", "the draft's own data stays");
            assert!(crate::outgoing::pending(&r).is_none(), "no longer waiting on the owner");
            // Another PR to the same repository doesn't take a draft that isn't its own.
            let other = ItemInfo { title: "fix: something else".into(), ..pr.clone() };
            assert_ne!(
                super::track(c, p.id, "bjornharrtell/plantuml-rs", 6, &other, "imaginarium").await?.id,
                draft.id
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn watching_reports_comments_and_closes() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "imaginarium", "Imaginarium", "t").await?;
            let r = super::track(c, p.id, "loro-dev/loro", 1255, &item("open", 0), "consultant").await?;
            assert_eq!(
                super::track(c, p.id, "loro-dev/loro", 1255, &item("open", 0), "consultant").await?.id,
                r.id,
                "once"
            );
            assert_eq!(super::update(c, &r, &item("open", 0)).await?, None);
            let news = super::update(c, &r, &item("open", 2)).await?.unwrap();
            assert!(news.contains("2 new comments"), "{news}");
            let r = records::get(c, r.id).await?;
            let news = super::update(c, &r, &item("closed", 2)).await?.unwrap();
            assert!(news.contains("now closed"));
            assert!(super::watched(c).await?.is_empty());
            let events = crate::waiting::unread(c, p.id, "imaginarium").await?;
            assert_eq!(events.iter().filter(|e| e.kind == "contribution.updated").count(), 2);
            // Only so many are watched at once; closed ones don't count.
            for n in 0..MAX_WATCHED as i64 {
                super::track(c, p.id, "loro-dev/loro", 2000 + n, &item("open", 0), "consultant").await?;
            }
            assert!(super::track(c, p.id, "loro-dev/loro", 9999, &item("open", 0), "consultant").await.is_err());
            Ok(())
        })
        .await
        .unwrap();
    }

    /// The watcher reads its list, asks GitHub, then writes: a reply drafted in between stays,
    /// and so does a state that changed.
    #[tokio::test]
    async fn the_watcher_keeps_a_reply_drafted_while_it_asked_github() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "imaginarium", "Imaginarium", "t").await?;
            super::track(c, p.id, "loro-dev/loro", 1255, &item("open", 0), "consultant").await?;
            // The round starts: the watcher's snapshot.
            let seen = super::watched(c).await?.remove(0);
            // Meanwhile the agent drafts a comment (draft_contribution writes data.reply).
            let mut data = Map::new();
            data.insert(
                "reply".into(),
                serde_json::json!({"type": "comment", "body": "Still on 1.17.", "state": "shown"}),
            );
            let current = records::get(c, seen.id).await?;
            records::update(c, &current, "imaginarium", Patch { data, quiet: true, ..Default::default() }).await?;
            // GitHub answers: one new comment.
            super::update(c, &seen, &item("open", 1)).await?;
            let now = records::get(c, seen.id).await?;
            assert_eq!(now.data["comments"], 1);
            assert_eq!(now.data["reply"]["body"], "Still on 1.17.", "the agent's draft is gone: {}", now.data);

            // An open item's state isn't written from the watcher's copy either.
            let seen = records::get(c, seen.id).await?;
            let closed = Patch { state: Some("closed".into()), quiet: true, ..Default::default() };
            records::update(c, &seen, "github", closed).await?;
            super::update(c, &seen, &item("open", 2)).await?;
            assert_eq!(records::get(c, seen.id).await?.state, "closed");
            Ok(())
        })
        .await
        .unwrap();
    }
}
