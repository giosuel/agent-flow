//! How work moves through steps (the owner, 2026-11-12): a step starts by itself when its first
//! task goes to doing; the agent concludes it, with a few lines, once its tasks are done. A step is
//! one PR, each of its tasks a commit in it (the owner, 2026-12-03, imaginarium/D-557: "make this
//! the default for all projects"), and the owner merges it once they've tried it. Its open PR and
//! untested builds don't hold the step: the next one starts on top. A task is blocked
//! either by a question (anything that needs the owner: "if its facing me, it always links to a
//! question") or by a short note (an agent's review, a remote build); answering the question
//! unblocks it.

use anyhow::bail;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

use crate::projects::{self, Milestone};
use crate::records::{self, Kind, Patch, Query, Record, event};
use crate::util::now_ms;

/// Task states that keep a step from concluding: still to do, in progress, or waiting on
/// something. "review" (its PR is open) doesn't: a step's open PR never holds it.
pub const OPEN: &[&str] = &["todo", "doing", "blocked"];

/// "2 h", "40 min", "1 h 30 min", "1.5h", "90m" → minutes. Estimates are the agent's own words,
/// but they have to be readable as a duration so actual times can be set against them.
pub fn parse_minutes(s: &str) -> Option<i64> {
    let s = s.trim().to_lowercase().replace(',', ".");
    if s.is_empty() {
        return None;
    }
    let mut total = 0.0;
    let mut num = String::new();
    let mut unit = String::new();
    let mut found = false;
    let mut flush = |num: &mut String, unit: &mut String| -> Option<()> {
        if num.is_empty() {
            return if unit.is_empty() { Some(()) } else { None };
        }
        let n: f64 = num.parse().ok()?;
        let factor = match unit.as_str() {
            "h" | "hr" | "hrs" | "hour" | "hours" => 60.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 1.0,
            "d" | "day" | "days" => 8.0 * 60.0,
            _ => return None,
        };
        total += n * factor;
        found = true;
        num.clear();
        unit.clear();
        Some(())
    };
    for ch in s.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            if !unit.is_empty() {
                flush(&mut num, &mut unit)?;
            }
            num.push(ch);
        } else if ch.is_alphabetic() {
            unit.push(ch);
        } else if ch.is_whitespace() {
            continue;
        } else {
            return None;
        }
    }
    flush(&mut num, &mut unit)?;
    (found && total > 0.0 && total < 60.0 * 24.0 * 30.0).then(|| total.round() as i64)
}

/// Where a task came from: planned with its step, or added while the step was under way.
pub const SOURCES: &[&str] = &["planned", "owner_feedback", "found", "review", "bug"];

/// A task went to doing: its step (and the step's milestone) start if they hadn't.
pub fn task_started(conn: &Connection, task: &Record, actor: &str) -> anyhow::Result<Vec<String>> {
    let mut started = Vec::new();
    let Some(mid) = task.milestone_id else { return Ok(started) };
    let m = projects::get_milestone(conn, mid)?;
    let mut chain = vec![m.clone()];
    if let Some(parent) = m.parent_id {
        chain.push(projects::get_milestone(conn, parent)?);
    }
    for m in chain {
        if m.state == "planned" {
            let now = now_ms();
            conn.execute(
                "UPDATE milestones SET state = 'active', started_at = coalesce(started_at, ?1), updated_at = ?1 WHERE id = ?2",
                params![now, m.id],
            )?;
            let what = if m.parent_id.is_some() { "Step" } else { "Milestone" };
            event(
                conn,
                Some(m.project_id),
                Some(task.id),
                "milestone.started",
                &format!("{what} {} started: {} went to doing", m.name, task.short_id()),
                actor,
            )?;
            started.push(m.name);
        }
    }
    Ok(started)
}

/// The tasks of one step (or of a milestone itself, without its steps), in the agent's order.
pub fn tasks_of(conn: &Connection, milestone_id: i64) -> anyhow::Result<Vec<Record>> {
    let m = projects::get_milestone(conn, milestone_id)?;
    let mut all =
        records::query(conn, &Query { project_id: Some(m.project_id), kinds: vec![Kind::Task], ..Default::default() })?;
    all.retain(|t| t.milestone_id == Some(milestone_id));
    sort_by_position(&mut all);
    Ok(all)
}

