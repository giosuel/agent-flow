//! Typed records: questions, decisions, tasks, ADRs (later PRs, builds, feedback). Each has a
//! stable id like `vinculum/Q-12`; every change appends a revision; links connect records.

use std::collections::HashMap;
use std::fmt;

use anyhow::{Context, bail};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::q;
use crate::sql::{self, Arg, Conn, Q, Row};
use crate::util::now_ms;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Question,
    Decision,
    Task,
    Adr,
    Pr,
    Release,
    Build,
    Feedback,
    Contribution,
    /// A screenshot an agent uploaded (the owner, 2026-11-11): its name is the title, its
    /// description the body, its category and file in the data.
    Screenshot,
    /// Something for the owner to test, with a category the agent picks (the owner, 2026-11-11:
    /// "a log of things that i need to test"). Open ones come along with every release and build.
    Test,
    /// A note: any file or a short text an agent hands in, with a category (the owner, 2026-11-12:
    /// "some generic upload "note" endpoint so agents can submit any kind of files, like morning
    /// reports, estimates, etc."). Known issues are notes that can resurface.
    Note,
}

impl Kind {
    pub const ALL: [Kind; 12] = [
        Kind::Question,
        Kind::Decision,
        Kind::Task,
        Kind::Adr,
        Kind::Pr,
        Kind::Release,
        Kind::Build,
        Kind::Feedback,
        Kind::Contribution,
        Kind::Screenshot,
        Kind::Test,
        Kind::Note,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Question => "question",
            Kind::Decision => "decision",
            Kind::Task => "task",
            Kind::Adr => "adr",
            Kind::Pr => "pr",
            Kind::Release => "release",
            Kind::Build => "build",
            Kind::Feedback => "feedback",
            Kind::Contribution => "contribution",
            Kind::Screenshot => "screenshot",
            Kind::Test => "test",
            Kind::Note => "note",
        }
    }

    /// The letters in a record's id: vinculum/Q-12, vinculum/D-22, vinculum/T-14.
    pub fn prefix(self) -> &'static str {
        match self {
            Kind::Question => "Q",
            Kind::Decision => "D",
            Kind::Task => "T",
            Kind::Adr => "ADR",
            Kind::Pr => "PR",
            Kind::Release => "R",
            Kind::Build => "B",
            Kind::Feedback => "F",
            Kind::Contribution => "C",
            Kind::Screenshot => "S",
            Kind::Test => "TT",
            Kind::Note => "N",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Question => "Question",
            Kind::Decision => "Decision",
            Kind::Task => "Task",
            Kind::Adr => "ADR",
            Kind::Pr => "Pull request",
            Kind::Release => "Release",
            Kind::Build => "Build",
            Kind::Feedback => "Feedback",
            Kind::Contribution => "External contribution",
            Kind::Screenshot => "Screenshot",
            Kind::Test => "To test",
            Kind::Note => "Note",
        }
    }

    pub fn parse(s: &str) -> anyhow::Result<Kind> {
        Kind::ALL
            .into_iter()
            .find(|k| k.as_str().eq_ignore_ascii_case(s) || k.prefix().eq_ignore_ascii_case(s))
            .with_context(|| format!("unknown record kind {s:?}"))
    }

    /// The states a record of this kind can be in; the first is where it starts.
    pub fn states(self) -> &'static [&'static str] {
        match self {
            // archived: put away by the agent (kept, restorable); hidden from the lists.
            Kind::Question => &["open", "answered", "withdrawn", "archived"],
            // archived: put away in a cleanup the owner asked for (kept, with its history).
            Kind::Decision => &["current", "replaced", "archived"],
            Kind::Adr => &["current", "replaced"],
            Kind::Task => &["todo", "doing", "review", "done", "blocked", "parked", "skipped", "archived"],
            Kind::Pr => &["open", "merged", "closed"],
            Kind::Release => &["planned", "waiting", "tagged", "dropped"],
            Kind::Build => &["published", "tried", "withdrawn"],
            Kind::Feedback => &["works", "problem", "skipped", "note"],
            // draft: back with the agent; shown: waiting for the owner's Send; approved: being sent.
            Kind::Contribution => &["draft", "shown", "approved", "sent", "merged", "closed", "dropped"],
            Kind::Screenshot => &["current", "withdrawn"],
            // open: to test; tested: the owner tried it and it works; dropped: no longer needed.
            Kind::Test => &["open", "tested", "dropped"],
            // resolved: a known issue that's gone, or a note no longer current (with a reason).
            Kind::Note => &["current", "resolved"],
        }
    }

    pub fn check_state(self, state: &str) -> anyhow::Result<()> {
        if !self.states().contains(&state) {
            bail!("a {} is one of: {}", self.as_str(), self.states().join(", "));
        }
        Ok(())
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Has the record reached the end its kind works towards (a PR merged, a task done, …)?
pub fn is_finished(r: &Record) -> bool {
    r.state == finished_word(r.kind)
}

/// The state that counts as finished for a kind, for "unlocks once T-1 is done".
pub fn finished_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Pr => "merged",
        Kind::Release => "tagged",
        Kind::Question => "answered",
        Kind::Build => "tried",
        Kind::Contribution => "merged",
        Kind::Decision | Kind::Adr | Kind::Screenshot | Kind::Note => "current",
        Kind::Test => "tested",
        Kind::Feedback => "works",
        Kind::Task => "done",
    }
}

/// How the owner sees a record's id: GitHub's "#58" for PRs, "T-14" otherwise.
pub fn display_id(r: &Record) -> String {
    if r.kind == Kind::Pr { format!("#{}", r.number) } else { r.short_id() }
}

/// `vinculum/Q-12`, or `Q-12` within the caller's own project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordRef {
    pub project: Option<String>,
    pub kind: Kind,
    pub number: i64,
}

