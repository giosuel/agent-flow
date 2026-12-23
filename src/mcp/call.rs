//! What the Log keeps of a tool call besides its one line (D-337): what the agent sent, how long
//! it took and how much came back. The answer itself isn't kept.

use std::time::Instant;

use serde_json::{Map, Value, json};

use crate::activity::{clip, redact, redact_value};

/// The longest text kept of what was sent; the record it went to has all of it.
const MAX_TEXT: usize = 2_000;
/// The most kept of one call, in bytes: a call with fifty tasks says enough in its first ones.
const MAX_CALL: usize = 24_000;
/// The longest reason kept of a refused call.
const MAX_ERROR: usize = 2_000;

tokio::task_local! {
    /// The call being answered, for `FlowMcp::finish`.
    pub static CALL: Call;
}

pub struct Call {
    started: Instant,
    /// The same moment on the clock, to find the changes made while it ran.
    from: i64,
    args: Map<String, Value>,
}

impl Call {
    pub fn new(args: Option<&Map<String, Value>>) -> Self {
        Self { started: Instant::now(), from: crate::util::now_ms(), args: args.cloned().unwrap_or_default() }
    }

    /// How long it has taken so far, and the moment it is.
    pub fn took(&self) -> (i64, i64) {
        (self.started.elapsed().as_millis() as i64, crate::util::now_ms())
    }

    /// The arguments as the Log keeps them: secrets out, then long texts cut (in this order, or
    /// half a token would stay).
    fn sent(&self) -> Map<String, Value> {
        let mut out = Map::new();
        let mut left = MAX_CALL;
        for (k, v) in &self.args {
            if v.is_null() {
                continue;
            }
            let mut v = v.clone();
            redact_value(&mut v);
            let text = match &v {
                Value::String(s) => clip(s, MAX_TEXT),
                Value::Number(_) | Value::Bool(_) => v.to_string(),
                _ => clip(&v.to_string(), MAX_TEXT),
            };
            let key = clip(&redact(k), 60);
            let size = key.len() + text.len();
            if size > left {
                out.insert("…".into(), "the rest was too long to keep".into());
                break;
            }
            left -= size;
            out.insert(key, text.into());
        }
        out
    }

    /// The entry's detail, for a call that was done at `to`. `reply` for a read: how much came back.
    pub fn detail(&self, to: i64, reply: Option<&Value>, error: Option<&str>) -> Value {
        let mut d = json!({"sent": self.sent(), "from": self.from, "to": to});
        if let Some(r) = reply {
            let mut a = json!({"bytes": r.to_string().len()});
            for k in ["count", "total"] {
                if let Some(n) = r.get(k).and_then(Value::as_i64) {
                    a[k] = n.into();
                }
            }
            d["answer"] = a;
        }
        if let Some(e) = error {
            d["error"] = clip(&redact(e), MAX_ERROR).into();
        }
        d
    }

    /// What the call was about when the tool doesn't say (a refused one, a step's): the record or
    /// step it names, as "project/T-12" or "project/M4".
    pub fn target(&self, tool: &str, own: Option<&str>) -> Option<String> {
        let text = |k: &str| self.args.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let project = text("project").or(own);
        let first = self.args.get("ids").and_then(|v| v.get(0)).and_then(Value::as_str);
        if let Some(id) = text("id").or(first) {
            let r = crate::records::RecordRef::parse(id).ok()?;
            let p = r.project.or_else(|| project.map(str::to_owned))?;
            crate::projects::check_slug(&p).ok()?;
            return Some(format!("{p}/{}-{}", r.kind.prefix(), r.number));
        }
        // (A search's milestone is a filter, a record's own is where it goes.)
        let step = match tool {
            "conclude_step" | "order_tasks" => text("step").or(text("milestone")),
            "add_task" | "add_tasks" | "get_milestone" | "update_milestone" | "archive_milestone"
            | "restore_milestone" => text("milestone").or(text("name")),
            "add_milestone" => text("name"),
            _ => None,
        }?;
        let p = project?;
        crate::projects::check_slug(p).ok()?;
        (step.chars().count() <= 60 && !step.contains(char::is_whitespace)).then(|| format!("{p}/{step}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(v: Value) -> Call {
        Call::new(v.as_object())
    }

    #[test]
    fn what_was_sent_is_kept_without_secrets_and_cut() {
        let token = crate::util::new_secret("af_prj_");
        // The token lies across the cut: none of it may stay.
        let long = format!("{} {token} end", "x".repeat(MAX_TEXT - 12));
        let c = call(json!({"id": "T-1", "note": long, "limit": 20, "none": null, "tags": ["a", token]}));
        let d = c.detail(0, Some(&json!({"count": 12, "total": 44, "records": []})), None);
        assert_eq!(d["sent"]["id"], "T-1");
        assert_eq!(d["sent"]["limit"], "20");
        assert!(d["sent"].get("none").is_none());
        assert_eq!(d["sent"]["tags"], r#"["a","[redacted]"]"#);
        assert!(!d.to_string().contains("af_prj_"), "{d}");
        assert_eq!((d["answer"]["count"].as_i64(), d["answer"]["total"].as_i64()), (Some(12), Some(44)));
        let many: Map<String, Value> = (0..40).map(|i| (format!("k{i}"), "y".repeat(5_000).into())).collect();
        let d = call(Value::Object(many)).detail(0, None, Some("no"));
        assert!(d.to_string().len() < MAX_CALL + 1_000 && d["sent"].get("…").is_some());
        assert_eq!(d["error"], "no");
    }

    #[test]
    fn a_call_names_its_record_or_step() {
        let t = |tool: &str, v: Value| call(v).target(tool, Some("lumen"));
        assert_eq!(t("update_task", json!({"id": "t-12"})).as_deref(), Some("lumen/T-12"));
        assert_eq!(t("get_record", json!({"id": "vinculum/Q-3"})).as_deref(), Some("vinculum/Q-3"));
        assert_eq!(t("update_task", json!({"ids": ["T-4", "T-5"]})).as_deref(), Some("lumen/T-4"));
        assert_eq!(t("conclude_step", json!({"step": "M4/K2"})).as_deref(), Some("lumen/M4/K2"));
        assert_eq!(t("find_records", json!({"milestone": "M4"})), None);
        assert_eq!(t("get_record", json!({"id": "../x/Q-1"})), None);
    }
}
