//! The records' database functions on rusqlite, as they were before sqlx (M25.2): for code that
//! hasn't moved to sqlx yet, which calls them inside `Db::call`. They go once nothing calls them.

use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Map, Value, json};

use super::*;
use crate::util::now_ms;

pub fn record_from_row(r: &Row) -> rusqlite::Result<Record> {
    let kind: String = r.get(3)?;
    let kind = Kind::parse(&kind)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, e.into()))?;
    let project: String = r.get(1)?;
    let number: i64 = r.get(4)?;
    let tags: String = r.get(11)?;
    Ok(Record {
        id: r.get(0)?,
        ref_id: format!("{project}/{}-{number}", kind.prefix()),
        project,
        project_id: r.get(2)?,
        kind,
        number,
        title: r.get(5)?,
        body: r.get(6)?,
        state: r.get(7)?,
        milestone: r.get(8)?,
        milestone_id: r.get(9)?,
        position: r.get(10)?,
        tags: tags.split(',').filter(|t| !t.is_empty()).map(str::to_owned).collect(),
        data: serde_json::from_str(&r.get::<_, String>(12)?).unwrap_or(json!({})),
        author: r.get(13)?,
        created_at: r.get(14)?,
        updated_at: r.get(15)?,
    })
}

pub fn get(conn: &Connection, id: i64) -> anyhow::Result<Record> {
    Ok(conn.query_row(&format!("{RECORD_SELECT} WHERE r.id = ?1"), [id], record_from_row)?)
}

/// Looks up `vinculum/Q-12` (or `Q-12` in `default_project`).
pub fn find(conn: &Connection, r: &RecordRef, default_project: Option<&str>) -> anyhow::Result<Record> {
    let project = r.project.as_deref().or(default_project).context("say which project, e.g. vinculum/Q-12")?;
    try_find(conn, r, default_project)?.with_context(|| format!("no record {project}/{}-{}", r.kind.prefix(), r.number))
}

/// Like `find`, but "no such record" is `None` and only real failures are errors.
pub fn try_find(conn: &Connection, r: &RecordRef, default_project: Option<&str>) -> anyhow::Result<Option<Record>> {
    let project = r.project.as_deref().or(default_project).context("say which project, e.g. vinculum/Q-12")?;
    Ok(conn
        .query_row(
            &format!("{RECORD_SELECT} WHERE p.slug = ?1 AND r.kind = ?2 AND r.number = ?3"),
            params![project, r.kind.as_str(), r.number],
            record_from_row,
        )
        .optional()?)
}

pub fn find_str(conn: &Connection, id: &str, default_project: Option<&str>) -> anyhow::Result<Record> {
    find(conn, &RecordRef::parse(id)?, default_project)
}

/// The records with these ids (project, kind, number) in one query, in the order asked; ids of
/// records that don't exist are left out. For the ids a page mentions (crate::markdown).
pub fn find_many(conn: &Connection, ids: &[(String, Kind, i64)]) -> anyhow::Result<Vec<Record>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let values: Vec<String> =
        (0..ids.len()).map(|i| format!("(?{}, ?{}, ?{})", 3 * i + 1, 3 * i + 2, 3 * i + 3)).collect();
    let sql = format!(
        "WITH want(slug, kind, number) AS (VALUES {}) {RECORD_SELECT}
         JOIN want w ON w.slug = p.slug AND w.kind = r.kind AND w.number = r.number",
        values.join(", ")
    );
    let params = ids.iter().flat_map(|(project, kind, number)| {
        [
            rusqlite::types::Value::Text(project.clone()),
            rusqlite::types::Value::Text(kind.as_str().to_owned()),
            rusqlite::types::Value::Integer(*number),
        ]
    });
    let mut stmt = conn.prepare(&sql)?;
    let mut found: Vec<Record> =
        stmt.query_map(rusqlite::params_from_iter(params), record_from_row)?.collect::<Result<_, _>>()?;
    found.sort_by_key(|r| ids.iter().position(|(p, k, n)| *p == r.project && *k == r.kind && *n == r.number));
    Ok(found)
}