impl RecordRef {
    pub fn parse(s: &str) -> anyhow::Result<RecordRef> {
        let s = s.trim().trim_start_matches('#');
        let (project, rest) = match s.rsplit_once('/') {
            Some((p, r)) => (Some(p.trim().to_owned()), r),
            None => (None, s),
        };
        let (prefix, number) =
            rest.rsplit_once('-').with_context(|| format!("{s:?} isn't a record id like vinculum/Q-12"))?;
        let number: i64 =
            number.trim().parse().with_context(|| format!("{s:?} isn't a record id like vinculum/Q-12"))?;
        Ok(RecordRef { project, kind: Kind::parse(prefix.trim())?, number })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Record {
    #[serde(skip)]
    pub id: i64,
    /// The stable id agents and pages use, e.g. `vinculum/Q-12`.
    #[serde(rename = "id")]
    pub ref_id: String,
    pub project: String,
    #[serde(skip)]
    pub project_id: i64,
    pub kind: Kind,
    pub number: i64,
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub body: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub milestone: Option<String>,
    #[serde(skip)]
    pub milestone_id: Option<i64>,
    #[serde(skip)]
    pub position: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "is_empty_object")]
    pub data: Value,
    pub author: String,
    pub created_at: i64,
    pub updated_at: i64,
}

fn is_empty_object(v: &Value) -> bool {
    v.as_object().is_some_and(Map::is_empty)
}

impl Record {
    pub fn short_id(&self) -> String {
        format!("{}-{}", self.kind.prefix(), self.number)
    }

    pub fn url(&self) -> String {
        format!("/p/{}/{}", self.project, self.short_id())
    }

    pub fn str(&self, key: &str) -> &str {
        self.data.get(key).and_then(Value::as_str).unwrap_or("")
    }
}

const RECORD_SELECT: &str =
    "SELECT r.id, p.slug, r.project_id, r.kind, r.number, r.title, r.body, r.state, m.name, r.milestone_id,
       r.position, r.tags, r.data, r.author, r.created_at, r.updated_at
     FROM records r JOIN projects p ON p.id = r.project_id LEFT JOIN milestones m ON m.id = r.milestone_id";

fn record_from_row(r: &Row) -> anyhow::Result<Record> {
    let kind: String = r.get(3)?;
    let kind = Kind::parse(&kind)?;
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
        data: serde_json::from_str(&r.get::<String>(12)?).unwrap_or(json!({})),
        author: r.get(13)?,
        created_at: r.get(14)?,
        updated_at: r.get(15)?,
    })
}

pub async fn get(c: &mut Conn, id: i64) -> anyhow::Result<Record> {
    record_from_row(&q!(format!("{RECORD_SELECT} WHERE r.id = ?1"), id).row(c).await?)
}

/// Looks up `vinculum/Q-12` (or `Q-12` in `default_project`).
pub async fn find(c: &mut Conn, r: &RecordRef, default_project: Option<&str>) -> anyhow::Result<Record> {
    let project = r.project.as_deref().or(default_project).context("say which project, e.g. vinculum/Q-12")?;
    try_find(c, r, default_project)
        .await?
        .with_context(|| format!("no record {project}/{}-{}", r.kind.prefix(), r.number))
}

/// Like `find`, but "no such record" is `None` and only real failures are errors.
pub async fn try_find(c: &mut Conn, r: &RecordRef, default_project: Option<&str>) -> anyhow::Result<Option<Record>> {
    let project = r.project.as_deref().or(default_project).context("say which project, e.g. vinculum/Q-12")?;
    q!(
        format!("{RECORD_SELECT} WHERE p.slug = ?1 AND r.kind = ?2 AND r.number = ?3"),
        project,
        r.kind.as_str(),
        r.number
    )
    .opt(c)
    .await?
    .map(|row| record_from_row(&row))
    .transpose()
}

pub async fn find_str(c: &mut Conn, id: &str, default_project: Option<&str>) -> anyhow::Result<Record> {
    find(c, &RecordRef::parse(id)?, default_project).await
}

/// The records with these ids (project, kind, number) in one query, in the order asked; ids of
/// records that don't exist are left out. For the ids a page mentions (crate::markdown).
pub async fn find_many(c: &mut Conn, ids: &[(String, Kind, i64)]) -> anyhow::Result<Vec<Record>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // One condition per id (a page mentions a few): a list of VALUES is written differently on
    // each database.
    let any: Vec<String> = (0..ids.len())
        .map(|i| format!("(p.slug = ?{} AND r.kind = ?{} AND r.number = ?{})", 3 * i + 1, 3 * i + 2, 3 * i + 3))
        .collect();
    let sql = format!("{RECORD_SELECT} WHERE {}", any.join(" OR "));
    let mut query = Q::new(sql);
    for (project, kind, number) in ids {
        query = query.bind(project).bind(kind.as_str()).bind(*number);
    }
    let mut found: Vec<Record> = query.rows(c).await?.iter().map(record_from_row).collect::<anyhow::Result<_>>()?;
    found.sort_by_key(|r| ids.iter().position(|(p, k, n)| *p == r.project && *k == r.kind && *n == r.number));
    Ok(found)
}

fn normalize_tags(tags: &[String]) -> String {
    let mut clean: Vec<String> =
        tags.iter().map(|t| t.trim().to_lowercase().replace([' ', ','], "-")).filter(|t| !t.is_empty()).collect();
    clean.sort();
    clean.dedup();
    if clean.is_empty() { String::new() } else { format!(",{},", clean.join(",")) }
}

#[derive(Debug, Default)]
pub struct NewRecord {
    pub kind: Option<Kind>,
    /// A fixed number instead of the next free one: a PR keeps its GitHub number (PR-58 is #58).
    pub number: Option<i64>,
    pub title: String,
    pub body: String,
    /// None: the kind's first state.
    pub state: Option<String>,
    pub milestone_id: Option<i64>,
    pub tags: Vec<String>,
    pub data: Map<String, Value>,
    /// When it happened, if not now: a build moved over from viber-run keeps its build time.
    pub created_at: Option<i64>,
}