pub fn sort_by_position(tasks: &mut [Record]) {
    tasks.sort_by(|a, b| {
        a.position.unwrap_or(f64::MAX).partial_cmp(&b.position.unwrap_or(f64::MAX)).unwrap_or(std::cmp::Ordering::Equal)
    });
}

#[derive(Debug)]
pub struct Concluded {
    pub step: Milestone,
    pub moved: Vec<String>,
}

/// Concludes a step with the agent's summary. Its open tasks must be dealt with first (moved,
/// parked or dropped), or moved together with `move_open_to`.
pub fn conclude(
    conn: &Connection,
    step: &Milestone,
    summary: &str,
    move_open_to: Option<&Milestone>,
    actor: &str,
) -> anyhow::Result<Concluded> {
    if step.state == "closed" {
        bail!("{} is concluded already", step.name);
    }
    let summary = summary.trim();
    if summary.is_empty() {
        bail!("say in a few lines what the step brought (what shipped, what turned up, what's next)");
    }
    let open: Vec<Record> = tasks_of(conn, step.id)?.into_iter().filter(|t| OPEN.contains(&t.state.as_str())).collect();
    let mut moved = Vec::new();
    if !open.is_empty() {
        let Some(to) = move_open_to else {
            let list = open.iter().map(|t| format!("{} ({})", t.short_id(), t.state)).collect::<Vec<_>>().join(", ");
            bail!(
                "{} still has open tasks: {list}. Move each to another step, park it or drop it (update_task), \
                 or pass move_open_to to move them all",
                step.name
            );
        };
        if to.id == step.id || to.project_id != step.project_id {
            bail!("move_open_to is another step or milestone of the same project");
        }
        if to.state == "closed" {
            bail!("{} is concluded; move the open tasks to a step that isn't", to.name);
        }
        for t in &open {
            records::update(
                conn,
                t,
                actor,
                Patch {
                    milestone_id: Some(Some(to.id)),
                    note: format!("moved from {} when it concluded", step.name),
                    ..Default::default()
                },
            )?;
            moved.push(t.short_id());
        }
    }
    let now = now_ms();
    conn.execute(
        "UPDATE milestones SET state = 'closed', closed_at = ?1, summary = ?2, started_at = coalesce(started_at, ?1), updated_at = ?1
         WHERE id = ?3",
        params![now, crate::activity::redact(summary), step.id],
    )?;
    let first = summary.lines().next().unwrap_or("");
    let what = if step.parent_id.is_some() { "Step" } else { "Milestone" };
    let moved_note = if moved.is_empty() { String::new() } else { format!(" ({} moved on)", moved.join(", ")) };
    event(
        conn,
        Some(step.project_id),
        None,
        "milestone.concluded",
        &format!("{what} {} concluded: {first}{moved_note}", step.name),
        actor,
    )?;
    Ok(Concluded { step: projects::get_milestone(conn, step.id)?, moved })
}

/// Archives a task, decision or question (the owner, 2026-11-12: agents "add/edit/delete(archive)"
/// freely): hidden from the lists, kept with its history, restorable. `with` is the milestone it
/// was archived along with, so restoring that milestone brings it back. An open question stops
/// blocking its tasks.
pub fn archive_record(
    conn: &Connection,
    r: &Record,
    reason: &str,
    with: Option<i64>,
    actor: &str,
) -> anyhow::Result<Record> {
    if !matches!(r.kind, Kind::Task | Kind::Decision | Kind::Question) {
        bail!("{} is a {}; tasks, decisions and questions are archived", r.ref_id, r.kind);
    }
    let reason = reason.trim();
    if reason.is_empty() {
        bail!("say why it's archived");
    }
    if r.state == "archived" {
        return Ok(r.clone());
    }
    let mut data = Map::new();
    data.insert("archived_from".into(), r.state.clone().into());
    data.insert("archive_reason".into(), reason.into());
    if let Some(m) = with {
        data.insert("archived_with".into(), m.into());
    }
    let (rec, _) = records::update(
        conn,
        r,
        actor,
        Patch { state: Some("archived".into()), data, note: format!("archived: {reason}"), ..Default::default() },
    )?;
    if r.kind == Kind::Question && r.state == "open" {
        unblock_after(conn, &rec, &format!("{} archived", r.short_id()), actor)?;
    }
    Ok(rec)
}