/// Creates a record with revision 1 and an event. The caller decides who may.
pub fn create(conn: &Connection, project_id: i64, author: &str, new: NewRecord) -> anyhow::Result<Record> {
    if !conn.is_autocommit() {
        return create_in(conn, project_id, author, new);
    }
    // Outside a transaction the next number and the insert would be two statements, and two
    // records made at once in one project (an agent's screenshot and its subagent's) took the
    // same number: the second failed on UNIQUE. One transaction, holding the write lock.
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let record = create_in(&tx, project_id, author, new)?;
    tx.commit()?;
    Ok(record)
}

pub fn create_in(conn: &Connection, project_id: i64, author: &str, new: NewRecord) -> anyhow::Result<Record> {
    // Agents paste logs and commands; tokens in them are never stored.
    let mut new = new;
    new.title = crate::activity::redact(&new.title);
    new.body = crate::activity::redact(&new.body);
    new.data.values_mut().for_each(crate::activity::redact_value);
    let kind = new.kind.context("record kind missing")?;
    let title = new.title.trim();
    if title.is_empty() {
        bail!("a {kind} needs a title");
    }
    if title.chars().count() > 300 {
        bail!("keep the title under 300 characters; put the rest in the body");
    }
    let state = new.state.unwrap_or_else(|| kind.states()[0].to_owned());
    kind.check_state(&state)?;
    let now = new.created_at.unwrap_or_else(now_ms);
    let number: i64 = match new.number {
        Some(n) => n,
        None => conn.query_row(
            "SELECT coalesce(max(number), 0) + 1 FROM records WHERE project_id = ?1 AND kind = ?2",
            params![project_id, kind.as_str()],
            |r| r.get(0),
        )?,
    };
    let position: Option<f64> = match kind {
        Kind::Task => Some(number as f64),
        _ => None,
    };
    conn.execute(
        "INSERT INTO records (project_id, kind, number, title, body, state, milestone_id, position, tags, data, author, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
        params![
            project_id,
            kind.as_str(),
            number,
            title,
            new.body.trim(),
            state,
            new.milestone_id,
            position,
            normalize_tags(&new.tags),
            Value::Object(new.data.clone()).to_string(),
            author,
            now
        ],
    )?;
    let id = conn.last_insert_rowid();
    let mut snapshot = new.data;
    snapshot.insert("title".into(), title.into());
    snapshot.insert("state".into(), state.clone().into());
    if !new.body.trim().is_empty() {
        snapshot.insert("body".into(), new.body.trim().into());
    }
    conn.execute(
        "INSERT INTO revisions (record_id, rev, at, author, changes, note) VALUES (?1, 1, ?2, ?3, ?4, 'created')",
        params![id, now, author, Value::Object(snapshot).to_string()],
    )?;
    let record = get(conn, id)?;
    event(
        conn,
        Some(project_id),
        Some(id),
        &format!("{kind}.created"),
        &format!("{} {}: {}", kind.label(), display_id(&record), title),
        author,
    )?;
    Ok(record)
}

/// Applies a patch, appends a revision with what changed, and records an event. Returns the
/// record and whether anything changed.
///
/// `record` says which record; the patch is applied to the row as it is now, read again inside
/// the write. The caller's copy may be older than another writer's change (the poller's list
/// while it asked GitHub, a draft's plan made before a git import): writing its columns back
/// undid that change. Only what the patch names is written, and `data` is merged key by key.
pub fn update(conn: &Connection, record: &Record, author: &str, patch: Patch) -> anyhow::Result<(Record, bool)> {
    // The read, the update and the revision's number are one unit: two updates of one record at
    // once took the same `rev`, and the second failed after its change was stored.
    crate::db::atomic(conn, |conn| update_in(conn, record.id, author, patch))
}

