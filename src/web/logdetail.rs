//! What an open Log entry shows (D-337, the owner, 2026-12-23: "we don't really see any data or
//! specifics, can we change that?"): beside the entry's own details, what changed (from the
//! record's history, so for older entries too) or what the agent sent (kept with each call since
//! then: `crate::mcp::call`), and the record or step it was about, as a link with its title.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;

use crate::activity::clip;
use crate::logview::LogRow;
use crate::records::{self, Kind, RecordRef, Revision};
use crate::sql::Conn;
use crate::tz::Tz;

/// The longest text shown of a changed field; the record's page has all of it.
const MAX_TEXT: usize = 2_000;
/// Texts longer than about three lines show those, with "Show all".
const LONG: usize = 300;
/// How long before its entry a change may lie when the entry doesn't say when its call ran.
const NEAR_MS: i64 = 2_000;

/// One line of a list: its name, and its value in the ways a value shows.
#[derive(Default, Debug, PartialEq)]
pub struct Field {
    pub name: String,
    pub value: String,
    pub mono: bool,
    /// Folded to three lines, with "Show all".
    pub long: bool,
    pub href: Option<String>,
    /// After a link: the record's title.
    pub title: String,
    /// (state, tone)
    pub chip: Option<(String, &'static str)>,
    /// What it was before; empty: nothing.
    pub was: Option<String>,
}

impl Field {
    pub fn text(name: &str, value: impl Into<String>) -> Self {
        Field { name: name.into(), ..Default::default() }.with(value)
    }

    pub fn mono(name: &str, value: impl Into<String>) -> Self {
        Field { mono: true, ..Self::text(name, value) }
    }