/// Creates a record with revision 1 and an event. The caller decides who may.
pub async fn create(c: &mut Conn, project_id: i64, author: &str, new: NewRecord) -> anyhow::Result<Record> {
    // The next number and the insert are one unit: two records made at once in one project (an
    // agent's screenshot and its subagent's) took the same number, and the second failed on
    // UNIQUE. A transaction holding the write lock (a savepoint inside the caller's).
    let mut tx = sql::tx(c).await?;
    let record = create_in(&mut tx, project_id, author, new).await?;
    tx.commit().await?;
    Ok(record)
}

async fn create_in(c: &mut Conn, project_id: i64, author: &str, new: NewRecord) -> anyhow::Result<Record> {
    // Agents paste logs and commands; tokens in them are never stored.
    let mut new = new;
    new.title = crate::activity::redact(&new.title);
    new.body = crate::activity::redact(&new.body);
    new.data.values_mut().for_each(crate::activity::redact_value);
    let kind = new.kind.context("record kind missing")?;
    let title = new.title.trim().to_owned();
    if title.is_empty() {
        bail!("a {kind} needs a title");
    }
    if title.chars().count() > 300 {
        bail!("keep the title under 300 characters; put the rest in the body");
    }
    let state = new.state.clone().unwrap_or_else(|| kind.states()[0].to_owned());
    kind.check_state(&state)?;
    let now = new.created_at.unwrap_or_else(now_ms);
    let number: i64 = match new.number {
        Some(n) => n,
        None => {
            q!(
                "SELECT coalesce(max(number), 0) + 1 FROM records WHERE project_id = ?1 AND kind = ?2",
                project_id,
                kind.as_str()
            )
            .one(c)
            .await?
        }
    };
    let position: Option<f64> = match kind {
        Kind::Task => Some(number as f64),
        _ => None,
    };
    let id = q!(
        "INSERT INTO records (project_id, kind, number, title, body, state, milestone_id, position, tags, data, author, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
        project_id,
        kind.as_str(),
        number,
        &title,
        new.body.trim(),
        &state,
        new.milestone_id,
        position,
        normalize_tags(&new.tags),
        Value::Object(new.data.clone()).to_string(),
        author,
        now
    )
    .insert(c)
    .await?;
    let mut snapshot = new.data;
    snapshot.insert("title".into(), title.clone().into());
    snapshot.insert("state".into(), state.clone().into());
    if !new.body.trim().is_empty() {
        snapshot.insert("body".into(), new.body.trim().into());
    }
    q!(
        "INSERT INTO revisions (record_id, rev, at, author, changes, note) VALUES (?1, 1, ?2, ?3, ?4, 'created')",
        id,
        now,
        author,
        Value::Object(snapshot).to_string()
    )
    .exec(c)
    .await?;
    let record = get(c, id).await?;
    event(
        c,
        Some(project_id),
        Some(id),
        &format!("{kind}.created"),
        &format!("{} {}: {}", kind.label(), display_id(&record), title),
        author,
    )
    .await?;
    Ok(record)
}

/// A change to a record. Fields left None stay as they are; `data` keys are merged in (a null
/// value removes the key).
#[derive(Debug, Default)]
pub struct Patch {
    pub title: Option<String>,
    pub body: Option<String>,
    pub state: Option<String>,
    pub milestone_id: Option<Option<i64>>,
    pub position: Option<f64>,
    pub tags: Option<Vec<String>>,
    pub data: Map<String, Value>,
    pub note: String,
    /// Skip the generic "updated" event because the caller records a clearer one.
    pub quiet: bool,
}

/// Applies a patch, appends a revision with what changed, and records an event. Returns the
/// record and whether anything changed.
///
/// `record` says which record; the patch is applied to the row as it is now, read again inside
/// the write. The caller's copy may be older than another writer's change (the poller's list
/// while it asked GitHub, a draft's plan made before a git import): writing its columns back
/// undid that change. Only what the patch names is written, and `data` is merged key by key.
pub async fn update(c: &mut Conn, record: &Record, author: &str, patch: Patch) -> anyhow::Result<(Record, bool)> {
    // The read, the update and the revision's number are one unit: two updates of one record at
    // once took the same `rev`, and the second failed after its change was stored.
    let mut tx = sql::tx(c).await?;
    let out = update_in(&mut tx, record.id, author, patch).await?;
    tx.commit().await?;
    Ok(out)
}

