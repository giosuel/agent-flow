//! The activity log: one row for everything that happens, written as it happens. The Log page (M8)
//! reads it back; nothing is ever deleted.

use rusqlite::{Connection, params};
use serde_json::Value;

use crate::auth::Actor;
use crate::db::Db;
use crate::util::now_ms;

/// How the action reached AgentFlow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Page,
    Api,
    Mcp,
    Cli,
    Button,
    Poller,
    System,
    /// A build or test on a build server, and its output; builders connecting.
    Build,
    /// What Claude sessions and subagents told each other (from their transcripts).
    Session,
}

impl Via {
    pub fn as_str(self) -> &'static str {
        match self {
            Via::Page => "page",
            Via::Api => "api",
            Via::Mcp => "mcp",
            Via::Cli => "cli",
            Via::Button => "button",
            Via::Poller => "poller",
            Via::System => "system",
            Via::Build => "build",
            Via::Session => "session",
        }
    }
}

/// What kind of thing happened; the Log page filters on this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Read,
    Write,
    /// AgentFlow's own messages, before they became a log of Claude Code's (old log lines).
    #[allow(dead_code)]
    Message,
    Run,
    Login,
    Push,
    /// A refused request: bad token, missing session, not allowed.
    Denied,
    System,
    /// A line of a build's or test's output.
    Output,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Read => "read",
            Action::Write => "write",
            Action::Message => "message",
            Action::Run => "run",
            Action::Login => "login",
            Action::Push => "push",
            Action::Denied => "denied",
            Action::System => "system",
            Action::Output => "output",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub actor_kind: String,
    pub actor: String,
    pub project: Option<String>,
    pub via: Via,
    pub action: Action,
    pub summary: String,
    pub target: Option<String>,
    pub status: Option<i64>,
    pub duration_ms: Option<i64>,
    pub ip: Option<String>,
    pub detail: Option<Value>,
    pub severity: &'static str,
}

impl Entry {
    pub fn new(actor: &Actor, via: Via, action: Action, summary: impl Into<String>) -> Self {
        Self {
            actor_kind: actor.kind().into(),
            actor: actor.name(),
            project: actor.project().map(Into::into),
            via,
            action,
            summary: clip(&redact(&summary.into()), 300),
            target: None,
            status: None,
            duration_ms: None,
            ip: None,
            detail: None,
            severity: if action == Action::Denied { "warn" } else { "info" },
        }
    }

    pub fn project(mut self, slug: impl Into<String>) -> Self {
        self.project = Some(slug.into());
        self
    }

    pub fn target(mut self, id: impl Into<String>) -> Self {
        self.target = Some(id.into());
        self
    }

    pub fn status(mut self, status: u16) -> Self {
        self.status = Some(status.into());
        self
    }

    pub fn duration_ms(mut self, ms: i64) -> Self {
        self.duration_ms = Some(ms);
        self
    }

    pub fn ip(mut self, ip: Option<String>) -> Self {
        self.ip = ip;
        self
    }

    pub fn severity(mut self, severity: &'static str) -> Self {
        self.severity = severity;
        self
    }
}

pub fn write_conn(conn: &Connection, e: &Entry) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO log (at, actor_kind, actor, project, via, action, summary, target, status, duration_ms, ip, detail, severity)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            now_ms(),
            e.actor_kind,
            e.actor,
            e.project,
            e.via.as_str(),
            e.action.as_str(),
            e.summary,
            e.target,
            e.status,
            e.duration_ms,
            e.ip,
            e.detail.as_ref().map(|d| d.to_string()),
            e.severity,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Writes an entry. A failure to log is reported but never fails the request it describes.
pub async fn write(db: &Db, e: Entry) {
    if let Err(err) = db.call(move |c| Ok(write_conn(c, &e)?)).await {
        tracing::error!("could not write to the activity log: {err:#}");
    }
}

/// Cuts text to `max` characters, marking the cut. Keeps one row from being huge (an anonymous
/// request with a 20 KB URL would otherwise be stored whole, for good).
pub fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_owned(),
    }
}

/// Prefixes of secrets that must never be stored: AgentFlow's own tokens, GitHub's, and a few
/// common others. Matched anywhere (`TOKEN=af_prj_…`, `x-af_prj_…`), with at least 16 token
/// characters after the prefix so ordinary words stay. Those in `WORD_PREFIXES` are matched more
/// narrowly.
const SECRET_PREFIXES: &[&str] = &[
    "af_dev_",
    "af_prj_",
    "af_adm_",
    "af_lnk_",
    "af_ses_",
    "af_bld_",
    "af_apv_", // AgentFlow (builders' tokens and approvals' poll secrets too: 01-7)
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_", // GitHub
    "sk-ant-",
    "glpat-",
    "npm_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxs-",
    "AKIA",
];

