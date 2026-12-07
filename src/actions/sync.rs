//! The rusqlite versions of actions's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::records::{self, Kind, Record};
use crate::util::{expand_home, now_ms};
use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::time::Duration;

use super::*;

pub fn from_row(r: &Row) -> rusqlite::Result<ActionRow> {
    Ok(ActionRow {
        id: r.get(0)?,
        record_id: r.get(1)?,
        label: r.get(2)?,
        kind: ButtonKind::parse(&r.get::<_, String>(3)?).unwrap_or(ButtonKind::Other),
        command: r.get(4)?,
        workdir: r.get(5)?,
        requires: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
        added_by: r.get(7)?,
        created_at: r.get(8)?,
        state: r.get(9)?,
        pressed_at: r.get(10)?,
        finished_at: r.get(11)?,
        exit_code: r.get(12)?,
        output: r.get(13)?,
        server: false,
    })
}

pub fn get(conn: &Connection, id: i64) -> anyhow::Result<Option<ActionRow>> {
    Ok(conn.query_row(&format!("SELECT {COLUMNS} FROM actions WHERE id = ?1"), [id], from_row).optional()?)
}

pub fn for_record(conn: &Connection, record_id: i64) -> anyhow::Result<Vec<ActionRow>> {
    let mut stmt = conn
        .prepare(&format!("SELECT {COLUMNS} FROM actions WHERE record_id = ?1 AND state != 'withdrawn' ORDER BY id"))?;
    let rows = stmt.query_map([record_id], from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn add(conn: &Connection, record: &Record, b: &NewButton, added_by: &str) -> anyhow::Result<i64> {
    let NewButton { label, kind, command, workdir, requires } = *b;
    if !matches!(record.kind, Kind::Pr | Kind::Release) {
        bail!("buttons belong to a PR or a release, not a {}", record.kind);
    }
    match (kind, record.kind) {
        (ButtonKind::Merge, Kind::Release) => bail!("a merge button belongs on a PR"),
        (ButtonKind::Tag, Kind::Pr) => bail!("a tag button belongs on a release"),
        _ => {}
    }
    let label = label.trim();
    if label.is_empty() || label.chars().count() > 60 {
        bail!("label: a few words, e.g. \"Merge\" or \"Push tag v0.0.5-m4\"");
    }
    let command = command.trim();
    check_shown_whole(command)?;
    // What the owner reads must be what runs: no invisible or reordering characters.
    for (what, text) in [("label", label), ("command", command), ("workdir", workdir)] {
        if let Some(c) = text.chars().find(|&c| hidden_char(c)) {
            bail!("{what} contains an invisible character (U+{:04X}); write it in plain text", c as u32);
        }
    }
    // The agent's own Merge button replaces the one AgentFlow put there by itself.
    if kind == ButtonKind::Merge {
        conn.execute(
            "UPDATE actions SET state = 'withdrawn' WHERE record_id = ?1 AND kind = 'merge' AND added_by = 'agentflow' AND state = 'waiting'",
            [record.id],
        )?;
    }
    // Check the required records exist now, so a typo doesn't leave a button that never unlocks.
    let mut resolved = Vec::new();
    for r in requires {
        resolved.push(records::sync::find_str(conn, r, Some(&record.project))?.ref_id);
    }
    conn.execute(
        "INSERT INTO actions (record_id, label, kind, command, workdir, requires, added_by, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            record.id,
            label,
            kind.as_str(),
            command,
            workdir.trim(),
            serde_json::to_string(&resolved)?,
            added_by,
            now_ms()
        ],
    )?;
    let id = conn.last_insert_rowid();
    records::sync::event(
        conn,
        Some(record.project_id),
        Some(record.id),
        "action.added",
        &format!("Button \"{label}\" added to {}", record.short_id()),
        added_by,
    )?;
    Ok(id)
}

/// After a restart, buttons that were running can't still be: mark them failed, so they can be
/// looked at, pressed again or withdrawn.
pub fn recover_interrupted(conn: &Connection) -> anyhow::Result<usize> {
    Ok(conn.execute(
        "UPDATE actions SET state = 'failed', finished_at = ?1,
            output = output || 'AgentFlow restarted while this ran. Check the result on GitHub before pressing it again.'
         WHERE state = 'running'",
        [now_ms()],
    )?)
}

pub fn withdraw(conn: &Connection, id: i64, by: &str) -> anyhow::Result<()> {
    let n =
        conn.execute("UPDATE actions SET state = 'withdrawn' WHERE id = ?1 AND state IN ('waiting', 'failed')", [id])?;
    if n == 0 {
        bail!("button {id} can't be withdrawn now (it ran, is running, or doesn't exist)");
    }
    let _ = by;
    Ok(())
}

/// The confirmation of a button. AgentFlow's own Merge and Push tag (the same command every time,
/// [`own_command`]) say what they do, read from the command itself; any other command is shown
/// whole as the command it is.
pub fn confirm(conn: &Connection, a: &ActionRow) -> anyhow::Result<Confirm> {
    use crate::prs::Described;
    let own = if own_command(conn, a)? { crate::prs::describe(&a.command) } else { None };
    Ok(match own {
        Some(Described::Merge { repo, number, method, head }) => {
            let how = match method.as_str() {
                "squash" => "squashed into one commit",
                "rebase" => "rebased",
                _ => "with a merge commit",
            };
            let pinned = if head.is_empty() {
                String::new()
            } else {
                format!(" GitHub refuses it if the branch got commits after {}.", &head[..7.min(head.len())])
            };
            Confirm {
                title: format!("Merge #{number}?"),
                lead: format!(
                    "This runs AgentFlow's merge command: #{number} in {repo} merges {how}, and its branch is \
                     deleted. It's the same command for every PR.{pinned}"
                ),
                command: a.command.clone(),
                ..Default::default()
            }
        }
        Some(Described::Tag { repo, tag, message }) => Confirm {
            title: format!("Push tag {tag}?"),
            lead: format!(
                "This runs AgentFlow's tag command: the newest commit on main in {repo} is tagged {tag}, and \
                 the tag is pushed. It's the same command for every release; only the message is the agent's."
            ),
            block_label: format!("Message, written by {}", a.added_by),
            block: message,
            command: a.command.clone(),
            ..Default::default()
        },
        None => {
            let dir = if a.workdir.is_empty() { "~" } else { &a.workdir };
            Confirm {
                title: format!("Run \"{}\"?", a.label),
                lead: format!(
                    "This runs a command that {} wrote, with bash in {dir} on the AgentFlow server. It runs \
                     exactly as shown.",
                    a.added_by
                ),
                block_label: "The command".into(),
                block: a.command.clone(),
                block_is_command: true,
                ..Default::default()
            }
        }
    })
}

/// Is this button's command the one AgentFlow makes itself for this very record: the merge of
/// this PR, or the tag of this release, in the project's own repository? Only those run with the
/// server's GitHub token. A command of the same shape that an agent wrote for another repository,
/// PR or tag, or put on a button of another kind (which skips the merge order), doesn't.
pub fn own_command(conn: &Connection, a: &ActionRow) -> anyhow::Result<bool> {
    use crate::prs::ServerCommand;
    if !a.workdir.is_empty() {
        return Ok(false);
    }
    let Some(command) = crate::prs::server_command(&a.command) else {
        return Ok(false);
    };
    let record = records::sync::get(conn, a.record_id)?;
    let project = crate::projects::sync::get_by_id(conn, record.project_id)?;
    let ours = |repo: &str| {
        crate::projects::looks_like_repo(project.repo.trim()) && repo.eq_ignore_ascii_case(project.repo.trim())
    };
    Ok(match (command, a.kind, record.kind) {
        (ServerCommand::Merge { repo, number }, ButtonKind::Merge, Kind::Pr) => ours(&repo) && number == record.number,
        (ServerCommand::Tag { repo, tag }, ButtonKind::Tag, Kind::Release) => ours(&repo) && tag == record.str("tag"),
        _ => false,
    })
}

/// Stores the result and tells the project's agent. `by` is the person who pressed it.
pub fn finish(conn: &Connection, a: &ActionRow, r: &RunResult, by: &str) -> anyhow::Result<()> {
    // One unit: a pushed tag whose release stayed "waiting" with its milestone open (an error
    // after the first statement) would offer Push tag again.
    crate::db::atomic(conn, |conn| finish_in(conn, a, r, by))
}

pub fn finish_in(conn: &Connection, a: &ActionRow, r: &RunResult, by: &str) -> anyhow::Result<()> {
    conn.execute(
        "UPDATE actions SET state = ?1, finished_at = ?2, exit_code = ?3, output = ?4 WHERE id = ?5",
        params![if r.ok { "done" } else { "failed" }, now_ms(), r.exit_code, r.output, a.id],
    )?;
    let record = records::sync::get(conn, a.record_id)?;
    let (kind, what) = if r.ok {
        ("action.done", format!("Owner pressed \"{}\" on {}: done", a.label, record.short_id()))
    } else {
        (
            "action.failed",
            format!(
                "Owner pressed \"{}\" on {}: failed, exit {}",
                a.label,
                record.short_id(),
                r.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "none".into())
            ),
        )
    };
    records::sync::event(conn, Some(record.project_id), Some(record.id), kind, &what, by)?;
    // Still waiting: the poller may have seen the tag on GitHub and marked it first.
    if r.ok && record.kind == Kind::Release && a.kind == ButtonKind::Tag && record.state == "waiting" {
        mark_tagged(conn, &record, by)?;
    }
    Ok(())
}

