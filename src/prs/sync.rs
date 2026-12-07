//! The rusqlite versions of prs's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::github::PrInfo;
use crate::projects::Project;
use crate::records::{self, Kind, NewRecord, Patch, Query, Record};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde_json::{Map, Value};
use std::collections::HashMap;

use super::*;

/// Creates or updates the PR record for `info`. Fields the agent sets (ready, notes, links) stay.
pub fn upsert(
    conn: &Connection,
    project: &Project,
    repo: &str,
    info: &PrInfo,
    author: &str,
) -> anyhow::Result<(Record, SyncResult)> {
    let state = match info.state.as_str() {
        "merged" => "merged",
        "closed" => "closed",
        _ => "open",
    };
    let existing = records::sync::try_find(
        conn,
        &records::RecordRef { project: Some(project.slug.clone()), kind: Kind::Pr, number: info.number },
        None,
    )?;
    // PR numbers are per repository (T-157): after the project moved to another repository, its
    // #12 is another PR, and the old one's record keeps its history, links and releases. A
    // repository renamed on GitHub keeps its PRs: the same one is taken under the new name.
    if let Some(old) = &existing {
        let was = old.str("repo");
        if !was.is_empty() && !was.eq_ignore_ascii_case(repo) && !same_pr(old, info) {
            anyhow::bail!(
                "PR-{n} is {was}#{n}, so {repo}#{n} {NOT_FOLLOWED} (PR numbers are per repository)",
                n = info.number
            );
        }
    }
    // GitHub answers "unknown" while it works out whether a PR conflicts, which it does again for
    // every open PR after each merge: what it said last stays until it knows (03-8).
    let mergeable = match &existing {
        Some(old) if info.mergeable == "unknown" && !old.str("mergeable").is_empty() => old.str("mergeable").to_owned(),
        _ => info.mergeable.clone(),
    };
    let mut data = Map::new();
    data.insert("repo".into(), repo.into());
    data.insert("url".into(), info.url.clone().into());
    data.insert("base".into(), info.base.clone().into());
    data.insert("head".into(), info.head.clone().into());
    if !info.head_sha.is_empty() {
        data.insert("head_sha".into(), info.head_sha.clone().into());
    }
    data.insert("draft".into(), info.draft.into());
    data.insert("fork".into(), info.fork.into());
    data.insert("mergeable".into(), mergeable.clone().into());
    data.insert("ci".into(), info.ci.clone().into());

    let Some(old) = existing else {
        let r = records::sync::create(
            conn,
            project.id,
            author,
            NewRecord {
                kind: Some(Kind::Pr),
                number: Some(info.number),
                title: info.title.clone(),
                state: Some(state.into()),
                data,
                ..Default::default()
            },
        )?;
        link_by_branch(conn, project.id, &r, &info.head, author)?;
        // Seen for the first time: a PR that conflicts or fails CI already is news for its agent
        // (the poller finds a PR up to three minutes after it was opened, 03-5). Not a draft's, and
        // not for older PRs brought in by import, which the agent hears of in one line.
        let news = state == "open" && !info.draft && author != "import";
        let first = SyncResult {
            ci_failed: news && info.ci == "failing",
            conflicted: news && mergeable == "conflicting",
            ..Default::default()
        };
        announce(conn, project, &r, &first, author)?;
        return Ok((r, SyncResult { created: true, merged: state == "merged", ..first }));
    };
    let was_ready = merge_ready(&old).is_ok();
    // A draft made ready (or a PR opened again) is seen as for the first time: the problems it
    // has already were no news while it was a draft, so they are now (03-5).
    let was_draft = old.data.get("draft").and_then(Value::as_bool).unwrap_or(false);
    let anew = state == "open" && !info.draft && (was_draft || old.state != "open");
    let mut result = SyncResult {
        merged: state == "merged" && old.state != "merged",
        closed: state == "closed" && old.state != "closed",
        ci_failed: info.ci == "failing" && (anew || old.str("ci") != "failing"),
        conflicted: state == "open" && mergeable == "conflicting" && (anew || old.str("mergeable") != "conflicting"),
        ..Default::default()
    };
    // The revision keeps what changed; the events below say what matters (merged, closed, CI).
    let quiet = true;
    let (r, _) = records::sync::update(
        conn,
        &old,
        author,
        Patch { title: Some(info.title.clone()), state: Some(state.into()), data, quiet, ..Default::default() },
    )?;
    result.became_mergeable = !was_ready && merge_ready(&r).is_ok();
    link_by_branch(conn, project.id, &r, &info.head, author)?;
    withdraw_merge_buttons(conn, &r)?;
    announce(conn, project, &r, &result, author)?;
    Ok((r, result))
}