pub fn update_in(conn: &Connection, id: i64, author: &str, patch: Patch) -> anyhow::Result<(Record, bool)> {
    let record = &get(conn, id)?;
    let mut patch = patch;
    patch.title = patch.title.map(|t| crate::activity::redact(&t));
    patch.body = patch.body.map(|b| crate::activity::redact(&b));
    patch.note = crate::activity::redact(&patch.note);
    patch.data.values_mut().for_each(crate::activity::redact_value);
    let mut changes = Map::new();
    let mut title = record.title.clone();
    let mut body = record.body.clone();
    let mut state = record.state.clone();
    let mut milestone_id = record.milestone_id;
    let mut position = record.position;
    let mut tags = normalize_tags(&record.tags);
    let mut data = record.data.as_object().cloned().unwrap_or_default();

    if let Some(t) = patch.title.map(|t| t.trim().to_owned())
        && t != title
    {
        if t.is_empty() {
            bail!("the title can't be empty");
        }
        changes.insert("title".into(), t.clone().into());
        title = t;
    }
    if let Some(b) = patch.body.map(|b| b.trim().to_owned())
        && b != body
    {
        changes.insert("body".into(), b.clone().into());
        body = b;
    }
    if let Some(s) = patch.state
        && s != state
    {
        record.kind.check_state(&s)?;
        changes.insert("state".into(), s.clone().into());
        state = s;
    }
    if let Some(m) = patch.milestone_id
        && m != milestone_id
    {
        let name = match m {
            Some(id) => conn.query_row("SELECT name FROM milestones WHERE id = ?1", [id], |r| r.get::<_, String>(0))?,
            None => String::new(),
        };
        changes.insert("milestone".into(), name.into());
        milestone_id = m;
    }
    if let Some(p) = patch.position
        && Some(p) != position
    {
        changes.insert("position".into(), p.into());
        position = Some(p);
    }
    if let Some(t) = patch.tags {
        let t = normalize_tags(&t);
        if t != tags {
            changes.insert("tags".into(), t.trim_matches(',').into());
            tags = t;
        }
    }
    for (k, v) in patch.data {
        if data.get(&k) != Some(&v) && !(v.is_null() && !data.contains_key(&k)) {
            changes.insert(k.clone(), v.clone());
            if v.is_null() {
                data.remove(&k);
            } else {
                data.insert(k, v);
            }
        }
    }
    if changes.is_empty() && patch.note.trim().is_empty() {
        return Ok((record.clone(), false));
    }
    let now = now_ms();
    conn.execute(
        "UPDATE records SET title = ?1, body = ?2, state = ?3, milestone_id = ?4, position = ?5, tags = ?6, data = ?7, updated_at = ?8
         WHERE id = ?9",
        params![title, body, state, milestone_id, position, tags, Value::Object(data).to_string(), now, record.id],
    )?;
    let rev: i64 =
        conn.query_row("SELECT coalesce(max(rev), 0) + 1 FROM revisions WHERE record_id = ?1", [record.id], |r| {
            r.get(0)
        })?;
    conn.execute(
        "INSERT INTO revisions (record_id, rev, at, author, changes, note) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![record.id, rev, now, author, Value::Object(changes.clone()).to_string(), patch.note.trim()],
    )?;
    if patch.quiet {
        return Ok((get(conn, record.id)?, true));
    }
    let what = describe_changes(&changes, &patch.note);
    event(
        conn,
        Some(record.project_id),
        Some(record.id),
        &format!("{}.updated", record.kind),
        &format!("{} {}: {what}", record.kind.label(), display_id(record)),
        author,
    )?;
    Ok((get(conn, record.id)?, true))
}