/// A release whose tag is pushed is tagged, and the milestone it closes is closed with that tag
/// (Imaginarium's agent, 2026-11-12). Its tag buttons still waiting are withdrawn: pressed, they
/// would only collide with the tag (the consultant, 2026-11-19, Imaginarium's R-1).
pub fn mark_tagged(conn: &Connection, record: &Record, by: &str) -> anyhow::Result<()> {
    crate::db::atomic(conn, |conn| mark_tagged_in(conn, record, by))
}

pub fn mark_tagged_in(conn: &Connection, record: &Record, by: &str) -> anyhow::Result<()> {
    records::sync::update(
        conn,
        record,
        by,
        records::Patch { state: Some("tagged".into()), quiet: true, ..Default::default() },
    )?;
    if let Some(mid) = record.milestone_id {
        let m = crate::projects::sync::get_milestone(conn, mid)?;
        if m.state != "closed" {
            let patch = crate::projects::MilestonePatch {
                state: Some("closed".into()),
                tag: Some(record.str("tag").to_owned()),
                ..Default::default()
            };
            crate::projects::sync::update_milestone(conn, &m, &patch, by)?;
        }
    }
    conn.execute(
        "UPDATE actions SET state = 'withdrawn' WHERE record_id = ?1 AND kind = 'tag' AND state IN ('waiting', 'failed')",
        [record.id],
    )?;
    Ok(())
}

