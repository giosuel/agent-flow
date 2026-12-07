//! What the owner needs to test: each project's agent keeps a log of it, with categories of its
//! own choosing (the owner, 2026-11-11: "all agents held a log of things that i need to test with
//! a category (that the agent can define). all open log items will be attached to a new release. i
//! can talk to the agent to resolve these", "this should be in every release and old ones that
//! havent been checked yet are also put into newer builds").
//!
//! An item is open until the owner tested it (ticked and sent on a page, or told the agent, who
//! marks it), or the agent drops it. Every new release links the items open at the time, and keeps
//! the first release an item came with; release and build pages show what's still open.

use serde_json::{Map, Value, json};

use crate::q;
use crate::records::{self, Kind, NewRecord, Patch, Query, Record};
use crate::sql::Conn;
use crate::util::now_ms;

pub mod sync;

pub fn check_category(c: &str) -> anyhow::Result<String> {
    let c = c.split_whitespace().collect::<Vec<_>>().join(" ");
    if c.is_empty() || c.chars().count() > 40 {
        anyhow::bail!("give it a category of a few words (up to 40 characters), e.g. Import");
    }
    Ok(c)
}

/// Adds something to test; `build` is the build it comes with, if the agent says (an item without
/// one goes with the first build published after it, see `build_of`).
pub async fn add(
    conn: &mut Conn,
    project_id: i64,
    author: &str,
    title: &str,
    how: &str,
    category: &str,
    build: Option<&Record>,
) -> anyhow::Result<Record> {
    let category = check_category(category)?;
    let title = title.trim();
    if title.is_empty() || title.chars().count() > 200 {
        anyhow::bail!("say what to test in a line (up to 200 characters)");
    }
    if let Some(b) = build
        && (b.kind != Kind::Build || b.project_id != project_id)
    {
        anyhow::bail!("{} isn't one of this project's builds", b.ref_id);
    }
    let mut data = Map::new();
    data.insert("category".into(), category.into());
    if let Some(b) = build {
        data.insert("build".into(), b.short_id().into());
    }
    let r = records::create(
        conn,
        project_id,
        author,
        NewRecord {
            kind: Some(Kind::Test),
            title: title.to_owned(),
            body: how.trim().to_owned(),
            state: Some("open".into()),
            data,
            ..Default::default()
        },
    )
    .await?;
    if let Some(b) = build {
        records::link(conn, &r, b, "tests", author).await?;
    }
    Ok(r)
}

/// The build an item came with: the one the agent named, else the first build published after the
/// item was added (Q-8: "older items matched by publish time"); None before any. `builds` are the
/// project's builds, oldest first; the answer is a build's short id, e.g. "B-67".
pub fn build_of(item: &Record, builds: &[&Record]) -> Option<String> {
    let named = item.str("build");
    if !named.is_empty() {
        return Some(named.to_owned());
    }
    builds.iter().find(|b| b.created_at >= item.created_at).map(|b| b.short_id())
}

/// The owner's verdict on one item, from a page: works (tested, done), problem (stays open with
/// the problem in their words) or skip (dropped: they won't try it). The agent hears each.
/// A person marks an item tested (`by`: their username, D-272).
pub async fn owner_mark(conn: &mut Conn, item: &Record, verdict: &str, note: &str, by: &str) -> anyhow::Result<Record> {
    if item.kind != Kind::Test {
        anyhow::bail!("{} isn't something to test", item.ref_id);
    }
    if item.state != "open" {
        anyhow::bail!("{} is {} already", item.ref_id, item.state);
    }
    let note = note.trim();
    let mut data = Map::new();
    let (state, history, news) = match verdict {
        "works" => {
            data.insert("result".into(), "works".into());
            data.insert("tested_at".into(), now_ms().into());
            data.insert("tested_by".into(), by.into());
            if !note.is_empty() {
                data.insert("owner_note".into(), note.into());
            }
            (
                Some("tested".to_owned()),
                "tested by the owner: works",
                format!("Owner tested, works: {} {}", item.short_id(), item.title),
            )
        }
        "problem" => {
            if note.is_empty() {
                anyhow::bail!("say what went wrong");
            }
            let mut problems = item.data.get("problems").and_then(Value::as_array).cloned().unwrap_or_default();
            problems.push(json!({"at": now_ms(), "note": note, "by": by}));
            data.insert("problems".into(), Value::Array(problems));
            (
                None,
                "the owner found a problem",
                format!("Owner found a problem in {} {}: \"{note}\"", item.short_id(), item.title),
            )
        }
        "skip" => {
            data.insert("dropped_because".into(), "skipped by the owner".into());
            (
                Some("dropped".to_owned()),
                "skipped by the owner",
                format!("Owner skipped {} {}", item.short_id(), item.title),
            )
        }
        _ => anyhow::bail!("the verdict is works, problem or skip"),
    };
    let news = if verdict == "works" && !note.is_empty() { format!("{news}. Note: \"{note}\"") } else { news };
    let (r, _) =
        records::update(conn, item, by, Patch { state, data, quiet: true, note: history.into(), ..Default::default() })
            .await?;
    records::event(conn, Some(item.project_id), Some(item.id), &format!("test.{verdict}"), &news, by).await?;
    Ok(r)
}