/// Prefixes that are also parts of ordinary names: `parses_npm_lockfile_with_git_deps`,
/// `npm_config_user_agent`, `weighs_more_than_the_limit_allows` (`ghs_`). Redaction rewrites a
/// job's own output, where a test's name must stay readable. These count only as the real tokens
/// look: at the start of a word, with letters and digits alone straight after the prefix (GitHub's
/// and npm's are 36 of them, without `_` or `-`).
const WORD_PREFIXES: &[&str] = &["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "npm_"];
const WORD_TOKEN_LEN: usize = 30;

fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Replaces anything that looks like a token with `[redacted]`, and private key blocks whole.
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    'outer: while !rest.is_empty() {
        if rest.starts_with("-----BEGIN ") && rest[..rest.find('\n').unwrap_or(rest.len())].contains("PRIVATE KEY-----")
        {
            let end = rest
                .find("-----END ")
                .and_then(|i| rest[i..].find("KEY-----").map(|j| i + j + 8))
                .unwrap_or(rest.len());
            out.push_str("[redacted private key]");
            rest = &rest[end..];
            continue;
        }
        for prefix in SECRET_PREFIXES {
            if rest.starts_with(prefix) {
                let len = rest.find(|c: char| !token_char(c)).unwrap_or(rest.len());
                let shaped = !WORD_PREFIXES.contains(prefix)
                    || (!out.chars().next_back().is_some_and(token_char)
                        && rest[prefix.len()..].chars().take_while(char::is_ascii_alphanumeric).count()
                            >= WORD_TOKEN_LEN);
                if shaped && len >= prefix.len() + 16 {
                    // The whole token, including what came before the prefix in the same word.
                    let word_start =
                        out.char_indices().rev().find(|&(_, c)| !token_char(c)).map_or(0, |(i, c)| i + c.len_utf8());
                    out.truncate(word_start);
                    out.push_str("[redacted]");
                    rest = &rest[len..];
                    continue 'outer;
                }
            }
        }
        let c = rest.chars().next().unwrap();
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// Redacts every string inside a JSON value.
pub fn redact_value(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::String(s) => {
            let r = redact(s);
            if r != *s {
                *s = r;
            }
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(redact_value),
        serde_json::Value::Object(o) => o.values_mut().for_each(redact_value),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_redacted() {
        let t = crate::util::new_secret("af_prj_");
        assert_eq!(redact(&format!("Bearer {t} done")), "Bearer [redacted] done");
        assert_eq!(redact("ghp_abcdefghijklmnopqrstuvwxyz0123"), "[redacted]");
        // Review of #196, item 3: names that hold "npm_" or "ghs_" aren't tokens; the real ones
        // are, also behind a "=" or in quotes.
        for name in [
            "test lockfile::parses_npm_lockfile_with_git_deps ... FAILED",
            "npm_config_user_agent=npm/10.2.4 node/v20.11.0",
            "test units::weighs_more_than_the_limit_allows ... ok",
            "ghp_this_is_not_a_token_but_a_long_name",
        ] {
            assert_eq!(redact(name), name);
        }
        let real = format!("npm_{}", "aB3".repeat(12));
        assert_eq!(
            redact(&format!("NPM_TOKEN={real} \"ghs_{}\"", "9zY".repeat(12))),
            "NPM_TOKEN=[redacted] \"[redacted]\""
        );
        // Short look-alikes stay.
        assert_eq!(redact("leaf_node af_x af_prj_short"), "leaf_node af_x af_prj_short");
        assert_eq!(redact("grüße af_"), "grüße af_");
        // Anywhere in a word, and the word goes with it.
        assert_eq!(redact(&format!("TOKEN={t};x_{t}")), "TOKEN=[redacted];[redacted]");
        assert_eq!(redact("key sk-ant-api03-abcdefghijklmnopqrstuv end"), "key [redacted] end");
        assert_eq!(redact("AKIAABCDEFGHIJKLMNOP"), "[redacted]");
        // Every kind of AgentFlow's own secrets.
        for prefix in ["af_dev_", "af_prj_", "af_adm_", "af_bld_", "af_lnk_", "af_ses_", "af_apv_"] {
            assert_eq!(redact(&crate::util::new_secret(prefix)), "[redacted]", "{prefix}");
        }
        let pem = "a\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaA\n-----END OPENSSH PRIVATE KEY-----\nb";
        assert_eq!(redact(pem), "a\n[redacted private key]\nb");
        let mut v = serde_json::json!({"features": [format!("Login: use {t}")]});
        redact_value(&mut v);
        assert_eq!(v["features"][0], "Login: use [redacted]");
    }
}