    fn with(mut self, value: impl Into<String>) -> Self {
        self.value = value.into();
        self.long = is_long(&self.value);
        self
    }
}

fn is_long(s: &str) -> bool {
    s.chars().count() > LONG || s.lines().count() > 3
}

/// The record or step an entry was about.
pub struct Target {
    pub url: String,
    title: String,
    chip: Option<(String, &'static str)>,
    /// Its row in the database, when it's a record.
    record: Option<i64>,
    /// "record", "step" or "milestone".
    pub what: &'static str,
}

/// What the entries of a page need from the database, read at once.
#[derive(Default)]
pub struct Known {
    targets: HashMap<String, Target>,
    /// Oldest first.
    revisions: HashMap<i64, Vec<Revision>>,
}

/// A state as pages say it: the board's words for a task's.
fn state_word(state: &str) -> String {
    match state {
        "todo" => "To do".into(),
        "doing" => "In progress".into(),
        "review" => "In review".into(),
        "active" => "Under way".into(),
        "closed" => "Concluded".into(),
        s => capital(s),
    }
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// The targets of these entries, and the histories of those that changed something.
pub async fn known(c: &mut Conn, rows: &[(LogRow, bool)]) -> anyhow::Result<Known> {
    let mut out = Known::default();
    let named: HashSet<&str> = rows.iter().filter_map(|(r, _)| r.target.as_deref()).collect();
    let mut ids: Vec<(String, Kind, i64)> = Vec::new();
    let mut steps: Vec<&str> = Vec::new();
    for t in named {
        match RecordRef::parse(t) {
            Ok(r) => ids.extend(r.project.map(|p| (p, r.kind, r.number))),
            Err(_) => steps.push(t),
        }
    }
    let written: HashSet<&str> =
        rows.iter().filter(|(r, _)| r.action == "write").filter_map(|(r, _)| r.target.as_deref()).collect();
    let mut changed: Vec<i64> = Vec::new();
    for r in records::find_many(c, &ids).await? {
        if written.contains(r.ref_id.as_str()) {
            changed.push(r.id);
        }
        // A note or a decision is simply there: its kind says more than "current".
        let chip = match r.state.as_str() {
            "" | "current" => (r.kind.label().to_owned(), ""),
            s => (state_word(s), super::tone::tone(s)),
        };
        out.targets.insert(
            r.ref_id.clone(),
            Target { url: r.url(), title: r.title.clone(), chip: Some(chip), record: Some(r.id), what: "record" },
        );
    }
    for t in steps {
        let Some((slug, name)) = t.split_once('/') else { continue };
        let Ok(p) = crate::projects::require(c, slug).await else { continue };
        let Ok(m) = crate::projects::find_milestone_any(c, p.id, name, true).await else { continue };
        out.targets.insert(
            t.to_owned(),
            Target {
                url: format!("/p/{slug}/steps/{}", m.id),
                title: m.title,
                chip: Some((state_word(&m.state), super::tone::tone(&m.state))),
                record: None,
                what: if m.parent_id.is_some() { "step" } else { "milestone" },
            },
        );
    }
    out.revisions = records::histories(c, &changed).await?;
    Ok(out)
}

impl Known {
    pub fn target(&self, r: &LogRow) -> Option<&Target> {
        self.targets.get(r.target.as_deref()?)
    }

    /// The entry's target as a line: a link with its title and state, or its name alone when
    /// there's no such record (a refused call may name one).
    pub fn target_field(&self, r: &LogRow) -> Option<Field> {
        let name = r.target.clone()?;
        Some(match self.target(r) {
            Some(t) => Field {
                name: "Target".into(),
                value: name,
                mono: true,
                href: Some(t.url.clone()),
                title: t.title.clone(),
                chip: t.chip.clone(),
                ..Default::default()
            },
            None => Field::mono("Target", name),
        })
    }

    /// What the entry changed, by the record's history: the revisions its actor made while the
    /// call ran. With the list's heading.
    fn changes(&self, r: &LogRow, call: Option<&Value>, tz: &Tz) -> Option<(&'static str, Vec<Field>)> {
        if r.action != "write" || r.severity != "info" {
            return None;
        }
        let revs = self.revisions.get(&self.target(r)?.record?)?;
        let ran = call.and_then(|d| Some((d.get("from")?.as_i64()?, d.get("to")?.as_i64()?)));
        let (from, to) = ran.unwrap_or((r.at - NEAR_MS, r.at));
        let mine = |v: &Revision| v.author == r.actor && v.at >= from && v.at <= to;
        let last = revs.iter().rposition(mine)?;
        // Without knowing when it ran, only the last one is surely this entry's.
        let first = match ran {
            Some(_) => revs.iter().position(mine)?,
            None => last,
        };
        let made = revs[first].rev == 1;
        let mut now: BTreeMap<usize, (&str, &Value)> = BTreeMap::new();
        let mut order: Vec<&str> = Vec::new();
        for v in revs[first..=last].iter().filter(|v| mine(v)) {
            for (k, value) in v.changes.as_object().into_iter().flatten() {
                if (super::projects::QUIET.contains(&k.as_str()) && k != "answer") || k == "estimate_min" {
                    continue;
                }
                let i = order.iter().position(|o| o == k).unwrap_or_else(|| {
                    order.push(k);
                    order.len() - 1
                });
                now.insert(i, (k, value));
            }
        }
        let mut fields: Vec<Field> = Vec::new();
        for (k, value) in now.into_values() {
            let text = shown(k, value, tz);
            if made {
                if !text.is_empty() {
                    fields.push(Field::text(&capital(&k.replace('_', " ")), text));
                }
                continue;
            }
            let before =
                revs[..first].iter().rev().find_map(|v| v.changes.get(k)).map(|v| shown(k, v, tz)).unwrap_or_default();
            let mut f = Field::text(&capital(&k.replace('_', " ")), if text.is_empty() { "none".into() } else { text });
            // Two long texts side by side say little: the new one alone.
            if !f.long && !is_long(&before) {
                f.was = Some(before);
            }
            fields.push(f);
        }
        // The state first, as the thing most changes are about; of something new, its title.
        fields.sort_by_key(|f| match f.name.as_str() {
            "Title" => 0,
            "State" => 1,
            "Body" => 3,
            _ => 2,
        });
        let notes: Vec<&str> = revs[first..=last]
            .iter()
            .filter(|v| mine(v) && v.rev != 1 && !v.note.is_empty())
            .map(|v| v.note.as_str())
            .collect();
        if !notes.is_empty() {
            fields.push(Field::text("Note", clip(&notes.join("\n"), MAX_TEXT)));
        }
        (!fields.is_empty()).then_some((if made { "What it made" } else { "What changed" }, fields))
    }

    /// The second list: what changed, else what was sent.
    pub fn more(&self, r: &LogRow, call: Option<&Value>, tz: &Tz) -> (&'static str, Vec<Field>) {
        if let Some(c) = self.changes(r, call, tz) {
            return c;
        }
        let sent = call.and_then(|d| d.get("sent")).and_then(Value::as_object);
        let fields: Vec<Field> = sent
            .into_iter()
            .flatten()
            .map(|(k, v)| {
                let f = Field::text(k, v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()));
                // Words read as words; ids, numbers and lists as what was typed.
                Field { mono: !f.value.contains(' ') || f.value.starts_with(['[', '{']), ..f }
            })
            .collect();
        ("What it sent", fields)
    }
}

/// A field's value in words; empty for nothing.
fn shown(key: &str, v: &Value, tz: &Tz) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) if key == "state" => state_word(s),
        Value::String(s) => clip(s, MAX_TEXT),
        Value::Number(n) if key.ends_with("_at") => n.as_i64().map(|ms| tz.full(ms)).unwrap_or_default(),
        Value::Bool(b) => if *b { "yes" } else { "no" }.into(),
        Value::Array(a) if a.iter().all(Value::is_string) => {
            clip(&a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "), MAX_TEXT)
        }
        v => clip(&v.to_string(), MAX_TEXT),
    }
}

/// The detail of an agent's call (`crate::mcp::call`), if this entry has one.
pub fn call_of(r: &LogRow) -> Option<Value> {
    let d: Value = serde_json::from_str(r.detail.as_deref()?).ok()?;
    d.get("sent").is_some().then_some(d)
}