/// Brings an archived task, decision or question back to the state it had.
pub fn restore_record(conn: &Connection, r: &Record, actor: &str) -> anyhow::Result<Record> {
    if r.state != "archived" {
        bail!("{} isn't archived", r.ref_id);
    }
    let back = match r.str("archived_from") {
        "" => r.kind.states()[0].to_owned(),
        s => s.to_owned(),
    };
    let mut data = Map::new();
    for k in ["archived_from", "archive_reason", "archived_with"] {
        data.insert(k.into(), Value::Null);
    }
    let (rec, _) = records::update(
        conn,
        r,
        actor,
        Patch { state: Some(back), data, note: "restored".into(), ..Default::default() },
    )?;
    Ok(rec)
}

/// What archiving a milestone or step did.
#[derive(Debug, Default)]
pub struct Archived {
    pub steps: Vec<String>,
    pub archived: Vec<String>,
    pub moved: Vec<String>,
}

/// Archives a step, or a milestone with its steps. A step's tasks move to `move_to` (with its
/// notes, PRs and timings), or are archived with it; what isn't a task goes to `move_to` or up to
/// its milestone. A milestone's steps, tasks and the decisions and questions scoped to it are
/// archived with it; project-wide decisions stay.
pub fn archive_milestone(
    conn: &Connection,
    m: &Milestone,
    move_to: Option<&Milestone>,
    reason: &str,
    actor: &str,
) -> anyhow::Result<Archived> {
    let reason = reason.trim();
    if reason.is_empty() {
        bail!("say why it's archived, in reason");
    }
    if m.archived_at.is_some() {
        bail!("{} is archived already", m.name);
    }
    if let Some(to) = move_to {
        if m.parent_id.is_none() {
            bail!(
                "{} is a milestone: its steps and tasks are archived with it (move_to is for a step's tasks)",
                m.name
            );
        }
        if to.id == m.id || to.project_id != m.project_id || to.archived_at.is_some() {
            bail!("move_to is another live step or milestone of the same project");
        }
    }
    let now = now_ms();
    let mut out = Archived::default();
    let steps: Vec<Milestone> =
        projects::milestones(conn, m.project_id)?.into_iter().filter(|s| s.parent_id == Some(m.id)).collect();
    conn.execute(
        "UPDATE milestones SET archived_at = ?1, archived_reason = ?2, archived_with = NULL, updated_at = ?1 WHERE id = ?3",
        params![now, reason, m.id],
    )?;
    for s in &steps {
        conn.execute(
            "UPDATE milestones SET archived_at = ?1, archived_reason = ?2, archived_with = ?3, updated_at = ?1 WHERE id = ?4",
            params![now, reason, m.id, s.id],
        )?;
        out.steps.push(s.name.clone());
    }
    let ids: Vec<i64> = std::iter::once(m.id).chain(steps.iter().map(|s| s.id)).collect();
    let recs: Vec<Record> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM records WHERE milestone_id IN (SELECT value FROM json_each(?1)) AND state != 'archived' ORDER BY id",
        )?;
        let ids: Vec<i64> = stmt.query_map([serde_json::to_string(&ids)?], |r| r.get(0))?.collect::<Result<_, _>>()?;
        ids.into_iter().map(|id| records::get(conn, id)).collect::<anyhow::Result<_>>()?
    };
    let home = move_to.map(|t| t.id).or(m.parent_id);
    for r in recs {
        let archive = match r.kind {
            Kind::Task => move_to.is_none(),
            // Scoped to the milestone: they go with it.
            Kind::Decision | Kind::Question => m.parent_id.is_none(),
            _ => false,
        };
        if archive {
            archive_record(conn, &r, &format!("with {}: {reason}", m.name), Some(m.id), actor)?;
            out.archived.push(r.short_id());
        } else if m.parent_id.is_some() {
            // A step's other records (and its tasks, with move_to) go to move_to or its milestone.
            records::update(
                conn,
                &r,
                actor,
                Patch {
                    milestone_id: Some(home),
                    note: format!("moved from {}, archived", m.name),
                    quiet: r.kind != Kind::Task,
                    ..Default::default()
                },
            )?;
            out.moved.push(r.short_id());
        }
    }
    if m.parent_id.is_some() {
        conn.execute("UPDATE timings SET milestone_id = ?1 WHERE milestone_id = ?2", params![home, m.id])?;
    }
    let what = if m.parent_id.is_some() { "Step" } else { "Milestone" };
    let mut line = format!("{what} {} archived ({}): {reason}", m.name, m.title);
    if !out.steps.is_empty() {
        line.push_str(&format!("; with its steps {}", out.steps.join(", ")));
    }
    if !out.moved.is_empty() {
        line.push_str(&format!(
            "; moved to {}: {}",
            move_to.map(|t| t.name.as_str()).unwrap_or("its milestone"),
            out.moved.join(", ")
        ));
    }
    if !out.archived.is_empty() {
        line.push_str(&format!("; archived with it: {}", out.archived.join(", ")));
    }
    event(conn, Some(m.project_id), None, "milestone.archived", &line, actor)?;
    Ok(out)
}

