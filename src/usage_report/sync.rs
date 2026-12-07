//! The rusqlite versions of usage_report's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use crate::plan::{FIVE_HOURS, Past, WEEK};
use crate::usage::{self, Tokens};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde_json::{Value, json};

use super::*;

pub fn plan(c: &Connection, now: i64) -> anyhow::Result<Value> {
    let Some(s) = crate::plan::sync::latest(c)? else {
        return Ok(
            json!({"note": "no status line has sent the plan's usage yet; `flow project setup` in a project's folder sets it up"}),
        );
    };
    let mut out = serde_json::Map::new();
    for (key, pct, reset, len, five) in
        [("five_hour", s.five_pct, s.five_reset, FIVE_HOURS, true), ("week", s.week_pct, s.week_reset, WEEK, false)]
    {
        let (Some(pct), Some(reset)) = (pct, reset) else { continue };
        if reset <= now {
            out.insert(
                key.into(),
                json!({"used": 0, "reset_at": rfc3339(reset), "note": "reset; no session has reported since"}),
            );
            continue;
        }
        // The week's % is its pace's (the highest sample), as on the Usage page (04-2).
        let pace = if five { None } else { crate::plan::sync::week_pace(c, now)? };
        let pct = pace.as_ref().map_or(pct, |p| p.used);
        let so_far = sum(&usage::sync::per_project(c, reset - len, now)?, None);
        let mut past = Vec::new();
        for p in crate::plan::sync::past(c, five, now, if five { 12 } else { 6 })? {
            past.push((p, sum(&usage::sync::per_project(c, p.start, p.end)?, None)));
        }
        let mut w = json!({
            "used": pct,
            "resets_at": rfc3339(reset),
            "resets_in_min": (reset - now) / 60_000,
            "so_far": tokens_json(&so_far),
        });
        if let Some((usd, tok, basis)) = estimate(&past, &so_far, pct, five) {
            w["full_usd"] = json!(usd.round());
            w["full_new_tokens"] = json!(tok.round() as i64);
            w["estimate_from"] = json!(basis);
            w["left_usd"] = json!(((100.0 - pct).max(0.0) / 100.0 * usd).round());
        }
        if let Some(p) = pace {
            w["pace"] = pace_json(&p);
        }
        out.insert(key.into(), w);
    }
    out.insert("seen".into(), json!(crate::util::ago(s.at, now)));
    out.insert(
        "note".into(),
        json!("The plan is the owner's account: all projects and Claude on their other devices share it. Estimates come from what AgentFlow counts."),
    );
    Ok(Value::Object(out))
}

/// The report: the plan, then `projects` (one, or every project with tokens when `project` is None).
pub fn report(c: &Connection, project: Option<i64>, now: i64, tz: &crate::tz::Tz) -> anyhow::Result<Value> {
    let days = tz.days(now, 7);
    let (today, week_from, end) = (days[6], days[0], days[7]);
    let five_from =
        crate::plan::sync::latest(c)?.and_then(|s| s.five_reset).filter(|r| *r > now).map(|r| r - FIVE_HOURS);
    let today_rows = usage::sync::per_project(c, today, end)?;
    let week_rows = usage::sync::per_project(c, week_from, end)?;
    let window_rows = match five_from {
        Some(f) => usage::sync::per_project(c, f, now)?,
        None => Vec::new(),
    };
    let tasks = usage::sync::per_task(c, week_from, end)?;
    let projects = crate::projects::sync::list(c)?;
    let mut ids: Vec<i64> = match project {
        Some(p) => vec![p],
        None => week_rows.iter().filter_map(|(p, _, _)| *p).collect(),
    };
    ids.sort();
    ids.dedup();
    let mut out = Vec::new();
    for id in ids {
        let Some(p) = projects.iter().find(|p| p.id == id) else { continue };
        let mut mine: Vec<(Option<i64>, Tokens)> =
            tasks.iter().filter(|t| t.project_id == Some(id)).map(|t| (t.task_id, t.total())).collect();
        mine.sort_by_key(|(_, t)| std::cmp::Reverse(t.cost_micro));
        let mut top = Vec::new();
        for (task, t) in mine.iter().take(10) {
            let (tid, title) = match task {
                Some(tid) => {
                    let r = crate::records::sync::get(c, *tid)?;
                    (r.short_id(), r.title)
                }
                None => (String::new(), "not in a task".to_owned()),
            };
            top.push(json!({"id": tid, "title": title, "usd": (t.usd() * 100.0).round() / 100.0, "new_tokens": t.new_tokens()}));
        }
        let mut v = json!({
            "project": p.slug,
            "today": tokens_json(&sum(&today_rows, Some(id))),
            "last_7_days": tokens_json(&sum(&week_rows, Some(id))),
            "tasks_7_days": top,
        });
        if five_from.is_some() {
            v["this_5_hours"] = tokens_json(&sum(&window_rows, Some(id)));
        }
        out.push(v);
    }
    Ok(json!({
        "plan": plan(c, now)?,
        "projects": out,
        "all_projects_7_days": tokens_json(&sum(&week_rows, None)),
        "prices": "USD at Anthropic's API prices: input, output, cache reads and cache writes (5 min or 1 h) each at the model's price, fast mode doubled",
    }))
}