/// The agent hears about what GitHub did to its PR, and fixes a conflict before the owner merges
/// on GitHub (Q-37).
pub fn announce(
    conn: &Connection,
    project: &Project,
    r: &Record,
    result: &SyncResult,
    author: &str,
) -> anyhow::Result<()> {
    for (happened, kind, what) in [
        (result.merged, "pr.merged", format!("#{} merged: {}", r.number, r.title)),
        (result.closed, "pr.closed", format!("#{} closed without merging", r.number)),
        (result.ci_failed, "pr.ci_failed", format!("CI failing on #{}", r.number)),
        (
            result.conflicted,
            "pr.conflicting",
            format!("#{} has conflicts with {}: merge {} into it", r.number, r.str("base"), r.str("base")),
        ),
    ] {
        if happened {
            records::sync::event(conn, Some(project.id), Some(r.id), kind, &what, author)?;
        }
    }
    if result.merged {
        tell_stacked(conn, project, r, author)?;
    }
    Ok(())
}

/// The open PRs still based on a PR's branch after it merged: GitHub moves them onto its base only
/// when the branch is deleted, so each one's agent hears to retarget it (03-3). In a poll round the
/// open PRs are read before the merged one, so a PR GitHub did move is on its new base already.
pub fn tell_stacked(conn: &Connection, project: &Project, merged: &Record, author: &str) -> anyhow::Result<()> {
    let (head, into) = (merged.str("head"), merged.str("base"));
    if head.is_empty() || is_main_branch(head) || merged.data.get("fork").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(());
    }
    let open = records::sync::query(
        conn,
        &Query {
            project_id: Some(project.id),
            kinds: vec![Kind::Pr],
            states: vec!["open".into()],
            limit: 0,
            ..Default::default()
        },
    )?;
    for r in open.iter().filter(|r| r.str("base") == head && r.id != merged.id) {
        records::sync::event(
            conn,
            Some(project.id),
            Some(r.id),
            "pr.retarget",
            &format!(
                "#{n} is still based on {head}, which #{m} merged into {into}: retarget it (`gh pr edit {n} --base {into}`)",
                n = r.number,
                m = merged.number
            ),
            author,
        )?;
    }
    Ok(())
}

/// PRs are merged on GitHub (the owner, 2026-11-26, Q-37: "maybe we can delegate this to github?
/// like not even have the merge functionality inside agentflow?"): a Merge button from before
/// is withdrawn when its PR syncs.
pub fn withdraw_merge_buttons(conn: &Connection, pr: &Record) -> anyhow::Result<()> {
    conn.execute(
        "UPDATE actions SET state = 'withdrawn' WHERE record_id = ?1 AND kind = 'merge' AND state IN ('waiting', 'failed')",
        [pr.id],
    )?;
    Ok(())
}

/// A PR carries out the tasks whose branch is its head branch (Imaginarium's agent, 2026-11-12:
/// then update_pr with implements is only needed when the branch doesn't match).
pub fn link_by_branch(conn: &Connection, project_id: i64, pr: &Record, head: &str, author: &str) -> anyhow::Result<()> {
    if head.is_empty() {
        return Ok(());
    }
    let mut stmt = conn.prepare(
        "SELECT id FROM records WHERE project_id = ?1 AND kind = 'task' AND state != 'archived' AND json_extract(data, '$.branch') = ?2
         AND id NOT IN (SELECT to_id FROM links WHERE from_id = ?3 AND relation = 'implements')",
    )?;
    let ids: Vec<i64> =
        stmt.query_map(rusqlite::params![project_id, head, pr.id], |r| r.get(0))?.collect::<Result<_, _>>()?;
    for id in ids {
        let t = records::sync::get(conn, id)?;
        records::sync::link(conn, pr, &t, "implements", author)?;
    }
    Ok(())
}