/// Why the button is disabled, or Ok when it can be pressed.
pub fn enabled(conn: &Connection, a: &ActionRow) -> anyhow::Result<Result<(), String>> {
    match a.state.as_str() {
        "waiting" | "failed" => {}
        "running" => return Ok(Err("running now".into())),
        "done" => return Ok(Err("done".into())),
        s => return Ok(Err(s.into())),
    }
    // An open question that blocks the PR or release holds its buttons (Imaginarium's agent,
    // 2026-11-12: a Push tag button was live while the tag's name was still a question).
    let waiting: Option<i64> = conn
        .query_row(
            "SELECT q.number FROM links l JOIN records q ON q.id = l.from_id
             WHERE l.to_id = ?1 AND l.relation = 'blocks' AND q.kind = 'question' AND q.state = 'open'
             ORDER BY q.number LIMIT 1",
            [a.record_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(n) = waiting {
        return Ok(Err(format!("waits for the answer to Q-{n}")));
    }
    for req in &a.requires {
        let r = records::sync::find_str(conn, req, None)?;
        if !records::is_finished(&r) {
            return Ok(Err(format!("unlocks once {} is {}", records::display_id(&r), records::finished_word(r.kind))));
        }
    }
    let record = records::sync::get(conn, a.record_id)?;
    // A Merge button from before PRs were merged on GitHub (D-294) still runs only in order.
    if record.kind == Kind::Pr && a.is_merge() {
        if let Err(why) = crate::prs::merge_ready(&record) {
            return Ok(Err(why));
        }
        // A stacked PR merges after the one it's based on; one at the bottom must be based on
        // main.
        if let Some(o) =
            crate::prs::sync::merge_order(conn, record.project_id)?.into_iter().find(|o| o.record.id == record.id)
        {
            if let Some(after) = o.after {
                return Ok(Err(format!("merge #{after} first")));
            }
            if let Err(why) = crate::prs::ready_in_order(&o) {
                return Ok(Err(why));
            }
        }
    }
    Ok(Ok(()))
}

/// Marks an action running, if it may be pressed and the page showed this exact command.
pub fn claim(conn: &Connection, id: i64, shown_hash: &str) -> anyhow::Result<ActionRow> {
    let mut a = sync::get(conn, id)?.context("no such button")?;
    if a.hash() != shown_hash {
        bail!("this button's command isn't the one the page showed; reload and look again");
    }
    if let Err(why) = enabled(conn, &a)? {
        bail!("can't run it now: {why}");
    }
    let n = conn.execute(
        "UPDATE actions SET state = 'running', pressed_at = ?1 WHERE id = ?2 AND state IN ('waiting', 'failed')",
        params![now_ms(), id],
    )?;
    if n == 0 {
        bail!("it was pressed a moment ago");
    }
    a.server = sync::own_command(conn, &a)?;
    Ok(a)
}