pub fn revisions(conn: &Connection, record_id: i64) -> anyhow::Result<Vec<Revision>> {
    let mut stmt =
        conn.prepare("SELECT rev, at, author, changes, note FROM revisions WHERE record_id = ?1 ORDER BY rev DESC")?;
    let rows = stmt.query_map([record_id], |r| {
        Ok(Revision {
            rev: r.get(0)?,
            at: r.get(1)?,
            author: r.get(2)?,
            changes: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or(Value::Null),
            note: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The owner answers a question: a numbered option, their own words, or both. The words are
/// stored exactly as typed. No decision (record_decision with answers makes its own).
pub fn answer_question(
    conn: &Connection,
    q: &Record,
    option: Option<u32>,
    words: &str,
    author: &str,
) -> anyhow::Result<Record> {
    Ok(answer(conn, q, option, words, author, None)?.0)
}

/// The owner answers, and the answer becomes a decision in the question's scope (the owner,
/// 2026-11-12: "Once that question is answered, it automatically is converted into a decision
/// inside that scope"). `title` is the decision in one statement; made from the question and the
/// answer when None. The answer's event tells the agent to check older decisions: what the answer
/// means for them is its call.
pub fn answer_and_decide(
    conn: &Connection,
    q: &Record,
    option: Option<u32>,
    words: &str,
    author: &str,
    title: Option<&str>,
    source: &str,
) -> anyhow::Result<(Record, Record)> {
    let (q, d) = answer(conn, q, option, words, author, Some((title, source)))?;
    Ok((q, d.context("no decision")?))
}

pub fn answer(
    conn: &Connection,
    q: &Record,
    option: Option<u32>,
    words: &str,
    author: &str,
    decide: Option<(Option<&str>, &str)>,
) -> anyhow::Result<(Record, Option<Record>)> {
    if q.kind != Kind::Question {
        bail!("{} isn't a question", q.ref_id);
    }
    if q.state != "open" {
        bail!("{} is already {}.", q.ref_id, q.state);
    }
    let options = q.data.get("options").and_then(Value::as_array).cloned().unwrap_or_default();
    let chosen = match option {
        Some(n) if n == 0 || n as usize > options.len() => bail!("There's no option {n}."),
        Some(n) => Some((n, options[n as usize - 1].get("title").and_then(Value::as_str).unwrap_or("").to_owned())),
        None => None,
    };
    if chosen.is_none() && words.trim().is_empty() {
        bail!("Pick an option or write an answer.");
    }
    let mut data = Map::new();
    data.insert("answer".into(), words.to_owned().into());
    data.insert("answered_at".into(), now_ms().into());
    if let Some((n, title)) = &chosen {
        data.insert("answer_option".into(), (*n).into());
        data.insert("answer_option_title".into(), title.clone().into());
    }
    let (q, _) = update(
        conn,
        q,
        author,
        Patch {
            state: Some("answered".into()),
            data,
            note: "answered by the owner".into(),
            quiet: true,
            ..Default::default()
        },
    )?;
    let what = match (&chosen, words.trim()) {
        (Some((n, t)), "") => format!("{n}: {t}"),
        (Some((n, t)), w) => format!("{n}: {t}. \"{w}\""),
        (None, w) => format!("\"{w}\""),
    };
    // A question the agent went ahead on: confirmed, or changed (and to what).
    let going_ahead = q.data.get("going_ahead").and_then(Value::as_bool).unwrap_or(false);
    let default = q.data.get("recommended").and_then(Value::as_u64).map(|n| n as usize);
    let default_title = default
        .and_then(|n| {
            q.data.get("options")?.as_array()?.get(n.checked_sub(1)?)?.get("title")?.as_str().map(str::to_owned)
        })
        .unwrap_or_default();
    let (kind, summary) = match (going_ahead, &chosen, words.trim()) {
        (true, Some((n, _)), "") if Some(*n as usize) == default => {
            ("question.confirmed", format!("Owner confirmed {}: keep {what}", q.short_id()))
        }
        (true, Some((n, _)), _) if Some(*n as usize) == default => {
            ("question.confirmed", format!("Owner confirmed {} with a note: {what}", q.short_id()))
        }
        (true, _, _) => (
            "question.changed",
            format!(
                "Owner changed {}: {what} (not the default you went ahead with, {}: {default_title}); switch to it",
                q.short_id(),
                default.unwrap_or(0)
            ),
        ),
        _ => ("question.answered", format!("Owner answered {}: {what}", q.short_id())),
    };
    let (summary, d) = match decide {
        None => (summary, None),
        Some((title, source)) => {
            let d = decision_from_answer(conn, &q, title, source, author)?;
            let scope = crate::projects::sync::scope_name(conn, d.milestone_id);
            (
                format!(
                    "{summary} → {} recorded ({scope}); check whether it changes an earlier decision \
                     (update_decision: edit, archive, scope or replaced_by)",
                    d.short_id()
                ),
                Some(d),
            )
        }
    };
    event(conn, Some(q.project_id), Some(q.id), kind, &summary, author)?;
    // The tasks it blocked go back to todo (the owner, 2026-11-12).
    crate::steps::sync::unblock_after_answer(conn, &q, author)?;
    Ok((q, d))
}

/// The decision an answer makes, in the question's scope: the owner's words are their answer,
/// the title says what was chosen (or `title` when given).
pub fn decision_from_answer(
    conn: &Connection,
    q: &Record,
    title: Option<&str>,
    source: &str,
    author: &str,
) -> anyhow::Result<Record> {
    let option = q.str("answer_option_title").to_owned();
    let words = q.str("answer").trim().to_owned();
    let owner_words = match (option.is_empty(), words.is_empty()) {
        (false, true) => option.clone(),
        (false, false) => format!("{option}. {words}"),
        _ => words.clone(),
    };
    let title = match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => t.to_owned(),
        None => {
            // Cut to fit the 300 characters a title may have: a long question (or option) must
            // never cost the owner their answer. Their words are kept whole in owner_words.
            let what = crate::activity::clip(if option.is_empty() { &words } else { &option }, 120);
            let room = 300 - 2 - what.chars().count();
            format!("{}: {what}", crate::activity::clip(q.title.trim().trim_end_matches('?'), room - 1))
        }
    };
    let mut data = Map::new();
    data.insert("owner_words".into(), owner_words.into());
    data.insert("said_at".into(), q.data.get("answered_at").cloned().unwrap_or_else(|| now_ms().into()));
    data.insert("source".into(), source.into());
    let d = create(
        conn,
        q.project_id,
        author,
        NewRecord {
            kind: Some(Kind::Decision),
            title,
            body: format!("The answer to {}.", q.short_id()),
            milestone_id: q.milestone_id,
            data,
            ..Default::default()
        },
    )?;
    link(conn, &d, q, "answers", author)?;
    Ok(d)
}

/// Links two records (idempotent). A `supersedes` link marks the older decision or ADR replaced.
pub fn link(conn: &Connection, from: &Record, to: &Record, relation: &str, author: &str) -> anyhow::Result<bool> {
    // The link, its revision and what it does to the target are stored together or not at all.
    crate::db::atomic(conn, |conn| link_in(conn, from, to, relation, author))
}

pub fn link_in(conn: &Connection, from: &Record, to: &Record, relation: &str, author: &str) -> anyhow::Result<bool> {
    check_relation(relation)?;
    if from.id == to.id {
        bail!("a record can't link to itself");
    }
    // These relations say something about (or change) the target, so they stay inside one project;
    // only `relates` and `depends_on` may point at another project's records.
    if from.project_id != to.project_id && !matches!(relation, "relates" | "depends_on") {
        bail!("\"{relation}\" links stay inside one project; {} belongs to {}", to.ref_id, to.project);
    }
    let n = conn.execute(
        "INSERT OR IGNORE INTO links (from_id, to_id, relation, author, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![from.id, to.id, relation, author, now_ms()],
    )?;
    if n == 0 {
        return Ok(false);
    }
    let note = format!("{} {}", relation.replace('_', " "), to.ref_id);
    update(conn, from, author, Patch { note: note.clone(), ..Default::default() })?;
    if relation == "supersedes" && matches!(to.kind, Kind::Decision | Kind::Adr) && to.state != "replaced" {
        update(
            conn,
            to,
            author,
            Patch {
                state: Some("replaced".into()),
                note: format!("replaced by {}", from.ref_id),
                ..Default::default()
            },
        )?;
    }
    Ok(true)
}

pub fn links_of(conn: &Connection, record: &Record) -> anyhow::Result<Vec<LinkView>> {
    let mut out = Vec::new();
    let mut stmt = conn.prepare("SELECT relation, to_id FROM links WHERE from_id = ?1 ORDER BY id")?;
    let rows: Vec<(String, i64)> =
        stmt.query_map([record.id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    for (relation, id) in rows {
        let label = RELATIONS.iter().find(|r| r.0 == relation).map(|r| r.1).unwrap_or("Linked");
        out.push(LinkView { label: label.into(), relation, outgoing: true, other: get(conn, id)?, stale: false });
    }
    let mut stmt = conn.prepare("SELECT relation, from_id FROM links WHERE to_id = ?1 ORDER BY id")?;
    let rows: Vec<(String, i64)> =
        stmt.query_map([record.id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    for (relation, id) in rows {
        let label = RELATIONS.iter().find(|r| r.0 == relation).map(|r| r.2).unwrap_or("Linked");
        let other = get(conn, id)?;
        let stale = relation == "depends_on" && other.updated_at < record.updated_at;
        out.push(LinkView { label: label.into(), relation, outgoing: false, other, stale });
    }
    Ok(out)
}

pub fn query(conn: &Connection, q: &Query) -> anyhow::Result<Vec<Record>> {
    let mut sql = format!("{RECORD_SELECT} WHERE 1 = 1");
    let mut args: Vec<Value> = Vec::new();
    let mut push = |sql: &mut String, cond: &str, v: Value| {
        args.push(v);
        sql.push_str(&cond.replace('?', &format!("?{}", args.len())));
    };
    if let Some(p) = q.project_id {
        push(&mut sql, " AND r.project_id = ?", p.into());
    }
    if !q.kinds.is_empty() {
        let list = q.kinds.iter().map(|k| format!("'{}'", k.as_str())).collect::<Vec<_>>().join(",");
        sql.push_str(&format!(" AND r.kind IN ({list})"));
    }
    if !q.states.is_empty() {
        sql.push_str(" AND r.state IN (");
        for (i, s) in q.states.iter().enumerate() {
            push(&mut sql, if i == 0 { "?" } else { ",?" }, s.clone().into());
        }
        sql.push(')');
    }
    if !q.milestone_ids.is_empty() {
        let list = q.milestone_ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        sql.push_str(&format!(" AND r.milestone_id IN ({list})"));
    }
    if let Some(t) = &q.tag {
        push(&mut sql, " AND r.tags LIKE ?", format!("%,{},%", t.trim().to_lowercase()).into());
    }
    if let Some(t) = q.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        let like = format!("%{}%", t.replace('%', "\\%").replace('_', "\\_"));
        push(&mut sql, " AND (r.title LIKE ? ESCAPE '\\'", like.clone().into());
        push(&mut sql, " OR r.body LIKE ? ESCAPE '\\'", like.clone().into());
        push(&mut sql, " OR r.data LIKE ? ESCAPE '\\')", like.into());
    }
    if let Some(s) = q.since {
        push(&mut sql, " AND r.updated_at >= ?", s.into());
    }
    if !q.include_archived && !q.states.iter().any(|s| s == "archived") {
        sql.push_str(" AND r.state != 'archived'");
    }
    if q.open_scopes {
        sql.push_str(
            " AND (r.kind NOT IN ('decision', 'question') OR r.milestone_id IS NULL OR r.milestone_id IN \
             (SELECT id FROM milestones WHERE state != 'closed' AND archived_at IS NULL))",
        );
        // Replaced decisions too, unless a state was asked for.
        if q.states.is_empty() {
            sql.push_str(" AND NOT (r.kind = 'decision' AND r.state = 'replaced')");
        }
    }
    sql.push_str(" ORDER BY r.updated_at DESC");
    // 0 means everything (AgentFlow's own views); agents ask for a page.
    if q.limit > 0 {
        sql.push_str(&format!(" LIMIT {}", q.limit.min(1000)));
    }
    let params: Vec<rusqlite::types::Value> = args
        .into_iter()
        .map(|v| match v {
            Value::Number(n) => rusqlite::types::Value::Integer(n.as_i64().unwrap_or_default()),
            Value::String(s) => rusqlite::types::Value::Text(s),
            other => rusqlite::types::Value::Text(other.to_string()),
        })
        .collect();
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params), record_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn event(
    conn: &Connection,
    project_id: Option<i64>,
    record_id: Option<i64>,
    kind: &str,
    summary: &str,
    actor: &str,
) -> anyhow::Result<i64> {
    conn.execute(
        "INSERT INTO events (at, project_id, record_id, kind, summary, actor) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![now_ms(), project_id, record_id, kind, summary, actor],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Events in one project after `after_seq` that `actor` didn't cause, oldest first.
pub fn events_by_others(
    conn: &Connection,
    project_id: i64,
    actor: &str,
    after_seq: i64,
    limit: i64,
) -> anyhow::Result<Vec<Event>> {
    let mut stmt = conn.prepare(
        "SELECT e.seq, e.at, p.slug, r.kind, r.number, e.kind, e.summary, e.actor
         FROM events e LEFT JOIN projects p ON p.id = e.project_id LEFT JOIN records r ON r.id = e.record_id
         WHERE e.project_id = ?1 AND e.seq > ?2 AND e.actor != ?3 ORDER BY e.seq LIMIT ?4",
    )?;
    let rows = stmt.query_map(params![project_id, after_seq, actor, limit], event_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The newest events, newest first (the dashboard's activity, a project's history).
pub fn recent_events(conn: &Connection, project_id: Option<i64>, limit: i64) -> anyhow::Result<Vec<Event>> {
    let mut stmt = conn.prepare(
        "SELECT e.seq, e.at, p.slug, r.kind, r.number, e.kind, e.summary, e.actor
         FROM events e LEFT JOIN projects p ON p.id = e.project_id LEFT JOIN records r ON r.id = e.record_id
         WHERE (?1 IS NULL OR e.project_id = ?1) ORDER BY e.seq DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![project_id, limit], event_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The newest events but those of the `skip` kinds and of archived projects, newest first (the
/// Dashboard's activity): left out before the limit, so a burst of them can't crowd out the rest.
pub fn recent_news(conn: &Connection, skip: &[&str], limit: i64) -> anyhow::Result<Vec<Event>> {
    let marks = vec!["?"; skip.len()].join(", ");
    let mut stmt = conn.prepare(&format!(
        "SELECT e.seq, e.at, p.slug, r.kind, r.number, e.kind, e.summary, e.actor
         FROM events e LEFT JOIN projects p ON p.id = e.project_id LEFT JOIN records r ON r.id = e.record_id
         WHERE e.kind NOT IN ({marks}) AND coalesce(p.status, '') != 'archived' ORDER BY e.seq DESC LIMIT {limit}"
    ))?;
    let rows = stmt.query_map(rusqlite::params_from_iter(skip), event_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Events by others since a time, oldest first: to see news again that was already read.
pub fn events_by_others_since(
    conn: &Connection,
    project_id: i64,
    actor: &str,
    since: i64,
    limit: i64,
) -> anyhow::Result<Vec<Event>> {
    let mut stmt = conn.prepare(
        "SELECT e.seq, e.at, p.slug, r.kind, r.number, e.kind, e.summary, e.actor
         FROM events e LEFT JOIN projects p ON p.id = e.project_id LEFT JOIN records r ON r.id = e.record_id
         WHERE e.project_id = ?1 AND e.at >= ?2 AND e.actor != ?3 ORDER BY e.seq LIMIT ?4",
    )?;
    let rows = stmt.query_map(params![project_id, since, actor, limit], event_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn event_from_row(r: &Row) -> rusqlite::Result<Event> {
    let project: Option<String> = r.get(2)?;
    let kind: Option<String> = r.get(3)?;
    let number: Option<i64> = r.get(4)?;
    let record = match (&project, kind.as_deref().and_then(|k| Kind::parse(k).ok()), number) {
        (Some(p), Some(k), Some(n)) => Some(format!("{p}/{}-{n}", k.prefix())),
        _ => None,
    };
    Ok(Event { seq: r.get(0)?, at: r.get(1)?, project, record, kind: r.get(5)?, summary: r.get(6)?, actor: r.get(7)? })
}