/// Open PRs in merge order: a PR based on another PR's branch comes after it. Independent stacks
/// follow each other by their lowest number.
pub fn merge_order(conn: &Connection, project_id: i64) -> anyhow::Result<Vec<Ordered>> {
    let mut open = records::sync::query(
        conn,
        &Query {
            project_id: Some(project_id),
            kinds: vec![Kind::Pr],
            states: vec!["open".into()],
            limit: 0,
            ..Default::default()
        },
    )?;
    open.sort_by_key(|r| r.number);
    // Only this repository's own branches can be another PR's base. A fork's branch is in another
    // repository, even when it's called like one here: a fork's PR from its main would otherwise be
    // the base of every PR (T-169). A head called main is left out for records from before the
    // fork flag.
    let by_head: HashMap<String, i64> = open
        .iter()
        .filter(|r| {
            let head = r.str("head");
            !head.is_empty() && !is_main_branch(head) && !r.data.get("fork").and_then(Value::as_bool).unwrap_or(false)
        })
        .map(|r| (r.str("head").to_owned(), r.number))
        .collect();
    // A PR based on a merged PR's branch isn't on main: GitHub moves it onto the merged PR's base
    // only when the branch is deleted, which merging on GitHub doesn't do by itself, and merging it
    // as it is merges it into that branch (03-3, T-171). Which PR merged the branch says what to do.
    let mut merged = records::sync::query(
        conn,
        &Query {
            project_id: Some(project_id),
            kinds: vec![Kind::Pr],
            states: vec!["merged".into()],
            limit: 0,
            ..Default::default()
        },
    )?;
    merged.sort_by_key(|r| r.number);
    let merged_heads: HashMap<String, (i64, String)> = merged
        .iter()
        .filter(|r| !r.data.get("fork").and_then(Value::as_bool).unwrap_or(false))
        .map(|r| (r.str("head").to_owned(), (r.number, r.str("base").to_owned())))
        .collect();
    let base_ok = |r: &Record| {
        let b = r.str("base");
        b.is_empty() || is_main_branch(b)
    };
    let parent = |r: &Record| by_head.get(r.str("base")).copied().filter(|&n| n != r.number);
    let mut out = Vec::new();
    let mut placed = std::collections::HashSet::new();
    // Walk each stack from its root (a PR whose base isn't another open PR).
    fn place(
        r: &Record,
        open: &[Record],
        parent: &dyn Fn(&Record) -> Option<i64>,
        placed: &mut std::collections::HashSet<i64>,
        out: &mut Vec<Ordered>,
    ) {
        if !placed.insert(r.number) {
            return;
        }
        out.push(Ordered {
            record: r.clone(),
            position: out.len() + 1,
            after: parent(r),
            base_ok: false,
            merged_base: None,
        });
        for child in open.iter().filter(|c| parent(c) == Some(r.number)) {
            place(child, open, parent, placed, out);
        }
    }
    for r in open.iter().filter(|r| parent(r).is_none()) {
        place(r, &open, &parent, &mut placed, &mut out);
    }
    // A cycle of bases can't be ordered; list what's left at the end rather than hide it.
    for r in &open {
        if !placed.contains(&r.number) {
            placed.insert(r.number);
            out.push(Ordered {
                record: r.clone(),
                position: out.len() + 1,
                after: parent(r),
                base_ok: false,
                merged_base: None,
            });
        }
    }
    for o in &mut out {
        o.base_ok = base_ok(&o.record);
        if o.after.is_none() && !o.base_ok {
            o.merged_base = merged_heads.get(o.record.str("base")).cloned();
        }
    }
    Ok(out)
}