async fn update_in(c: &mut Conn, id: i64, author: &str, patch: Patch) -> anyhow::Result<(Record, bool)> {
    let record = &get(c, id).await?;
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
        let name: String = match m {
            Some(id) => q!("SELECT name FROM milestones WHERE id = ?1", id).one(c).await?,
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
    q!(
        "UPDATE records SET title = ?1, body = ?2, state = ?3, milestone_id = ?4, position = ?5, tags = ?6, data = ?7, updated_at = ?8
         WHERE id = ?9",
        title,
        body,
        state,
        milestone_id,
        position,
        tags,
        Value::Object(data).to_string(),
        now,
        record.id
    )
    .exec(c)
    .await?;
    let rev: i64 = q!("SELECT coalesce(max(rev), 0) + 1 FROM revisions WHERE record_id = ?1", record.id).one(c).await?;
    q!(
        "INSERT INTO revisions (record_id, rev, at, author, changes, note) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        record.id,
        rev,
        now,
        author,
        Value::Object(changes.clone()).to_string(),
        patch.note.trim()
    )
    .exec(c)
    .await?;
    if patch.quiet {
        return Ok((get(c, record.id).await?, true));
    }
    let what = describe_changes(&changes, &patch.note);
    event(
        c,
        Some(record.project_id),
        Some(record.id),
        &format!("{}.updated", record.kind),
        &format!("{} {}: {what}", record.kind.label(), display_id(record)),
        author,
    )
    .await?;
    Ok((get(c, record.id).await?, true))
}

fn describe_changes(changes: &Map<String, Value>, note: &str) -> String {
    let mut parts: Vec<String> = changes
        .iter()
        .filter_map(|(k, v)| {
            Some(match (k.as_str(), v) {
                ("state", Value::String(s)) => format!("now {s}"),
                ("milestone", Value::String(m)) if !m.is_empty() => format!("moved to {m}"),
                ("ready", Value::Bool(true)) => "marked ready to merge".into(),
                ("ready", Value::Bool(false)) => "no longer ready".into(),
                ("title", _) => "renamed".into(),
                ("body", _) => "details updated".into(),
                ("tags", _) => "tags changed".into(),
                ("resurface_when", Value::String(w)) => format!("comes back {w}"),
                ("estimate", Value::String(e)) => format!("estimate {e}"),
                // Bookkeeping (timestamps, GitHub's CI and merge state) isn't news.
                _ => return None,
            })
        })
        .collect();
    if !note.trim().is_empty() {
        parts.push(note.trim().to_owned());
    }
    if parts.is_empty() { "updated".into() } else { parts.join(", ") }
}

#[derive(Debug, Clone, Serialize)]
pub struct Revision {
    pub rev: i64,
    pub at: i64,
    pub author: String,
    pub changes: Value,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

pub async fn revisions(c: &mut Conn, record_id: i64) -> anyhow::Result<Vec<Revision>> {
    q!("SELECT rev, at, author, changes, note FROM revisions WHERE record_id = ?1 ORDER BY rev DESC", record_id)
        .rows(c)
        .await?
        .iter()
        .map(revision_from_row)
        .collect()
}

fn revision_from_row(r: &crate::sql::Row) -> anyhow::Result<Revision> {
    Ok(Revision {
        rev: r.get(0)?,
        at: r.get(1)?,
        author: r.get(2)?,
        changes: serde_json::from_str(&r.get::<String>(3)?).unwrap_or(Value::Null),
        note: r.get(4)?,
    })
}

/// The histories of several records in one query, each oldest first (the Log's open entries).
pub async fn histories(c: &mut Conn, ids: &[i64]) -> anyhow::Result<HashMap<i64, Vec<Revision>>> {
    let mut out: HashMap<i64, Vec<Revision>> = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let rows = q!(format!(
        "SELECT rev, at, author, changes, note, record_id FROM revisions WHERE record_id IN ({}) ORDER BY record_id, rev",
        crate::sql::list(1, ids.len())
    ))
    .bind_all(ids.iter().copied())
    .rows(c)
    .await?;
    for r in &rows {
        out.entry(r.get(5)?).or_default().push(revision_from_row(r)?);
    }
    Ok(out)
}

/// The owner answers a question: a numbered option, their own words, or both. The words are
/// stored exactly as typed. No decision (record_decision with answers makes its own).
pub async fn answer_question(
    c: &mut Conn,
    q: &Record,
    option: Option<u32>,
    words: &str,
    author: &str,
) -> anyhow::Result<Record> {
    Ok(answer(c, q, option, words, author, None).await?.0)
}

/// The owner answers, and the answer becomes a decision in the question's scope (the owner,
/// 2026-11-12: "Once that question is answered, it automatically is converted into a decision
/// inside that scope"). `title` is the decision in one statement; made from the question and the
/// answer when None. The answer's event tells the agent to check older decisions: what the answer
/// means for them is its call.
pub async fn answer_and_decide(
    c: &mut Conn,
    q: &Record,
    option: Option<u32>,
    words: &str,
    author: &str,
    title: Option<&str>,
    source: &str,
) -> anyhow::Result<(Record, Record)> {
    let (q, d) = answer(c, q, option, words, author, Some((title, source))).await?;
    Ok((q, d.context("no decision")?))
}

async fn answer(
    c: &mut Conn,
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
        c,
        q,
        author,
        Patch {
            state: Some("answered".into()),
            data,
            note: "answered by the owner".into(),
            quiet: true,
            ..Default::default()
        },
    )
    .await?;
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
            let d = decision_from_answer(c, &q, title, source, author).await?;
            let scope = crate::projects::scope_name(c, d.milestone_id).await;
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
    event(c, Some(q.project_id), Some(q.id), kind, &summary, author).await?;
    // The tasks it blocked go back to todo (the owner, 2026-11-12).
    crate::steps::unblock_after_answer(c, &q, author).await?;
    Ok((q, d))
}

/// The decision an answer makes, in the question's scope: the owner's words are their answer,
/// the title says what was chosen (or `title` when given).
async fn decision_from_answer(
    c: &mut Conn,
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
        c,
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
    )
    .await?;
    link(c, &d, q, "answers", author).await?;
    Ok(d)
}

// ---------------------------------------------------------------------------------------------
// Links

/// Link relations and how they read from the other side.
pub const RELATIONS: &[(&str, &str, &str)] = &[
    // (relation, reads from `from`, reads from `to`)
    ("supersedes", "Replaces", "Replaced by"),
    ("answers", "Answers", "Answered by"),
    ("blocks", "Blocks", "Blocked by"),
    ("implements", "Carries out", "Carried out by"),
    ("records", "Records", "Recorded in"),
    ("depends_on", "Depends on", "Needed by"),
    ("feedback_on", "Feedback on", "Feedback"),
    ("relates", "Related", "Related"),
    ("shows", "Shows", "Screenshots"),
    ("tests", "To test in", "To test"),
];

pub fn check_relation(relation: &str) -> anyhow::Result<()> {
    if !RELATIONS.iter().any(|r| r.0 == relation) {
        bail!("relation must be one of: {}", RELATIONS.iter().map(|r| r.0).collect::<Vec<_>>().join(", "));
    }
    Ok(())
}