/// Restores an archived milestone or step, with what was archived along with it (its steps,
/// tasks, decisions and questions). What was moved elsewhere stays there.
pub fn restore_milestone(conn: &Connection, m: &Milestone, actor: &str) -> anyhow::Result<Vec<String>> {
    if m.archived_at.is_none() {
        bail!("{} isn't archived", m.name);
    }
    if let Some(p) = m.parent_id {
        let parent = projects::get_milestone(conn, p)?;
        if parent.archived_at.is_some() {
            bail!("{} is archived with its milestone {}; restore {}", m.name, parent.name, parent.name);
        }
    }
    let now = now_ms();
    conn.execute(
        "UPDATE milestones SET archived_at = NULL, archived_reason = '', archived_with = NULL, updated_at = ?1
         WHERE id = ?2 OR archived_with = ?2",
        params![now, m.id],
    )?;
    let ids: Vec<i64> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM records WHERE state = 'archived' AND json_extract(data, '$.archived_with') = ?1 ORDER BY id",
        )?;
        stmt.query_map([m.id], |r| r.get(0))?.collect::<Result<_, _>>()?
    };
    let mut back = Vec::new();
    for id in ids {
        let r = records::get(conn, id)?;
        restore_record(conn, &r, actor)?;
        back.push(r.short_id());
    }
    let what = if m.parent_id.is_some() { "Step" } else { "Milestone" };
    let tail = if back.is_empty() { String::new() } else { format!(", with {}", back.join(", ")) };
    event(conn, Some(m.project_id), None, "milestone.restored", &format!("{what} {} restored{tail}", m.name), actor)?;
    Ok(back)
}