/// A repository's tags as GitHub has them now, in place of those kept before. Each is kept with
/// its repository: only the project's current one's are listed (03-4).
pub fn set_repo_tags(
    c: &Connection,
    project_id: i64,
    repo: &str,
    tags: &[crate::github::RepoTag],
) -> anyhow::Result<()> {
    let tx = c.unchecked_transaction()?;
    tx.execute("DELETE FROM repo_tags WHERE project_id = ?1", [project_id])?;
    for t in tags {
        tx.execute(
            "INSERT OR IGNORE INTO repo_tags (project_id, repo, name, at, title) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![project_id, repo.trim(), t.name, t.at, t.title],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// The project repository's newest tags (at most `limit`), and how many it has in all (up to
/// [`crate::github::TAGS_READ`]). A tag without a message of its own takes the title of the
/// release or milestone it closed. Tags of a repository the project had before aren't its own.
pub fn repo_tags(c: &Connection, project_id: i64, limit: i64) -> anyhow::Result<(Vec<crate::github::RepoTag>, i64)> {
    let total: i64 = c.query_row(
        "SELECT count(*) FROM repo_tags t JOIN projects p ON p.id = t.project_id
         WHERE t.project_id = ?1 AND lower(t.repo) = lower(trim(p.repo))",
        [project_id],
        |r| r.get(0),
    )?;
    let mut stmt = c.prepare(
        "SELECT t.name, t.at, CASE WHEN t.title != '' AND t.title != t.name THEN t.title ELSE coalesce(
             (SELECT r.title FROM records r WHERE r.project_id = t.project_id AND r.kind = 'release'
               AND json_extract(r.data, '$.tag') = t.name ORDER BY r.id DESC LIMIT 1),
             (SELECT m.title FROM milestones m WHERE m.project_id = t.project_id AND m.tag = t.name LIMIT 1), '') END
         FROM repo_tags t JOIN projects p ON p.id = t.project_id
         WHERE t.project_id = ?1 AND lower(t.repo) = lower(trim(p.repo)) ORDER BY t.at DESC, t.name DESC LIMIT ?2",
    )?;
    let tags = stmt
        .query_map(rusqlite::params![project_id, limit], |r| {
            Ok(crate::github::RepoTag { name: r.get(0)?, at: r.get(1)?, title: r.get(2)? })
        })?
        .collect::<Result<_, _>>()?;
    Ok((tags, total))
}

/// Every PR the release waits for is merged.
pub fn release_ready(c: &Connection, r: &Record) -> anyhow::Result<bool> {
    let waits: Vec<String> = r
        .data
        .get("waits_for")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    for w in waits {
        if records::sync::find_str(c, &w, None)?.state != "merged" {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Brings a project's older PRs (from before AgentFlow) in as PR records, so tasks can link to
/// them: those of `wanted` that aren't records yet. Returns the PRs added and how many task links
/// the import made by branch. The agent hears of it in one line, not one per PR.
pub fn import(
    c: &mut rusqlite::Connection,
    p: &crate::projects::Project,
    repo: &str,
    wanted: &[crate::github::PrInfo],
    by: &str,
) -> anyhow::Result<(Vec<i64>, i64)> {
    let tx = c.transaction()?;
    // The agent hears of the import in one line, not one per PR: if it had read all its
    // news before, the import's own events are marked read too.
    let caught_up = crate::waiting::sync::unread_count(&tx, p.id, &p.slug)? == 0;
    let mut added = Vec::new();
    for info in wanted {
        let exists = crate::records::sync::try_find(
            &tx,
            &crate::records::RecordRef {
                project: Some(p.slug.clone()),
                kind: crate::records::Kind::Pr,
                number: info.number,
            },
            None,
        )?
        .is_some();
        if !exists {
            upsert(&tx, p, repo, info, "import")?;
            added.push(info.number);
        }
    }
    if caught_up {
        let latest: i64 = tx.query_row("SELECT coalesce(max(seq), 0) FROM events", [], |r| r.get(0))?;
        crate::waiting::sync::set_cursor(&tx, p.id, latest)?;
    }
    let linked: i64 = tx.query_row(
        "SELECT count(*) FROM links l JOIN records r ON r.id = l.from_id
         WHERE r.project_id = ?1 AND r.kind = 'pr' AND l.relation = 'implements' AND l.author = 'import'",
        [p.id],
        |r| r.get(0),
    )?;
    if !added.is_empty() {
        crate::records::sync::event(
            &tx,
            Some(p.id),
            None,
            "pr.imported",
            &format!(
                "{} older PRs imported as records ({}–{}); link tasks to them with link (implements)",
                added.len(),
                added.iter().min().unwrap_or(&0),
                added.iter().max().unwrap_or(&0)
            ),
            by,
        )?;
    }
    tx.commit()?;
    Ok((added, linked))
}