/// Why a call was refused: the whole reason, or for older entries what their line has of it.
pub fn refusal(r: &LogRow, call: Option<&Value>) -> Option<String> {
    if r.via != "mcp" || r.severity != "warn" {
        return None;
    }
    let kept = call.and_then(|d| d.get("error")).and_then(Value::as_str);
    kept.or_else(|| r.summary.split_once(" refused: ").map(|(_, why)| why)).map(str::to_owned)
}

/// "14 ms", "2.3 s", "1 m 12 s".
pub fn took(ms: i64) -> String {
    match ms {
        ..1_000 => format!("{ms} ms"),
        1_000..60_000 => format!("{}.{} s", ms / 1000, ms % 1000 / 100),
        _ => format!("{} m {} s", ms / 60_000, ms % 60_000 / 1000),
    }
}

/// What the Log keeps of a call to an external API (`crate::web::extapis`), if this entry is one.
pub fn external_of(r: &LogRow) -> Option<Value> {
    if r.via != "external" {
        return None;
    }
    let mut d: Value = serde_json::from_str(r.detail.as_deref()?).ok()?;
    Some(d.get_mut("external")?.take())
}

/// A service's answer as a chip's tone.
pub fn status_tone(status: i64) -> &'static str {
    match status {
        200..=299 => "ok",
        401 | 403 | 429 | 500.. => "warn",
        _ => "",
    }
}

/// A call to an external API: which, when, and what came back.
pub fn external_details(r: &LogRow, d: &Value, tz: &Tz) -> Vec<Field> {
    let s = |k: &str| d[k].as_str().unwrap_or("");
    let n = |k: &str| d[k].as_i64();
    let mut f = vec![Field {
        href: r.target.as_ref().map(|t| format!("/settings?s=apis&api={t}")),
        ..Field::text("Service", s("title"))
    }];
    f.push(Field::mono("When", tz.full(r.at)));
    f.extend(r.duration_ms.map(|ms| Field::mono("Took", took(ms))));
    if d["refused"].is_null() {
        let size = crate::notes::size(n("answer").unwrap_or(0));
        let what = match (r.status, s("answer_kind"), s("error")) {
            (_, _, why) if !why.is_empty() => why.to_owned(),
            (None, ..) => "none".to_owned(),
            (_, "", _) => size,
            (_, kind, _) => format!("{kind}, {size}"),
        };
        f.push(Field { chip: r.status.map(|s| (s.to_string(), status_tone(s))), ..Field::text("Answer", what) });
    }
    if let Some(today) = n("today") {
        let of = n("limit").map(|l| format!(" of {l}")).unwrap_or_default();
        let s = if today == 1 && of.is_empty() { "" } else { "s" };
        f.push(Field::text("Today", format!("{today}{of} call{s}")));
    }
    if let Some(ip) = &r.ip {
        f.push(Field::mono("From", ip));
    }
    f
}

/// What was called; of what was sent only its size is kept.
pub fn external_call(d: &Value) -> Vec<Field> {
    let s = |k: &str| d[k].as_str().unwrap_or("");
    let mut f = vec![Field::mono("Method", s("method")), Field::mono("Path", s("path"))];
    if let Some(sent) = d["sent"].as_i64() {
        let size = crate::notes::size(sent);
        f.push(Field::text(
            "Sent",
            match (sent, s("sent_kind")) {
                (0, _) => "nothing".to_owned(),
                (_, "") => size,
                (_, kind) => format!("{size} of {kind}"),
            },
        ));
        f.push(Field::text("Kept", "Only sizes: neither what was sent, the answer nor the key is in the Log."));
    }
    f
}

/// The entry's own details.
pub fn details(r: &LogRow, known: &Known, call: Option<&Value>, tz: &Tz) -> Vec<Field> {
    let mut f: Vec<Field> = Vec::new();
    f.extend(known.target_field(r));
    f.push(Field::mono("When", tz.full(r.at)));
    if let Some(s) = r.status {
        f.push(Field::mono("Status", s.to_string()));
    }
    if let Some(ms) = r.duration_ms {
        f.push(Field::mono("Took", took(ms)));
    }
    if let Some(a) = call.and_then(|d| d.get("answer")) {
        let size = crate::notes::size(a["bytes"].as_i64().unwrap_or(0));
        let n = |k: &str| a.get(k).and_then(Value::as_i64);
        let s = |n: i64| if n == 1 { "" } else { "s" };
        f.push(Field::text(
            "Answer",
            match (n("count"), n("total")) {
                (Some(c), Some(t)) if t > c => format!("{c} of {t} records, {size}"),
                (Some(c), _) => format!("{c} record{}, {size}", s(c)),
                _ => size,
            },
        ));
    }
    if let Some(ip) = &r.ip {
        f.push(Field::mono("From", ip));
    }
    f.push(Field::mono("How", format!("{} · {}", r.via, r.action)));
    f
}