/// Sets a task blocked. `by` is a question of the project ("Q-12": the task links to it and comes
/// back when it's answered) or a short note for anything internal ("the UX agent's review").
pub fn block(conn: &Connection, task: &Record, by: &str, actor: &str) -> anyhow::Result<Record> {
    let by = by.trim();
    if by.is_empty() {
        bail!("say what blocks it: a question (Q-12) for anything that needs the owner, or a short note");
    }
    let mut data = Map::new();
    // Where it waits on the board, and where it goes back to (D-307): a task blocked in review
    // stays in In review; any other in To do. A task blocked again keeps where it was first.
    if task.state != "blocked" {
        let from = if task.state == "review" { "review" } else { "todo" };
        data.insert("blocked_from".into(), from.into());
    }
    let question = match records::RecordRef::parse(by) {
        Ok(r) => records::try_find(conn, &r, Some(&task.project))?.filter(|q| q.kind == Kind::Question),
        Err(_) => None,
    };
    let note = match &question {
        Some(q) => {
            if q.project_id != task.project_id {
                bail!("{} belongs to another project", q.ref_id);
            }
            if q.state != "open" {
                bail!("{} is {} already; nothing to wait for", q.ref_id, q.state);
            }
            records::link(conn, q, task, "blocks", actor)?;
            data.insert("blocked_note".into(), Value::Null);
            format!("blocked by {}", q.ref_id)
        }
        None => {
            if by.chars().count() > 200 {
                bail!("keep the note on what blocks it short (200 characters)");
            }
            data.insert("blocked_note".into(), by.into());
            format!("blocked: {by}")
        }
    };
    let (t, _) =
        records::update(conn, task, actor, Patch { state: Some("blocked".into()), data, note, ..Default::default() })?;
    Ok(t)
}

/// The questions that block a task (open ones only).
pub fn blocking_questions(conn: &Connection, task_id: i64) -> anyhow::Result<Vec<(String, String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT r.id FROM links l JOIN records r ON r.id = l.from_id
         WHERE l.to_id = ?1 AND l.relation = 'blocks' AND r.kind = 'question' AND r.state = 'open'",
    )?;
    let ids: Vec<i64> = stmt.query_map([task_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
    ids.into_iter()
        .map(|id| {
            let q = records::get(conn, id)?;
            Ok((q.short_id(), q.title.clone(), q.url()))
        })
        .collect()
}

/// After the owner answered a question: the tasks it blocked go back to todo (unless something
/// else still blocks them), and the agent hears which.
pub fn unblock_after_answer(conn: &Connection, q: &Record, actor: &str) -> anyhow::Result<Vec<String>> {
    unblock_after(conn, q, &format!("{} answered", q.short_id()), actor)
}

/// The same after the agent withdrew a question: there's nothing left to wait for.
pub fn unblock_after_withdraw(conn: &Connection, q: &Record, actor: &str) -> anyhow::Result<Vec<String>> {
    unblock_after(conn, q, &format!("{} withdrawn", q.short_id()), actor)
}

/// Where a blocked task waits and goes back to once nothing blocks it: In review if it was in
/// review when it was blocked, else To do (D-307). Tasks blocked before that was kept go to To do.
pub fn unblocked_state(task: &Record) -> &'static str {
    if task.str("blocked_from") == "review" { "review" } else { "todo" }
}

/// Unblocks the tasks a question blocked (answered, withdrawn or archived), unless something else
/// still does.
fn unblock_after(conn: &Connection, q: &Record, why: &str, actor: &str) -> anyhow::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT l.to_id FROM links l JOIN records r ON r.id = l.to_id
         WHERE l.from_id = ?1 AND l.relation = 'blocks' AND r.kind = 'task' AND r.state = 'blocked'",
    )?;
    let ids: Vec<i64> = stmt.query_map([q.id], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let mut freed = Vec::new();
    for id in ids {
        let t = records::get(conn, id)?;
        if !blocking_questions(conn, t.id)?.is_empty() || !t.str("blocked_note").is_empty() {
            continue;
        }
        let mut data = Map::new();
        data.insert("blocked_from".into(), Value::Null);
        records::update(
            conn,
            &t,
            actor,
            Patch {
                state: Some(unblocked_state(&t).into()),
                data,
                note: format!("unblocked: {why}"),
                quiet: true,
                ..Default::default()
            },
        )?;
        freed.push(t.short_id());
    }
    if !freed.is_empty() {
        event(
            conn,
            Some(q.project_id),
            Some(q.id),
            "task.unblocked",
            &format!("{why}: {} unblocked", freed.join(", ")),
            actor,
        )?;
    }
    Ok(freed)
}

/// How many open PRs may wait for the owner before `where` says so: a step or two (D-557). With a
/// PR per task, Imaginarium had 107 open and nothing merged for 8 days.
const WAITING_PRS: usize = 2;