/// Links two records (idempotent). A `supersedes` link marks the older decision or ADR replaced.
pub async fn link(c: &mut Conn, from: &Record, to: &Record, relation: &str, author: &str) -> anyhow::Result<bool> {
    // The link, its revision and what it does to the target are stored together or not at all.
    let mut tx = sql::tx(c).await?;
    let out = link_in(&mut tx, from, to, relation, author).await?;
    tx.commit().await?;
    Ok(out)
}

async fn link_in(c: &mut Conn, from: &Record, to: &Record, relation: &str, author: &str) -> anyhow::Result<bool> {
    check_relation(relation)?;
    if from.id == to.id {
        bail!("a record can't link to itself");
    }
    // These relations say something about (or change) the target, so they stay inside one project;
    // only `relates` and `depends_on` may point at another project's records.
    if from.project_id != to.project_id && !matches!(relation, "relates" | "depends_on") {
        bail!("\"{relation}\" links stay inside one project; {} belongs to {}", to.ref_id, to.project);
    }
    let n = q!(
        "INSERT INTO links (from_id, to_id, relation, author, created_at) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
        from.id,
        to.id,
        relation,
        author,
        now_ms()
    )
    .exec(c)
    .await?;
    if n == 0 {
        return Ok(false);
    }
    let note = format!("{} {}", relation.replace('_', " "), to.ref_id);
    update(c, from, author, Patch { note: note.clone(), ..Default::default() }).await?;
    if relation == "supersedes" && matches!(to.kind, Kind::Decision | Kind::Adr) && to.state != "replaced" {
        update(
            c,
            to,
            author,
            Patch {
                state: Some("replaced".into()),
                note: format!("replaced by {}", from.ref_id),
                ..Default::default()
            },
        )
        .await?;
    }
    Ok(true)
}

#[derive(Debug, Clone, Serialize)]
pub struct LinkView {
    /// How the link reads from this record, e.g. "Answers" or "Replaced by".
    pub label: String,
    pub relation: String,
    pub outgoing: bool,
    pub other: Record,
    /// The other record depends on this one but was last changed before it.
    pub stale: bool,
}