/// A project's open items, by category (in the order categories first appeared), oldest first.
pub async fn open_items(conn: &mut Conn, project_id: i64) -> anyhow::Result<Vec<Record>> {
    let mut items = records::query(
        conn,
        &Query {
            project_id: Some(project_id),
            kinds: vec![Kind::Test],
            states: vec!["open".into()],
            limit: 0,
            ..Default::default()
        },
    )
    .await?;
    items.sort_by_key(|r| r.created_at);
    let mut order: Vec<String> = Vec::new();
    for r in &items {
        let c = r.str("category").to_owned();
        if !order.contains(&c) {
            order.push(c);
        }
    }
    items.sort_by_key(|r| (order.iter().position(|c| c == r.str("category")).unwrap_or(0), r.created_at));
    Ok(items)
}

/// How many are open, per project.
pub async fn open_count(conn: &mut Conn, project_id: i64) -> anyhow::Result<i64> {
    q!("SELECT count(*) FROM records WHERE project_id = ?1 AND kind = 'test' AND state = 'open'", project_id)
        .one(conn)
        .await
}

/// The ones tested or dropped, newest first.
pub async fn done_items(conn: &mut Conn, project_id: i64, limit: i64) -> anyhow::Result<Vec<Record>> {
    let mut items = records::query(
        conn,
        &Query {
            project_id: Some(project_id),
            kinds: vec![Kind::Test],
            states: vec!["tested".into(), "dropped".into()],
            limit: 0,
            ..Default::default()
        },
    )
    .await?;
    items.sort_by_key(|r| std::cmp::Reverse(r.updated_at));
    items.truncate(limit as usize);
    Ok(items)
}

/// A new release takes every open item along: linked to it, and the first release an item came
/// with is kept on the item.
pub async fn attach_to_release(conn: &mut Conn, release: &Record, author: &str) -> anyhow::Result<usize> {
    let tag = release.str("tag").to_owned();
    let label = if tag.is_empty() { release.title.clone() } else { tag };
    let items = open_items(conn, release.project_id).await?;
    for item in &items {
        records::link(conn, item, release, "tests", author).await?;
        if item.str("first_release").is_empty() {
            let mut data = Map::new();
            data.insert("first_release".into(), label.clone().into());
            records::update(conn, item, author, Patch { data, quiet: true, ..Default::default() }).await?;
        }
    }
    Ok(items.len())
}

/// The owner ticked these and sent: tested, it works. The agent hears it, with the owner's note.
pub async fn owner_tested(
    conn: &mut Conn,
    project_id: i64,
    ids: &[i64],
    note: &str,
    by: &str,
) -> anyhow::Result<Vec<Record>> {
    let mut done = Vec::new();
    for &id in ids {
        let r = records::get(conn, id).await?;
        if r.project_id != project_id || r.kind != Kind::Test || r.state != "open" {
            continue;
        }
        let mut data = Map::new();
        data.insert("result".into(), "works".into());
        data.insert("tested_at".into(), now_ms().into());
        data.insert("tested_by".into(), by.into());
        if !note.trim().is_empty() {
            data.insert("owner_note".into(), note.trim().into());
        }
        let (r, _) = records::update(
            conn,
            &r,
            by,
            Patch {
                state: Some("tested".into()),
                data,
                quiet: true,
                note: "tested by the owner: works".into(),
                ..Default::default()
            },
        )
        .await?;
        done.push(r);
    }
    if !done.is_empty() {
        let list = done.iter().map(|r| format!("{} {}", r.short_id(), r.title)).collect::<Vec<_>>().join("; ");
        let what = if note.trim().is_empty() {
            format!("Owner tested, works: {list}")
        } else {
            format!("Owner tested, works: {list}. Note: \"{}\"", note.trim())
        };
        records::event(conn, Some(project_id), done.first().map(|r| r.id), "test.tested", &what, by).await?;
    }
    Ok(done)
}

/// The agent, after talking to the owner: tested and works, a problem (the item stays open, with
/// the problem noted), or dropped (no longer needed).
pub async fn agent_resolve(
    conn: &mut Conn,
    item: &Record,
    result: &str,
    note: &str,
    author: &str,
) -> anyhow::Result<Record> {
    if item.kind != Kind::Test {
        anyhow::bail!("{} isn't something to test", item.ref_id);
    }
    if item.state != "open" {
        anyhow::bail!("{} is {} already", item.ref_id, item.state);
    }
    let note = note.trim();
    let mut data = Map::new();
    let state = match result {
        "works" => {
            data.insert("result".into(), "works".into());
            data.insert("tested_at".into(), now_ms().into());
            data.insert("tested_by".into(), "owner, told the agent".into());
            if !note.is_empty() {
                data.insert("owner_note".into(), note.into());
            }
            Some("tested".to_owned())
        }
        "problem" => {
            if note.is_empty() {
                anyhow::bail!("say what the problem is, as the owner put it");
            }
            let mut problems = item.data.get("problems").and_then(Value::as_array).cloned().unwrap_or_default();
            problems.push(json!({"at": now_ms(), "note": note}));
            data.insert("problems".into(), Value::Array(problems));
            None
        }
        "dropped" => {
            if !note.is_empty() {
                data.insert("dropped_because".into(), note.into());
            }
            Some("dropped".to_owned())
        }
        _ => anyhow::bail!("the result is works, problem or dropped"),
    };
    let (r, _) = records::update(conn, item, author, Patch { state, data, ..Default::default() }).await?;
    Ok(r)
}