/// The open PRs that carry out a step's tasks (linked by their branch or `update_pr`), by number.
fn step_prs(conn: &Connection, step_id: i64) -> anyhow::Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT p.number FROM links l JOIN records p ON p.id = l.from_id JOIN records t ON t.id = l.to_id
         WHERE l.relation = 'implements' AND p.kind = 'pr' AND p.state = 'open'
           AND t.kind = 'task' AND t.milestone_id = ?1 AND t.state != 'archived'
         ORDER BY p.number",
    )?;
    let numbers = stmt.query_map([step_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
    Ok(numbers)
}

/// Where the agent is, for hello: each step that's under way, with the tasks in doing, the next
/// one, what's blocked by what and the step's open PRs; and, when more than a step or two of PRs
/// wait for the owner, a line saying so.
pub fn where_json(conn: &Connection, project_id: i64) -> anyhow::Result<Value> {
    let ms = projects::milestones(conn, project_id)?;
    let mut tasks =
        records::query(conn, &Query { project_id: Some(project_id), kinds: vec![Kind::Task], ..Default::default() })?;
    sort_by_position(&mut tasks);
    let mut out = Vec::new();
    for m in ms.iter().filter(|m| m.state == "active") {
        // A milestone with steps is shown through its steps; once they're all concluded, as itself,
        // with what comes next.
        let steps: Vec<&Milestone> = ms.iter().filter(|s| s.parent_id == Some(m.id)).collect();
        if m.parent_id.is_none() && !steps.is_empty() {
            if steps.iter().all(|s| s.state == "closed") {
                out.push(json!({"milestone": m.name, "title": m.title, "doing": [], "next": null, "blocked": [],
                    "hint": "every step is concluded: add the next step, or plan its release and tag (add_release)"}));
            }
            continue;
        }
        let mine: Vec<&Record> = tasks.iter().filter(|t| t.milestone_id == Some(m.id)).collect();
        let doing: Vec<Value> =
            mine.iter().filter(|t| t.state == "doing").map(|t| json!({"id": t.short_id(), "title": t.title})).collect();
        let next = mine
            .iter()
            .find(|t| t.state == "todo")
            .map(|t| json!({"id": t.short_id(), "title": t.title, "estimate": t.data.get("estimate")}));
        let mut blocked = Vec::new();
        for t in mine.iter().filter(|t| t.state == "blocked") {
            let qs = blocking_questions(conn, t.id)?;
            let by = if qs.is_empty() {
                t.str("blocked_note").to_owned()
            } else {
                qs.iter().map(|q| q.0.clone()).collect::<Vec<_>>().join(", ")
            };
            blocked.push(json!({"id": t.short_id(), "title": t.title, "by": by}));
        }
        let open = mine.iter().filter(|t| OPEN.contains(&t.state.as_str())).count();
        let parent = m.parent_id.and_then(|p| ms.iter().find(|x| x.id == p)).map(|p| p.name.clone());
        let mut v = json!({"step": m.name, "title": m.title, "doing": doing, "next": next, "blocked": blocked});
        if let Some(p) = parent {
            v["milestone"] = p.into();
        }
        let prs = step_prs(conn, m.id)?;
        let mut hints = Vec::new();
        if !prs.is_empty() {
            v["prs"] = prs.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().into();
        }
        if prs.len() > 1 {
            hints.push(format!(
                "this step's tasks are in {} open PRs: a step is one PR (one per theme in a big step), each task a commit in it",
                prs.len()
            ));
        }
        if open == 0 && !mine.is_empty() {
            hints.push("every task is done or in review: conclude_step when you're through".to_owned());
        }
        if !hints.is_empty() {
            v["hint"] = hints.join("; ").into();
        }
        out.push(v);
    }
    // Drafts aren't waiting for the owner: they aren't ready.
    let waiting: Vec<i64> = crate::prs::merge_order(conn, project_id)?
        .into_iter()
        .filter(|o| !o.record.data.get("draft").and_then(Value::as_bool).unwrap_or(false))
        .map(|o| o.record.number)
        .collect();
    if waiting.len() > WAITING_PRS {
        out.push(json!({"prs_waiting": waiting.len(), "hint": format!(
            "{} PRs wait for the owner, #{} first: keep it to a step or two (a PR per step, each task a commit in it), \
             and tell them what to try and merge before you stack more",
            waiting.len(),
            waiting[0]
        )}));
    }
    Ok(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates() {
        assert_eq!(parse_minutes("2 h"), Some(120));
        assert_eq!(parse_minutes("40 min"), Some(40));
        assert_eq!(parse_minutes("1 h 30 min"), Some(90));
        assert_eq!(parse_minutes("1.5h"), Some(90));
        assert_eq!(parse_minutes("90m"), Some(90));
        assert_eq!(parse_minutes("1h30"), None);
        assert_eq!(parse_minutes("soon"), None);
        assert_eq!(parse_minutes(""), None);
        assert_eq!(parse_minutes("0 h"), None);
    }
    use crate::db::Db;
    use crate::records::NewRecord;

    #[test]
    fn steps_start_block_unblock_and_conclude() {
        let db = Db::open_memory();
        db.call_blocking(|c| {
            let p = projects::create(c, "lumen", "Lumen", "owner")?;
            let m = projects::add_milestone(
                c,
                p.id,
                &projects::NewMilestone { name: "M3", title: "Albums", description: "", parent: None, before: None },
                "lumen",
            )?;
            let s1 = projects::add_milestone(
                c,
                p.id,
                &projects::NewMilestone {
                    name: "S1",
                    title: "Model",
                    description: "",
                    parent: Some(m.id),
                    before: None,
                },
                "lumen",
            )?;
            let s2 = projects::add_milestone(
                c,
                p.id,
                &projects::NewMilestone {
                    name: "S2",
                    title: "Sidebar",
                    description: "",
                    parent: Some(m.id),
                    before: None,
                },
                "lumen",
            )?;
            let task = |title: &str, mid: i64| {
                records::create(
                    c,
                    p.id,
                    "lumen",
                    NewRecord {
                        kind: Some(Kind::Task),
                        title: title.into(),
                        milestone_id: Some(mid),
                        ..Default::default()
                    },
                )
            };
            let t1 = task("Albums table", s1.id)?;
            let t2 = task("Smart albums", s1.id)?;
            // Doing starts the step and its milestone.
            let (t1, _) =
                records::update(c, &t1, "lumen", Patch { state: Some("doing".into()), ..Default::default() })?;
            assert_eq!(task_started(c, &t1, "lumen")?, vec!["S1".to_owned(), "M3".to_owned()]);
            assert_eq!(projects::get_milestone(c, s1.id)?.state, "active");
            // A question blocks t2; answering unblocks it.
            let q = records::create(
                c,
                p.id,
                "lumen",
                NewRecord { kind: Some(Kind::Question), title: "List or grid?".into(), ..Default::default() },
            )?;
            let t2 = block(c, &t2, "Q-1", "lumen")?;
            assert_eq!(t2.state, "blocked");
            assert_eq!(blocking_questions(c, t2.id)?.len(), 1);
            let w = where_json(c, p.id)?;
            assert_eq!(w[0]["step"], "S1");
            assert_eq!(w[0]["blocked"][0]["by"], "Q-1");
            let q = records::answer_question(c, &q, None, "a list", "owner")?;
            assert_eq!(records::get(c, t2.id)?.state, "todo");
            assert!(blocking_questions(c, t2.id)?.is_empty());
            let _ = q;
            // A note blocks without a question; it needs a reason.
            assert!(block(c, &records::get(c, t2.id)?, " ", "lumen").is_err());
            let t2 = block(c, &records::get(c, t2.id)?, "the UX agent's review", "lumen")?;
            assert_eq!(t2.str("blocked_note"), "the UX agent's review");
            // Concluding needs the open tasks dealt with.
            let s1 = projects::get_milestone(c, s1.id)?;
            assert!(conclude(c, &s1, "Albums are in.", None, "lumen").is_err());
            assert!(conclude(c, &s1, " ", None, "lumen").is_err());
            let done = conclude(c, &s1, "Albums are in.\nT-12 turned up.", Some(&s2), "lumen")?;
            assert_eq!(done.step.state, "closed");
            assert_eq!(done.moved.len(), 2);
            assert_eq!(records::get(c, t1.id)?.milestone_id, Some(s2.id));
            assert!(conclude(c, &done.step, "again", None, "lumen").is_err());
            Ok(())
        })
        .unwrap();
    }

    /// One PR per step (D-557): `where` names a step's open PRs, says so when its tasks are spread
    /// over several, and says when more than a step or two of PRs wait for the owner.
    #[test]
    fn where_names_a_steps_prs_and_a_deep_stack() {
        use crate::github::fake::pr;
        use crate::prs::sync;
        let db = Db::open_memory();
        db.call_blocking(|c| {
            let p = projects::create(c, "lumen", "Lumen", "owner")?;
            let m = projects::add_milestone(
                c,
                p.id,
                &projects::NewMilestone { name: "M3", title: "Albums", description: "", parent: None, before: None },
                "lumen",
            )?;
            let s1 = projects::add_milestone(
                c,
                p.id,
                &projects::NewMilestone {
                    name: "S1",
                    title: "Model",
                    description: "",
                    parent: Some(m.id),
                    before: None,
                },
                "lumen",
            )?;
            let task = |title: &str, branch: &str| {
                let mut data = Map::new();
                data.insert("branch".into(), branch.into());
                records::create(
                    c,
                    p.id,
                    "lumen",
                    NewRecord {
                        kind: Some(Kind::Task),
                        title: title.into(),
                        milestone_id: Some(s1.id),
                        data,
                        ..Default::default()
                    },
                )
            };
            let t1 = task("Albums table", "albums")?;
            task("Smart albums", "smart-albums")?;
            let (t1, _) =
                records::update(c, &t1, "lumen", Patch { state: Some("doing".into()), ..Default::default() })?;
            task_started(c, &t1, "lumen")?;
            let step = |w: &Value| w.as_array().unwrap().iter().find(|e| e["step"] == "S1").cloned().unwrap();

            // The step's one PR is named, without a hint.
            sync(c, &p, "o/r", &pr(10, "main", "albums"), "poller")?;
            let w = where_json(c, p.id)?;
            assert_eq!(step(&w)["prs"], json!(["#10"]));
            assert!(step(&w).get("hint").is_none());

            // A PR per task: the step says it's one PR.
            sync(c, &p, "o/r", &pr(11, "albums", "smart-albums"), "poller")?;
            let w = where_json(c, p.id)?;
            assert_eq!(step(&w)["prs"], json!(["#10", "#11"]));
            assert!(step(&w)["hint"].as_str().unwrap().contains("in 2 open PRs: a step is one PR"));
            assert_eq!(w.as_array().unwrap().len(), 1, "two waiting PRs are a step or two");

            // A third ready PR is one too many; a draft isn't waiting for the owner.
            sync(c, &p, "o/r", &pr(12, "smart-albums", "covers"), "poller")?;
            let mut draft = pr(13, "covers", "faces");
            draft.draft = true;
            sync(c, &p, "o/r", &draft, "poller")?;
            let w = where_json(c, p.id)?;
            let deep = w.as_array().unwrap().iter().find(|e| e.get("prs_waiting").is_some()).cloned().unwrap();
            assert_eq!(deep["prs_waiting"], 3);
            assert!(deep["hint"].as_str().unwrap().starts_with("3 PRs wait for the owner, #10 first"));

            // Merged PRs leave the step and the count.
            let mut merged = pr(10, "main", "albums");
            merged.state = "merged".into();
            sync(c, &p, "o/r", &merged, "poller")?;
            let w = where_json(c, p.id)?;
            assert_eq!(step(&w)["prs"], json!(["#11"]));
            assert!(step(&w).get("hint").is_none());
            assert!(w.as_array().unwrap().iter().all(|e| e.get("prs_waiting").is_none()));
            Ok(())
        })
        .unwrap();
    }
}