pub async fn links_of(c: &mut Conn, record: &Record) -> anyhow::Result<Vec<LinkView>> {
    let mut out = Vec::new();
    let pairs = |rows: Vec<Row>| -> anyhow::Result<Vec<(String, i64)>> {
        rows.iter().map(|r| Ok((r.get(0)?, r.get(1)?))).collect()
    };
    let rows = pairs(q!("SELECT relation, to_id FROM links WHERE from_id = ?1 ORDER BY id", record.id).rows(c).await?)?;
    for (relation, id) in rows {
        let label = RELATIONS.iter().find(|r| r.0 == relation).map(|r| r.1).unwrap_or("Linked");
        out.push(LinkView { label: label.into(), relation, outgoing: true, other: get(c, id).await?, stale: false });
    }
    let rows = pairs(q!("SELECT relation, from_id FROM links WHERE to_id = ?1 ORDER BY id", record.id).rows(c).await?)?;
    for (relation, id) in rows {
        let label = RELATIONS.iter().find(|r| r.0 == relation).map(|r| r.2).unwrap_or("Linked");
        let other = get(c, id).await?;
        let stale = relation == "depends_on" && other.updated_at < record.updated_at;
        out.push(LinkView { label: label.into(), relation, outgoing: false, other, stale });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Queries

#[derive(Debug, Default, Clone)]
pub struct Query {
    pub project_id: Option<i64>,
    pub kinds: Vec<Kind>,
    pub states: Vec<String>,
    pub milestone_ids: Vec<i64>,
    pub tag: Option<String>,
    pub text: Option<String>,
    pub since: Option<i64>,
    pub limit: i64,
    /// Archived records too (left out unless asked for, or unless `states` names "archived").
    pub include_archived: bool,
    /// Decisions and questions only of open scopes: project-wide, or of a milestone that isn't
    /// closed or archived; replaced decisions left out. Agents' default reads.
    pub open_scopes: bool,
}

pub async fn query(c: &mut Conn, q: &Query) -> anyhow::Result<Vec<Record>> {
    let mut sql = format!("{RECORD_SELECT} WHERE 1 = 1");
    let mut args: Vec<Arg> = Vec::new();
    let mut push = |sql: &mut String, cond: &str, v: Arg| {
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
            push(&mut sql, if i == 0 { "?" } else { ",?" }, s.into());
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
        // Without case on every database (SQLite's LIKE ignores it, Postgres's doesn't); the escape
        // character first, or a backslash in the words would escape what follows it.
        let like = format!("%{}%", t.to_lowercase().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
        push(&mut sql, " AND (lower(r.title) LIKE ? ESCAPE '\\'", like.clone().into());
        push(&mut sql, " OR lower(r.body) LIKE ? ESCAPE '\\'", like.clone().into());
        push(&mut sql, " OR lower(r.data) LIKE ? ESCAPE '\\')", like.into());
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
    Q::new(sql).bind_all(args).rows(c).await?.iter().map(record_from_row).collect()
}

// ---------------------------------------------------------------------------------------------
// Events

pub async fn event(
    c: &mut Conn,
    project_id: Option<i64>,
    record_id: Option<i64>,
    kind: &str,
    summary: &str,
    actor: &str,
) -> anyhow::Result<i64> {
    q!(
        "INSERT INTO events (at, project_id, record_id, kind, summary, actor) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        now_ms(),
        project_id,
        record_id,
        kind,
        summary,
        actor
    )
    .insert_keyed(c, "seq")
    .await
}

/// An event about something that isn't a record (`about`, e.g. "handbook:OWNER.md@42").
pub async fn event_about(
    c: &mut Conn,
    project_id: Option<i64>,
    kind: &str,
    summary: &str,
    actor: &str,
    about: &str,
) -> anyhow::Result<i64> {
    q!(
        "INSERT INTO events (at, project_id, kind, summary, actor, about) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        now_ms(),
        project_id,
        kind,
        summary,
        actor,
        about
    )
    .insert_keyed(c, "seq")
    .await
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub seq: i64,
    pub at: i64,
    pub project: Option<String>,
    pub record: Option<String>,
    pub kind: String,
    pub summary: String,
    pub actor: String,
    /// What it is about when that isn't a record: "handbook:OWNER.md@42".
    pub about: Option<String>,
}

/// Events in one project after `after_seq` that `actor` didn't cause, oldest first.
pub async fn events_by_others(
    c: &mut Conn,
    project_id: i64,
    actor: &str,
    after_seq: i64,
    limit: i64,
) -> anyhow::Result<Vec<Event>> {
    let rows = q!(
        "SELECT e.seq, e.at, p.slug, r.kind, r.number, e.kind, e.summary, e.actor, e.about
         FROM events e LEFT JOIN projects p ON p.id = e.project_id LEFT JOIN records r ON r.id = e.record_id
         WHERE e.project_id = ?1 AND e.seq > ?2 AND e.actor != ?3 ORDER BY e.seq LIMIT ?4",
        project_id,
        after_seq,
        actor,
        limit
    )
    .rows(c)
    .await?;
    rows.iter().map(event_from_row).collect()
}

/// The newest events, newest first (the dashboard's activity, a project's history).
pub async fn recent_events(c: &mut Conn, project_id: Option<i64>, limit: i64) -> anyhow::Result<Vec<Event>> {
    let rows = q!(
        "SELECT e.seq, e.at, p.slug, r.kind, r.number, e.kind, e.summary, e.actor, e.about
         FROM events e LEFT JOIN projects p ON p.id = e.project_id LEFT JOIN records r ON r.id = e.record_id
         WHERE (?1 IS NULL OR e.project_id = ?1) ORDER BY e.seq DESC LIMIT ?2",
        project_id,
        limit
    )
    .rows(c)
    .await?;
    rows.iter().map(event_from_row).collect()
}

/// A project's newest event of its own, for its line on the Projects page: a handbook change is
/// news for every project at once, so it isn't one.
pub async fn last_own_event(c: &mut Conn, project_id: i64) -> anyhow::Result<Option<Event>> {
    let rows = q!(
        "SELECT e.seq, e.at, p.slug, r.kind, r.number, e.kind, e.summary, e.actor, e.about
         FROM events e LEFT JOIN projects p ON p.id = e.project_id LEFT JOIN records r ON r.id = e.record_id
         WHERE e.project_id = ?1 AND e.kind != 'handbook' ORDER BY e.seq DESC LIMIT 1",
        project_id
    )
    .rows(c)
    .await?;
    rows.iter().map(event_from_row).next().transpose()
}

/// The newest events but those of the `skip` kinds and of archived projects, newest first (the
/// Dashboard's activity): left out before the limit, so a burst of them can't crowd out the rest.
pub async fn recent_news(c: &mut Conn, skip: &[&str], limit: i64) -> anyhow::Result<Vec<Event>> {
    let marks = sql::list(1, skip.len());
    let filter = if skip.is_empty() { String::new() } else { format!("e.kind NOT IN ({marks}) AND ") };
    let rows = Q::new(format!(
        "SELECT e.seq, e.at, p.slug, r.kind, r.number, e.kind, e.summary, e.actor, e.about
         FROM events e LEFT JOIN projects p ON p.id = e.project_id LEFT JOIN records r ON r.id = e.record_id
         WHERE {filter}coalesce(p.status, '') != 'archived'
         AND NOT (e.kind = 'handbook' AND e.project_id IS NOT NULL) ORDER BY e.seq DESC LIMIT {limit}"
    ))
    .bind_all(skip.iter().copied())
    .rows(c)
    .await?;
    rows.iter().map(event_from_row).collect()
}

/// Events by others since a time, oldest first: to see news again that was already read.
pub async fn events_by_others_since(
    c: &mut Conn,
    project_id: i64,
    actor: &str,
    since: i64,
    limit: i64,
) -> anyhow::Result<Vec<Event>> {
    let rows = q!(
        "SELECT e.seq, e.at, p.slug, r.kind, r.number, e.kind, e.summary, e.actor, e.about
         FROM events e LEFT JOIN projects p ON p.id = e.project_id LEFT JOIN records r ON r.id = e.record_id
         WHERE e.project_id = ?1 AND e.at >= ?2 AND e.actor != ?3 ORDER BY e.seq LIMIT ?4",
        project_id,
        since,
        actor,
        limit
    )
    .rows(c)
    .await?;
    rows.iter().map(event_from_row).collect()
}

fn event_from_row(r: &Row) -> anyhow::Result<Event> {
    let project: Option<String> = r.get(2)?;
    let kind: Option<String> = r.get(3)?;
    let number: Option<i64> = r.get(4)?;
    let record = match (&project, kind.as_deref().and_then(|k| Kind::parse(k).ok()), number) {
        (Some(p), Some(k), Some(n)) => Some(format!("{p}/{}-{n}", k.prefix())),
        _ => None,
    };
    Ok(Event {
        seq: r.get(0)?,
        at: r.get(1)?,
        project,
        record,
        kind: r.get(5)?,
        summary: r.get(6)?,
        actor: r.get(7)?,
        about: r.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    async fn setup(c: &mut Conn) -> i64 {
        crate::projects::create(c, "vinculum", "Vinculum", "test").await.unwrap().id
    }

    #[test]
    fn refs_parse() {
        let r = RecordRef::parse("vinculum/Q-12").unwrap();
        assert_eq!((r.project.as_deref(), r.kind, r.number), (Some("vinculum"), Kind::Question, 12));
        let r = RecordRef::parse("t-3").unwrap();
        assert_eq!((r.project, r.kind, r.number), (None, Kind::Task, 3));
        assert_eq!(RecordRef::parse("vinculum/ADR-43").unwrap().kind, Kind::Adr);
        assert!(RecordRef::parse("Q12").is_err());
        assert!(RecordRef::parse("X-1").is_err());
    }

    #[tokio::test]
    async fn create_update_revise() -> anyhow::Result<()> {
        let db = Db::open_memory();
        let mut conn = db.conn().await?;
        let c = &mut *conn;
        let p = setup(c).await;
        let new = |title: &str| NewRecord { kind: Some(Kind::Task), title: title.into(), ..Default::default() };
        let t1 = create(c, p, "vinculum", new("Record a bind")).await?;
        let t2 = create(c, p, "vinculum", new("Undo")).await?;
        assert_eq!((t1.ref_id.as_str(), t2.number, t1.state.as_str()), ("vinculum/T-1", 2, "todo"));
        assert!(create(c, p, "x", new(" ")).await.is_err());

        let (t1b, changed) =
            update(c, &t1, "vinculum", Patch { state: Some("doing".into()), ..Default::default() }).await?;
        assert!(changed);
        assert_eq!(t1b.state, "doing");
        let (_, changed) =
            update(c, &t1b, "vinculum", Patch { state: Some("doing".into()), ..Default::default() }).await?;
        assert!(!changed, "no-op changes leave no revision");
        assert!(update(c, &t1b, "v", Patch { state: Some("answered".into()), ..Default::default() }).await.is_err());

        let revs = revisions(c, t1.id).await?;
        assert_eq!(revs.len(), 2);
        assert_eq!(revs[0].changes["state"], "doing");

        let mut data = Map::new();
        data.insert("resurface_when".into(), "after M5".into());
        let (t, _) = update(
            c,
            &t1b,
            "v",
            Patch { data, tags: Some(vec!["Key Binds".into(), "ui".into()]), ..Default::default() },
        )
        .await?;
        assert_eq!(t.str("resurface_when"), "after M5");
        assert_eq!(t.tags, ["key-binds", "ui"]);
        let found = query(c, &Query { tag: Some("ui".into()), ..Default::default() }).await?;
        assert_eq!(found.len(), 1);
        let found =
            query(c, &Query { text: Some("undo".into()), kinds: vec![Kind::Task], ..Default::default() }).await?;
        assert_eq!(found[0].ref_id, "vinculum/T-2");
        let found = query(c, &Query { text: Some("100%".into()), ..Default::default() }).await?;
        assert!(found.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn answers_are_verbatim() -> anyhow::Result<()> {
        let db = Db::open_memory();
        let mut conn = db.conn().await?;
        let c = &mut *conn;
        let p = setup(c).await;
        let mut data = Map::new();
        data.insert("options".into(), json!([{"title": "A"}, {"title": "B"}]));
        let q = create(
            c,
            p,
            "v",
            NewRecord { kind: Some(Kind::Question), title: "A or B?".into(), data, ..Default::default() },
        )
        .await?;
        assert!(answer_question(c, &q, None, "  ", "owner").await.is_err());
        assert!(answer_question(c, &q, Some(3), "", "owner").await.is_err());
        let a = answer_question(c, &q, Some(2), "B, but  smaller ", "owner").await?;
        assert_eq!(
            (a.state.as_str(), a.str("answer"), a.str("answer_option_title")),
            ("answered", "B, but  smaller ", "B")
        );
        assert!(answer_question(c, &a, Some(1), "", "owner").await.is_err(), "answered once");
        let ev = recent_events(c, Some(p), 1).await?;
        assert!(ev[0].summary.contains("2: B"), "{}", ev[0].summary);
        Ok(())
    }

    #[tokio::test]
    async fn links_that_change_their_target_stay_in_the_project() -> anyhow::Result<()> {
        let db = Db::open_memory();
        let mut conn = db.conn().await?;
        let c = &mut *conn;
        let a = setup(c).await;
        let b = crate::projects::create(c, "other", "Other", "test").await?.id;
        let dec = || NewRecord { kind: Some(Kind::Decision), title: "d".into(), ..Default::default() };
        let (mine, theirs) = (create(c, a, "x", dec()).await?, create(c, b, "x", dec()).await?);
        for relation in ["supersedes", "blocks", "implements", "answers", "records", "feedback_on"] {
            assert!(link(c, &mine, &theirs, relation, "vinculum").await.is_err(), "{relation}");
        }
        assert_eq!(get(c, theirs.id).await?.state, "current", "untouched");
        assert!(link(c, &mine, &theirs, "relates", "vinculum").await?);
        assert!(link(c, &mine, &theirs, "depends_on", "vinculum").await?);
        Ok(())
    }

    #[tokio::test]
    async fn links_supersede_and_staleness() -> anyhow::Result<()> {
        let db = Db::open_memory();
        let mut conn = db.conn().await?;
        let c = &mut *conn;
        let p = setup(c).await;
        let dec = |t: &str| NewRecord { kind: Some(Kind::Decision), title: t.into(), ..Default::default() };
        let d1 = create(c, p, "v", dec("Integration branch is fine")).await?;
        let task = create(
            c,
            p,
            "v",
            NewRecord { kind: Some(Kind::Task), title: "Release checklist".into(), ..Default::default() },
        )
        .await?;
        link(c, &task, &d1, "depends_on", "v").await?;
        std::thread::sleep(std::time::Duration::from_millis(5));
        let d2 = create(c, p, "v", dec("Stack on PR bases")).await?;
        assert!(link(c, &d2, &d1, "supersedes", "v").await?);
        assert!(!link(c, &d2, &d1, "supersedes", "v").await?, "idempotent");
        assert!(link(c, &d2, &d2, "relates", "v").await.is_err());
        assert!(link(c, &d2, &d1, "likes", "v").await.is_err());
        let d1 = get(c, d1.id).await?;
        assert_eq!(d1.state, "replaced");
        let views = links_of(c, &d1).await?;
        let replaced_by = views.iter().find(|l| l.relation == "supersedes").unwrap();
        assert_eq!((replaced_by.label.as_str(), replaced_by.other.ref_id.as_str()), ("Replaced by", "vinculum/D-2"));
        // The task depends on D-1, which changed (was replaced) after the task did.
        assert!(views.iter().any(|l| l.relation == "depends_on" && l.stale));

        let evs = events_by_others(c, p, "nobody", 0, 100).await?;
        assert!(evs.iter().any(|e| e.kind == "decision.updated" && e.summary.contains("now replaced")));
        assert_eq!(recent_events(c, None, 1).await?[0].seq, evs.last().unwrap().seq);
        Ok(())
    }

    /// Records made at the same time in one project, outside a transaction, each get their own
    /// number: max + 1 and the insert were two statements, and the slower one failed on UNIQUE.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_creates_take_their_own_numbers() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Db::open(&dir.path().join("flow.db")).await?;
        let p = setup(&mut *db.conn().await?).await;
        let workers: Vec<_> = (0..4)
            .map(|w| {
                let db = db.clone();
                tokio::spawn(async move {
                    let mut c = db.conn().await?;
                    for i in 0..50 {
                        let new = NewRecord { kind: Some(Kind::Task), title: format!("{w}.{i}"), ..Default::default() };
                        create(&mut c, p, "v", new).await?;
                    }
                    anyhow::Ok(())
                })
            })
            .collect();
        for w in workers {
            w.await??;
        }
        let n: i64 = q!("SELECT count(DISTINCT number) FROM records WHERE project_id = ?1", p)
            .one(&mut *db.conn().await?)
            .await?;
        assert_eq!(n, 200);
        Ok(())
    }

    /// A long question still takes the owner's answer: the decision's title is cut to fit, and
    /// their words are kept whole.
    #[tokio::test]
    async fn long_questions_make_decisions_that_fit() -> anyhow::Result<()> {
        let db = Db::open_memory();
        let mut conn = db.conn().await?;
        let c = &mut *conn;
        let p = setup(c).await;
        let mut data = Map::new();
        data.insert("options".into(), json!([{"title": "o".repeat(400)}]));
        let question = |data| NewRecord {
            kind: Some(Kind::Question),
            title: format!("{}?", "x".repeat(290)),
            data,
            ..Default::default()
        };
        let q = create(c, p, "v", question(Map::new())).await?;
        let words = "y".repeat(150);
        let (q, d) = answer_and_decide(c, &q, None, &words, "owner", None, "owner").await?;
        assert_eq!(q.state, "answered");
        assert!(d.title.chars().count() <= 300 && d.title.starts_with("xxx"), "{}", d.title);
        assert!(d.title.contains("…: yyy"), "{}", d.title);
        assert_eq!(d.str("owner_words"), words);
        // An option's title has no limit of its own.
        let q = create(c, p, "v", question(data)).await?;
        let (_, d) = answer_and_decide(c, &q, Some(1), "", "owner", None, "owner").await?;
        assert!(d.title.chars().count() <= 300 && d.title.contains("…: ooo"), "{}", d.title);
        Ok(())
    }

    /// Two writers read one record, then each changes a field of its own: both changes stay.
    /// `update` used to write every column back from the caller's copy.
    #[tokio::test]
    async fn update_keeps_what_another_writer_changed_meanwhile() -> anyhow::Result<()> {
        let db = Db::open_memory();
        let mut conn = db.conn().await?;
        let c = &mut *conn;
        let p = setup(c).await;
        let new = NewRecord { kind: Some(Kind::Task), title: "Record a bind".into(), ..Default::default() };
        let t = create(c, p, "vinculum", new).await?;
        // Both read it: the poller and the agent, say.
        let (mine, theirs) = (get(c, t.id).await?, get(c, t.id).await?);
        let mut data = Map::new();
        data.insert("pr".into(), 12.into());
        data.insert("branch".into(), "binds".into());
        update(c, &mine, "agent", Patch { state: Some("doing".into()), data, ..Default::default() }).await?;
        let mut data = Map::new();
        data.insert("branch".into(), Value::Null);
        let patch = Patch { title: Some("Record a key bind".into()), data, ..Default::default() };
        let (now, changed) = update(c, &theirs, "owner", patch).await?;
        assert!(changed);
        assert_eq!(now.title, "Record a key bind");
        assert_eq!(now.state, "doing", "the second writer put the old state back");
        assert_eq!(now.data["pr"], 12, "the second writer put the old data back");
        assert!(now.data.get("branch").is_none(), "a null still removes a key the caller's copy didn't have");
        // What the stored row has already isn't a change, whatever the caller's copy says.
        let (_, changed) =
            update(c, &theirs, "owner", Patch { state: Some("doing".into()), ..Default::default() }).await?;
        assert!(!changed);
        assert_eq!(revisions(c, t.id).await?.len(), 3);
        Ok(())
    }

    /// Updates of one record from several connections at once: each gets a revision number of its
    /// own. The number was read after the update, outside a transaction, and two took the same.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn updates_at_once_each_get_their_revision() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Db::open(&dir.path().join("flow.db")).await?;
        let t = {
            let mut c = db.conn().await?;
            let p = setup(&mut c).await;
            create(&mut c, p, "v", NewRecord { kind: Some(Kind::Task), title: "t".into(), ..Default::default() })
                .await?
        };
        let tasks: Vec<_> = (0..4)
            .map(|n| {
                let (db, t) = (db.clone(), t.clone());
                tokio::spawn(async move {
                    for i in 0..15 {
                        let mut data = Map::new();
                        data.insert(format!("k{n}"), i.into());
                        let mut c = db.conn().await?;
                        update(&mut c, &t, "v", Patch { data, quiet: true, ..Default::default() }).await?;
                    }
                    anyhow::Ok(())
                })
            })
            .collect();
        for task in tasks {
            task.await??;
        }
        let c = &mut *db.conn().await?;
        assert_eq!(revisions(c, t.id).await?.len(), 61);
        let now = get(c, t.id).await?;
        assert!((0..4).all(|n| now.data[format!("k{n}")] == 14), "{}", now.data);
        Ok(())
    }
}
