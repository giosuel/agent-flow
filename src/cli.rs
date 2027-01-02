//! `flow`'s commands that talk to the server over HTTP with a token (the agents' commands and
//! `flow run`); connecting and the owner's admin jobs are in `crate::connect`.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::Args;

use crate::config::Config;
use crate::util::expand_home;

#[derive(Args, Default)]
pub struct ClientArgs {
    /// The server, e.g. https://flow.giosuel.io (default: the config's public_url).
    #[arg(long, env = "AGENTFLOW_URL", global = true)]
    pub url: Option<String>,
    /// File holding your token (default: ~/.config/agentflow/token).
    #[arg(long, env = "AGENTFLOW_TOKEN_FILE", global = true)]
    pub token_file: Option<PathBuf>,
}

pub(crate) fn read_token(path: &Path) -> anyhow::Result<String> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading the token from {}", path.display()))?;
    let token = text.trim();
    if !token.starts_with("af_") {
        bail!("{} doesn't hold an AgentFlow token", path.display());
    }
    Ok(token.to_owned())
}

/// Where `flow connect` keeps the server's address (the token goes to `~/.config/agentflow/token`).
pub fn connection_file() -> PathBuf {
    expand_home("~/.config/agentflow/flow.toml")
}

/// The server: `--url` or `AGENTFLOW_URL` (agents' project folders set it), else the one
/// `flow connect` saved, else the `public_url` of a config file (machines set up before `flow connect`).
pub fn server_url(config_path: &Path, args: &ClientArgs) -> anyhow::Result<String> {
    if let Some(u) = &args.url {
        return Ok(u.clone());
    }
    if let Ok(text) = std::fs::read_to_string(connection_file()) {
        #[derive(serde::Deserialize)]
        struct Saved {
            url: String,
        }
        let saved: Saved = toml::from_str(&text).with_context(|| format!("reading {}", connection_file().display()))?;
        return Ok(saved.url);
    }
    if !config_path.exists() {
        bail!(
            "not connected to an AgentFlow server: run flow connect <server>, e.g. flow connect https://flow.example"
        );
    }
    Ok(Config::load(config_path)?.public_url)
}

/// Claude Code ends a hook after 15 s ("timeout": 15, in onboard.rs), and then nothing it printed
/// reaches the agent, not even that AgentFlow is unreachable. So the hooks' requests give up well
/// before: a connection that gets no answer (the WireGuard peer down) after 3 s, a server that
/// takes it and stays silent after 10.
const HOOK_CONNECT: std::time::Duration = std::time::Duration::from_secs(3);
const HOOK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// All of a hook's requests together, leaving it time to print.
const HOOK_BUDGET: std::time::Duration = std::time::Duration::from_secs(13);

fn hook_http(total: std::time::Duration) -> reqwest::Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder().connect_timeout(HOOK_CONNECT.min(total)).timeout(total).build()
}

/// An HTTP client for the server, with the caller's token.
pub struct Client {
    pub base: String,
    pub(crate) token: String,
    pub(crate) http: reqwest::blocking::Client,
}

impl Client {
    /// For commands that only make sense as a project (`flow sync`): without a token given, the
    /// project's own when run in its folder (as its hooks do; the owner ran `flow sync --all` there
    /// by hand), else as [`Client::new`].
    pub fn for_project(config_path: &Path, args: &ClientArgs, dir: &Path) -> anyhow::Result<Self> {
        if args.token_file.is_none() {
            // Only this machine's own setup, for the server it uses (see connect::check_setup).
            let server = server_url(config_path, args).ok();
            let dirs = crate::connect::token_dirs(config_path);
            if let Some((url, token)) =
                dir.ancestors().find_map(|d| crate::connect::existing_setup(d, &dirs, server.as_deref()))
            {
                return Ok(Self::with_token(&url, &token));
            }
        }
        Self::new(config_path, args)
    }

    /// For the hooks' commands (`hello`, `news`): they give up before Claude Code ends the hook
    /// (see [`HOOK_TIMEOUT`]). Only these: `flow remote`, `publish` and the rest wait longer.
    pub fn for_hook(config_path: &Path, args: &ClientArgs) -> anyhow::Result<Self> {
        Ok(Self { http: hook_http(HOOK_TIMEOUT)?, ..Self::new(config_path, args)? })
    }

    pub fn new(config_path: &Path, args: &ClientArgs) -> anyhow::Result<Self> {
        let base = server_url(config_path, args)?;
        let token_file = args.token_file.clone().unwrap_or_else(|| expand_home("~/.config/agentflow/token"));
        let token = read_token(&token_file)?;
        let http = reqwest::blocking::Client::builder().timeout(std::time::Duration::from_secs(30)).build()?;
        Ok(Self { base: base.trim_end_matches('/').to_owned(), token, http })
    }

    /// A client with a token in hand (one `flow project setup` just got).
    pub fn with_token(base: &str, token: &str) -> Self {
        Self { token: token.to_owned(), ..Self::anonymous(base) }
    }

    /// A client without a token: asking to connect, polling, downloading `flow`.
    pub fn anonymous(base: &str) -> Self {
        let http = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("http client");
        Self { base: base.trim_end_matches('/').to_owned(), token: String::new(), http }
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::blocking::RequestBuilder {
        let r = self.http.request(method, format!("{}{path}", self.base));
        if self.token.is_empty() { r } else { r.bearer_auth(&self.token) }
    }

    /// Sends JSON with any method and returns the JSON answer.
    pub fn request_json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: &serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        let res = self.request(method, path).json(body).send()?;
        let status = res.status();
        let body: serde_json::Value = res.json().unwrap_or(serde_json::Value::Null);
        if !status.is_success() {
            bail!("{status}: {}", body.get("error").and_then(|e| e.as_str()).unwrap_or("request failed"));
        }
        Ok(body)
    }

    pub fn delete(&self, path: &str) -> anyhow::Result<serde_json::Value> {
        let res = self.request(reqwest::Method::DELETE, path).send()?;
        let status = res.status();
        let body: serde_json::Value = res.json().unwrap_or(serde_json::Value::Null);
        if !status.is_success() {
            bail!("{status}: {}", body.get("error").and_then(|e| e.as_str()).unwrap_or("request failed"));
        }
        Ok(body)
    }

    pub fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.http = reqwest::blocking::Client::builder().timeout(timeout).build().expect("http client");
        self
    }

    /// Uploads a file as the request body with its content type and returns the JSON answer.
    pub fn post_file_as(
        &self,
        path: &str,
        file: std::fs::File,
        content_type: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let len = file.metadata()?.len();
        let res = self
            .request(reqwest::Method::POST, path)
            .header("Content-Type", content_type)
            .body(reqwest::blocking::Body::sized(file, len))
            .send()?;
        let status = res.status();
        let body: serde_json::Value = res.json().unwrap_or(serde_json::Value::Null);
        if !status.is_success() {
            bail!("{status}: {}", body.get("error").and_then(|e| e.as_str()).unwrap_or("upload failed"));
        }
        Ok(body)
    }

    /// Uploads a file as the request body (a build archive) and returns the JSON answer.
    pub fn post_file(&self, path: &str, file: std::fs::File) -> anyhow::Result<serde_json::Value> {
        let len = file.metadata()?.len();
        let res = self
            .http
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .header("Content-Type", "application/x-tar")
            .body(reqwest::blocking::Body::sized(file, len))
            .send()?;
        let status = res.status();
        let body: serde_json::Value = res.json().unwrap_or(serde_json::Value::Null);
        if !status.is_success() {
            bail!("{status}: {}", body.get("error").and_then(|e| e.as_str()).unwrap_or("upload failed"));
        }
        Ok(body)
    }

    /// Sends JSON and returns the JSON answer.
    pub fn post_json(&self, path: &str, body: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let res = self.request(reqwest::Method::POST, path).json(body).send()?;
        let status = res.status();
        let body: serde_json::Value = res.json().unwrap_or(serde_json::Value::Null);
        if !status.is_success() {
            bail!("{status}: {}", body.get("error").and_then(|e| e.as_str()).unwrap_or("request failed"));
        }
        Ok(body)
    }

    /// Streams a response body into a file.
    pub fn download(&self, path: &str, to: &Path) -> anyhow::Result<()> {
        let mut res = self.request(reqwest::Method::GET, path).send()?;
        if !res.status().is_success() {
            bail!("{}: download failed", res.status());
        }
        let mut f = std::fs::File::create(to)?;
        res.copy_to(&mut f)?;
        Ok(())
    }

    /// Streams a response body into a writer (stdout).
    pub fn download_to(&self, path: &str, to: &mut dyn std::io::Write) -> anyhow::Result<()> {
        let mut res = self.request(reqwest::Method::GET, path).send()?;
        if !res.status().is_success() {
            bail!("{}: download failed", res.status());
        }
        res.copy_to(to)?;
        Ok(())
    }

    pub fn get(&self, path: &str) -> anyhow::Result<serde_json::Value> {
        let res = self.request(reqwest::Method::GET, path).send()?;
        let status = res.status();
        let body: serde_json::Value = res.json().unwrap_or(serde_json::Value::Null);
        if !status.is_success() {
            bail!("{status}: {}", body.get("error").and_then(|e| e.as_str()).unwrap_or("request failed"));
        }
        Ok(body)
    }
}

/// `flow news`: the agent's unread news, one line each; nothing when there's none.
pub struct HelloArgs {
    pub session: String,
    pub machine: String,
    pub model: String,
    pub effort: String,
    pub part: HelloPart,
}

/// Which part of hello to print: Claude Code caps each hook's output at 10,000 characters, so a
/// SessionStart hook runs `--doc` and `--no-doc` as two hooks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HelloPart {
    All,
    Doc,
    NoDoc,
}

/// Claude Code's cap on a hook's output; longer output goes to a file with a 2,000-character
/// preview, so each part keeps under it.
pub const HOOK_LIMIT: usize = 9_800;

pub fn hello(config_path: &Path, args: ClientArgs, mut a: HelloArgs) -> anyhow::Result<()> {
    use std::io::{IsTerminal, Read};
    // A SessionStart hook hands its input as JSON on stdin: source (startup, resume, clear,
    // compact, fork) and sometimes the model.
    let mut source = String::new();
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        let mut raw = String::new();
        stdin.lock().take(1 << 20).read_to_string(&mut raw).ok();
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            source = v.get("source").and_then(|s| s.as_str()).unwrap_or("").to_owned();
            if a.model.is_empty() {
                a.model = match v.get("model") {
                    Some(serde_json::Value::String(m)) => m.clone(),
                    Some(m) => {
                        m.get("display_name").or_else(|| m.get("id")).and_then(|s| s.as_str()).unwrap_or("").to_owned()
                    }
                    None => String::new(),
                };
            }
        }
    }
    let part = if a.part == HelloPart::Doc { "doc" } else { "" };
    let body = serde_json::json!({"session": a.session, "machine": a.machine, "model": a.model, "effort": a.effort, "source": source, "part": part});
    let started = std::time::Instant::now();
    let client = Client::for_hook(config_path, &args);
    match client.as_ref().map_err(|e| anyhow::anyhow!("{e:#}")).and_then(|c| c.post_json("/api/hello", &body)) {
        Ok(reply) => {
            print!("{}", hello_text(&reply, &source, a.part));
            // Once per session start: the handbook's copy on this machine (D-209), in what's left
            // of the hook's time. Quietly: a failure leaves the copy as it was.
            if a.part != HelloPart::Doc
                && let Ok(c) = &client
            {
                let left = HOOK_BUDGET.saturating_sub(started.elapsed());
                let synced = if left < std::time::Duration::from_secs(2) {
                    Err(anyhow::anyhow!("no time left in the hook; the next session start brings it"))
                } else {
                    hook_http(left)
                        .map_err(anyhow::Error::from)
                        .and_then(|http| sync_handbook(&Client { http, base: c.base.clone(), token: c.token.clone() }))
                };
                if let Err(e) = synced {
                    eprintln!("flow: the handbook's copy wasn't updated: {e:#}");
                }
            }
        }
        // The doc part says it in full, for both.
        Err(e) if a.part != HelloPart::NoDoc => {
            println!("{}", unreachable_text(&e, "your project's document, where you are and the news"))
        }
        // This part can fail alone (it's the heavy one): a line, so the agent knows what's missing.
        Err(e) => println!(
            "AgentFlow couldn't be reached ({e:#}), so where you are and the news didn't load. Tell the owner that \
             AgentFlow is unreachable."
        ),
    }
    Ok(())
}

/// Where this machine keeps its copy of the handbook.
pub fn handbook_dir() -> PathBuf {
    crate::util::expand_home("~/.local/share/agentflow/handbook")
}

/// Brings this machine's copy of the handbook up to date. Some(files) when it changed, None when
/// it was current.
pub fn sync_handbook(client: &Client) -> anyhow::Result<Option<usize>> {
    let dir = handbook_dir();
    let have = std::fs::read_to_string(dir.join(".version")).unwrap_or_default();
    let reply = client.get(&format!("/api/handbook?have={}", have.trim()))?;
    if reply.get("unchanged").and_then(serde_json::Value::as_bool) == Some(true) {
        return Ok(None);
    }
    let version = reply.get("version").and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
    use base64::Engine;
    let files: Vec<(String, Vec<u8>)> = reply
        .get("files")
        .and_then(serde_json::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|f| {
                    let path = f.get("path")?.as_str()?.to_owned();
                    let bytes = match (f.get("text").and_then(|t| t.as_str()), f.get("b64").and_then(|t| t.as_str())) {
                        (Some(t), _) => t.as_bytes().to_vec(),
                        (None, Some(b)) => base64::engine::general_purpose::STANDARD.decode(b).ok()?,
                        _ => return None,
                    };
                    Some((path, bytes))
                })
                .collect()
        })
        .unwrap_or_default();
    crate::handbook::write_out(&dir, &version, &files)?;
    Ok(Some(files.len()))
}

/// What a hook prints when AgentFlow can't be reached, for the agent to tell the owner (the
/// owner, 2026-11-12: "if agentflow is unreachable, the agent should say this and not fallback
/// to anything"). Printed, with exit code 0, because only a hook's printed output reaches the agent.
pub fn unreachable_text(e: &anyhow::Error, what: &str) -> String {
    format!(
        "AgentFlow couldn't be reached ({e:#}), so {what} didn't load. Tell the owner that AgentFlow is unreachable \
         before anything else, and don't fall back to other files or notes for what AgentFlow holds."
    )
}

/// The hello reply as text for the agent's context: the document as written, closed milestones
/// one line each, the rest as indented lists. A part for a hook stays under [`HOOK_LIMIT`]: the
/// document is cut at a line, and the rest gives up its least needed sections first.
pub fn hello_text(r: &serde_json::Value, source: &str, part: HelloPart) -> String {
    use serde_json::Value;
    use std::fmt::Write;
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let when = match source {
        "compact" => " after your context was summarized",
        "clear" => " after /clear",
        "resume" => " on resuming",
        "fork" => " in a forked session",
        _ => "",
    };
    let doc = |limit: Option<usize>| -> String {
        let Some(d) = r.get("doc") else { return String::new() };
        let e = s(d, "edited");
        let e = if e.is_empty() { e } else { format!(", edited {e}") };
        let mut text = s(d, "text").trim_end().to_owned();
        if let Some(limit) = limit
            && text.chars().count() > limit
        {
            text = cut_at_line(&text, limit);
            text.push_str("\n(… the document goes on; it's cut here to fit Claude Code's hook limit. The hello tool returns all of it.)");
        }
        format!(
            "=== Project document (rev {}{e}) ===\n{text}\n=== End of the project document ===\n\n",
            d.get("rev").unwrap_or(&Value::Null)
        )
    };
    if part == HelloPart::Doc {
        let head = format!(
            "AgentFlow hello{when}, part 1 of 2 (from a SessionStart hook): your project's document, its rules. Follow it over \
             anything a summary says.\n\n"
        );
        let budget = HOOK_LIMIT.saturating_sub(head.chars().count() + 300);
        return head + &doc(Some(budget));
    }
    let head = if part == HelloPart::NoDoc {
        format!(
            "AgentFlow hello{when}, part 2 of 2 (from a SessionStart hook): what the hello tool returns, without the project \
             document, which comes as part 1. You don't need to call hello.\n\n"
        )
    } else {
        format!(
            "AgentFlow hello{when}: what the hello tool returns. Your project's document below is its rules; follow it \
             over anything a summary says.\n\n"
        )
    };
    // (priority: lower is given up first, text)
    let mut parts: Vec<(u8, String)> = Vec::new();
    let section = |prio: u8, title: &str, v: Option<&Value>| -> (u8, String) {
        match v.filter(|v| !is_empty(v)) {
            Some(v) => (prio, format!("=== {title} ===\n{}\n", plain(v, 0))),
            None => (prio, String::new()),
        }
    };
    parts.push(section(2, "Project", r.get("project")));
    if part == HelloPart::All {
        parts.push((9, doc(None)));
    }
    if let Some(ms) = r.get("milestones").and_then(Value::as_array).filter(|m| !m.is_empty()) {
        let mut out = String::from("=== Milestones ===\n");
        for m in ms {
            let tag = s(m, "tag");
            let tag = if tag.is_empty() { tag } else { format!(", {tag}") };
            let _ = writeln!(
                out,
                "- {} {} [{}{tag}] tasks: {}",
                s(m, "name"),
                s(m, "title"),
                s(m, "state"),
                counts(m.get("tasks"))
            );
            if s(m, "state") == "closed" {
                continue;
            }
            for line in s(m, "description").trim_end().lines() {
                let _ = writeln!(out, "    {line}");
            }
            for st in m.get("steps").and_then(Value::as_array).into_iter().flatten() {
                let _ = writeln!(
                    out,
                    "  - {} {} [{}] tasks: {}",
                    s(st, "name"),
                    s(st, "title"),
                    s(st, "state"),
                    counts(st.get("tasks"))
                );
            }
        }
        out.push_str("(closed milestones show one line; get_milestone has the rest)\n\n");
        parts.push((4, out));
    }
    parts.push(section(8, "Where you are", r.get("where")));
    parts.push(section(6, "Notes coming back", r.get("notes_back")));
    parts.push(section(5, "External APIs", r.get("external_apis")));
    parts.push(section(7, "Open questions", r.get("open_questions")));
    parts.push(section(3, "Answered this week", r.get("answered_this_week")));
    parts.push(section(
        6,
        "New project-wide decisions since your last session (fold them into the document)",
        r.get("new_project_decisions"),
    ));
    // Long news (a batch of merges) shows its latest lines; the rest stay a call away.
    const NEWS_LINES: usize = 25;
    let news = r.get("news").and_then(Value::as_array).cloned().unwrap_or_default();
    if !news.is_empty() {
        let skip = news.len().saturating_sub(NEWS_LINES);
        let mut title = "News since you last looked (now marked read)".to_owned();
        if skip > 0 {
            title = format!(
                "{title}: the latest {NEWS_LINES} of {}; since_last_check {{again: \"1h\"}} shows them all",
                news.len()
            );
        }
        parts.push(section(7, &title, Some(&Value::Array(news[skip..].to_vec()))));
    }
    // Recent events, without what the news already said.
    let seen: std::collections::HashSet<(String, String)> = news.iter().map(|e| (s(e, "at"), s(e, "what"))).collect();
    let recent: Vec<Value> = r
        .get("recent_events")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|e| !seen.contains(&(s(e, "at"), s(e, "what"))))
        .cloned()
        .collect();
    parts.push(section(1, "Recent events", Some(&Value::Array(recent))));
    parts.push(section(5, "CLI", r.get("cli")));
    if part == HelloPart::NoDoc {
        fit(&mut parts, HOOK_LIMIT.saturating_sub(head.chars().count()));
    }
    head + &parts.into_iter().map(|(_, t)| t).collect::<String>()
}

/// Shortens the least needed sections until all of them fit in `limit` characters.
fn fit(parts: &mut [(u8, String)], limit: usize) {
    const NOTE: &str = "(… cut to fit Claude Code's hook limit; the hello tool has all of it)\n\n";
    let total = |p: &[(u8, String)]| p.iter().map(|(_, t)| t.chars().count()).sum::<usize>();
    let mut order: Vec<usize> = (0..parts.len()).collect();
    order.sort_by_key(|&i| parts[i].0);
    for i in order {
        let over = total(parts).saturating_sub(limit);
        if over == 0 {
            return;
        }
        let len = parts[i].1.chars().count();
        if len == 0 {
            continue;
        }
        let keep = len.saturating_sub(over + NOTE.len());
        let title = parts[i].1.lines().next().unwrap_or("").to_owned();
        parts[i].1 = if keep > title.len() + 40 {
            format!("{}\n{NOTE}", cut_at_line(&parts[i].1, keep))
        } else {
            format!("{title}\n{NOTE}")
        };
    }
}

/// The text's first `limit` characters, ending at a line break where there is one.
fn cut_at_line(text: &str, limit: usize) -> String {
    let head: String = text.chars().take(limit).collect();
    match head.rfind('\n') {
        Some(i) if i > 0 => head[..i].to_owned(),
        _ => head,
    }
}

fn counts(v: Option<&serde_json::Value>) -> String {
    match v.and_then(|v| v.as_object()) {
        Some(o) if !o.is_empty() => o.iter().map(|(k, n)| format!("{n} {k}")).collect::<Vec<_>>().join(", "),
        _ => "none".into(),
    }
}

fn is_empty(v: &serde_json::Value) -> bool {
    use serde_json::Value;
    match v {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.values().all(is_empty),
        _ => false,
    }
}

/// JSON as an indented list, leaving out empty values.
fn plain(v: &serde_json::Value, indent: usize) -> String {
    use serde_json::Value;
    let pad = "  ".repeat(indent);
    let mut out = String::new();
    match v {
        Value::Object(o) => {
            for (k, x) in o.iter().filter(|(_, x)| !is_empty(x)) {
                match x {
                    Value::Object(_) | Value::Array(_) => out.push_str(&format!("{pad}{k}:\n{}", plain(x, indent + 1))),
                    _ => out.push_str(&format!("{pad}{k}: {}\n", scalar(x, &pad))),
                }
            }
        }
        Value::Array(a) => {
            for x in a.iter().filter(|x| !is_empty(x)) {
                match x {
                    Value::Object(_) | Value::Array(_) => {
                        let inner = plain(x, indent + 1);
                        let inner = inner.trim_start();
                        out.push_str(&format!("{pad}- {inner}"));
                    }
                    _ => out.push_str(&format!("{pad}- {}\n", scalar(x, &pad))),
                }
            }
        }
        x => out.push_str(&format!("{pad}{}\n", scalar(x, &pad))),
    }
    out
}

fn scalar(v: &serde_json::Value, pad: &str) -> String {
    match v {
        serde_json::Value::String(s) => s.trim_end().replace('\n', &format!("\n{pad}    ")),
        x => x.to_string(),
    }
}

pub fn news(config_path: &Path, args: ClientArgs, again: Option<String>) -> anyhow::Result<()> {
    let path = match again.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        Some(a) => {
            let min =
                crate::steps::parse_minutes(a).with_context(|| format!("--again {a:?}: a duration, e.g. \"1h\""))?;
            format!("/api/news?again={min}")
        }
        None => "/api/news".to_owned(),
    };
    let client = match Client::for_hook(config_path, &args) {
        Ok(c) => c,
        Err(e) => {
            println!("{}", unreachable_text(&e, "the news since you last looked"));
            return Ok(());
        }
    };
    let res = match client.get(&path) {
        Ok(r) => r,
        Err(e) => {
            println!("{}", unreachable_text(&e, "the news since you last looked"));
            return Ok(());
        }
    };
    let events = res.get("events").and_then(|e| e.as_array()).cloned().unwrap_or_default();
    if events.is_empty() {
        return Ok(());
    }
    println!("AgentFlow news for you ({}):", events.len());
    for e in &events {
        print!("{}", news_line(e));
    }
    // A handbook change: this machine's copy follows, for the sessions that start after it.
    if events.iter().any(|e| e.get("handbook").is_some())
        && let Err(e) = sync_handbook(&client)
    {
        println!("(The local handbook copy couldn't be refreshed: {e:#}; `flow handbook sync` tries again.)");
    }
    Ok(())
}

/// One news item as `flow news` prints it; a handbook change with the sections it changed, since
/// a running session loaded the handbook when it started and hasn't seen them (D-320).
pub fn news_line(e: &serde_json::Value) -> String {
    let s = |k: &str| e.get(k).and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let mut out = format!("- {} UTC  {}  (by {})\n", s("at"), s("what"), s("by"));
    let Some(h) = e.get("handbook") else { return out };
    let file = h.get("file").and_then(|v| v.as_str()).unwrap_or("");
    out.push_str(&format!("  The owner's rules changed: follow them from now on. {file}, as it reads now:\n"));
    for sec in h.get("sections").and_then(|v| v.as_array()).into_iter().flatten() {
        let title = sec.get("section").and_then(|v| v.as_str()).unwrap_or("");
        if sec.get("removed").is_some() {
            out.push_str(&format!("  ## {title}: removed\n"));
        } else if let Some(t) = sec.get("text").and_then(|v| v.as_str()) {
            for line in t.lines() {
                out.push_str(&format!("  | {line}\n"));
            }
        } else if let Some(r) = sec.get("read").and_then(|v| v.as_str()) {
            out.push_str(&format!("  ## {title}: too long to show here; read it with {r}\n"));
        }
    }
    out
}

pub fn wait(config_path: &Path, args: ClientArgs, record: Option<String>, minutes: u64) -> anyhow::Result<()> {
    let client = Client::new(config_path, &args)?.with_timeout(std::time::Duration::from_secs(30 * 60));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(minutes * 60);
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now()).as_secs();
        if left == 0 {
            eprintln!("Nothing happened within {minutes} minutes.");
            std::process::exit(2);
        }
        let mut path = format!("/api/wait?timeout={}", left.min(25 * 60));
        if let Some(r) = &record {
            path.push_str(&format!("&record={}", url_encode(r)));
        }
        let res = match client.get(&path) {
            Ok(r) => r,
            Err(e) => {
                // The server restarting or a network blip shouldn't end the wait.
                eprintln!("waiting: {e:#}; retrying in 10 s");
                std::thread::sleep(std::time::Duration::from_secs(10));
                continue;
            }
        };
        let events = res.get("events").and_then(|e| e.as_array()).cloned().unwrap_or_default();
        if events.is_empty() {
            continue;
        }
        for e in events {
            let s = |k: &str| e.get(k).and_then(|v| v.as_str()).unwrap_or("").to_owned();
            println!("{} UTC  {}  (by {})", s("at"), s("what"), s("by"));
        }
        return Ok(());
    }
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub fn whoami(config_path: &Path, args: ClientArgs) -> anyhow::Result<()> {
    let client = Client::new(config_path, &args)?;
    let mut me = client.get("/api/whoami")?;
    // The same four characters the Settings page shows next to the token.
    me["token"] = format!("…{}", &client.token[client.token.len().saturating_sub(4)..]).into();
    println!("{}", serde_json::to_string_pretty(&me)?);
    Ok(())
}

/// Claude Code runs this as `headersHelper` when it connects, so the token never has to sit in
/// ~/.claude.json.
pub fn mcp_headers(token_file: &Path) -> anyhow::Result<()> {
    let token = read_token(token_file)?;
    println!("{}", serde_json::json!({ "Authorization": format!("Bearer {token}") }));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Test builds: publish (agents) and run (the owner's machines)

#[derive(Args)]
pub struct PublishArgs {
    #[command(flatten)]
    pub client: ClientArgs,
    /// A binary, or a folder with the app and its files.
    pub path: PathBuf,
    /// The product, e.g. "imaginarium" (your project's build_product, or its slug).
    #[arg(long)]
    pub product: String,
    /// One line: what's in it.
    #[arg(long)]
    pub summary: String,
    /// The git checkout it was built from: its commit and branch name the build.
    #[arg(long)]
    pub checkout: Option<PathBuf>,
    /// For a folder: the executable inside it that starts the app.
    #[arg(long)]
    pub entry: Option<String>,
    /// Something for the owner to try, "Title: what to do". Repeat for each. With at least one,
    /// the owner is notified and gets a feedback form.
    #[arg(long = "feature")]
    pub features: Vec<String>,
    /// A tag this build is, e.g. v0.0.5-m4.
    #[arg(long)]
    pub tag: Option<String>,
    /// What it runs on: linux-x86_64 (the default), windows-x86_64, linux-aarch64, … Only Linux
    /// x86_64 builds are offered to flow run here; others are a download on their page.
    #[arg(long)]
    pub platform: Option<String>,
    /// What it needs, one per flag, e.g. --needs "glibc 2.39 or newer" --needs "Vulkan (lavapipe works)".
    #[arg(long = "needs")]
    pub needs: Vec<String>,
    /// An older build moved over (e.g. from viber-run): when it was built, "2026-10-26 10:28" in
    /// UTC. It keeps that date, and the owner isn't notified.
    #[arg(long)]
    pub built_at: Option<String>,
    /// An older build: the number it had (refused if taken). Needs --built-at.
    #[arg(long, requires = "built_at")]
    pub number: Option<i64>,
    /// The commit it was built from, instead of --checkout's.
    #[arg(long, conflicts_with = "checkout")]
    pub commit: Option<String>,
    /// The branch it was built from, instead of --checkout's.
    #[arg(long, conflicts_with = "checkout")]
    pub branch: Option<String>,
}

#[derive(Args)]
pub struct ScreenshotArgs {
    #[command(flatten)]
    pub client: ClientArgs,
    /// The image: PNG, JPEG or WebP, up to 10 MB.
    pub file: PathBuf,
    /// What it shows, in a few words, e.g. "Settings sidebar, variant A".
    #[arg(long)]
    pub name: String,
    /// What kind of screenshot: test build, mockup, spike test, bug, … (a few words, your choice).
    #[arg(long)]
    pub category: String,
    /// More about it (Markdown), if the name doesn't say enough.
    #[arg(long, default_value = "")]
    pub description: String,
    /// The record it belongs to, e.g. T-12, B-3 or Q-4: it's linked and shows there.
    #[arg(long)]
    pub record: Option<String>,
    /// For a mockup: the design it shows, e.g. the claude.ai artifact link (with its page).
    #[arg(long)]
    pub design_url: Option<String>,
    /// For a mockup: proposed (default), approved or built.
    #[arg(long)]
    pub state: Option<String>,
    /// The project it's for, e.g. imaginarium. Needed with your own machine's token (from `flow
    /// connect`); an agent's token hands in to its own project.
    #[arg(long)]
    pub project: Option<String>,
}

#[derive(Args)]
pub struct RemoteArgs {
    #[command(flatten)]
    pub client: ClientArgs,
    /// What the job is, in a few words, e.g. "Tests for PR #170": its title in AgentFlow.
    #[arg(long, required_unless_present = "cancel")]
    pub name: Option<String>,
    /// Which of the project's build servers, if not its default (the owner assigns them in the
    /// project's Settings; any other is refused).
    #[arg(long)]
    pub server: Option<String>,
    /// What it's on, for its row in Timings: a task (T-12), a step (P9.3d) or a PR (#58). Left out:
    /// the one task in doing, or the one step under way. `flow time --on` around it sets it.
    #[arg(long, env = "AGENTFLOW_ON", hide_env = true)]
    pub on: Option<String>,
    /// A file or folder to bring back when it succeeds, e.g. target/release/app (repeat for more).
    /// target/… comes from the project's target folder there.
    #[arg(long = "fetch")]
    pub fetch: Vec<String>,
    /// Wait until the GPU there is idle (GPU tests).
    #[arg(long)]
    pub gpu: bool,
    /// Where to run it: a folder in your git checkout (default: here).
    #[arg(long, default_value = ".")]
    pub dir: PathBuf,
    /// Run it in the builder's home instead of the checkout, to install tools the project needs
    /// (rustup, Go, Node…): `flow remote --setup --name "Install the tools" -- sh -c '…'`. Logged on
    /// both sides.
    #[arg(long)]
    pub setup: bool,
    /// Cancel jobs of this project instead (by number, e.g. `flow remote --cancel 338`): they stop
    /// on the builder with all their processes. A job goes on when its `flow remote` is killed;
    /// Ctrl-C or this ends it.
    #[arg(long, value_name = "JOB", num_args = 1.., conflicts_with_all = ["fetch", "gpu", "setup", "server"])]
    pub cancel: Vec<i64>,
    /// The command, after `--`, e.g. `-- cargo build --release`.
    #[arg(last = true, required_unless_present = "cancel")]
    pub command: Vec<String>,
}

/// Runs a build or test on a build server and prints its output as it comes; exits with its exit
/// code. Exit code 75 means the build server (or AgentFlow) can't be reached: build here instead.
/// Exit code 78 means the project has no build server assigned: build here too.
#[derive(Args)]
pub struct NoteArgs {
    #[command(flatten)]
    pub client: ClientArgs,
    /// The file: any kind, up to 25 MB (a morning report, a plan, a benchmark, a log).
    #[arg(required_unless_present = "get")]
    pub file: Option<PathBuf>,
    /// Read a note's file back instead (a handover, a report, a design): `flow note --get N-100`
    /// prints it, `--out <file>` saves it. "imaginarium/N-100" for another project's.
    #[arg(long, value_name = "NOTE", conflicts_with_all = ["file", "name", "category", "description", "record", "resurface", "replaces", "project"])]
    pub get: Option<String>,
    /// With --get: where to save it (default: print it).
    #[arg(long, requires = "get")]
    pub out: Option<PathBuf>,
    /// With --get: an older version of its file, e.g. 1 (the ones --replaces kept).
    #[arg(long, requires = "get")]
    pub version: Option<i64>,
    /// What it is, in a few words, e.g. "Morning report, 12 Nov".
    #[arg(long, default_value = "")]
    pub name: String,
    /// A category of your choosing: morning report, overnight plan, estimate, known issue, …
    #[arg(long, default_value = "")]
    pub category: String,
    /// More about it (Markdown).
    #[arg(long, default_value = "")]
    pub description: String,
    /// What it belongs to: a record (T-12) or a step (P9.R).
    #[arg(long)]
    pub record: Option<String>,
    /// When it should come back to you in hello: a date (2026-11-25) or a condition.
    #[arg(long)]
    pub resurface: Option<String>,
    /// A new version of this note's file, e.g. N-6 (the old one is kept).
    #[arg(long)]
    pub replaces: Option<String>,
    /// The project it's for, e.g. imaginarium. Needed with your own machine's token (from `flow
    /// connect`); an agent's token hands in to its own project.
    #[arg(long)]
    pub project: Option<String>,
}

/// Uploads a file as a note of the project.
pub fn note(config_path: &Path, a: NoteArgs) -> anyhow::Result<()> {
    let client = Client::new(config_path, &a.client)?.with_timeout(std::time::Duration::from_secs(300));
    if let Some(id) = &a.get {
        return note_get(&client, id, a.out.as_deref(), a.version);
    }
    let path = a.file.clone().context("give the file to hand in")?;
    let file = std::fs::File::open(&path).with_context(|| format!("can't open {}", path.display()))?;
    let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("note").to_owned();
    let mut q = vec![
        ("name", a.name.clone()),
        ("category", a.category.clone()),
        ("filename", filename),
        ("description", a.description.clone()),
    ];
    for (k, v) in
        [("record", &a.record), ("resurface", &a.resurface), ("replaces", &a.replaces), ("project", &a.project)]
    {
        if let Some(v) = v {
            q.push((k, v.clone()));
        }
    }
    let query = q.iter().map(|(k, v)| format!("{k}={}", url_encode(v))).collect::<Vec<_>>().join("&");
    let res = client.post_file(&format!("/api/notes?{query}"), file)?;
    println!("Uploaded as {}: {}", res["id"].as_str().unwrap_or(""), res["url"].as_str().unwrap_or(""));
    Ok(())
}

/// `flow note --get`: a note's file (a text note's text), printed or saved.
fn note_get(client: &Client, id: &str, out: Option<&Path>, version: Option<i64>) -> anyhow::Result<()> {
    let (slug, number) = match id.trim().split_once('/') {
        Some((p, n)) => (p.to_owned(), n.to_owned()),
        None => {
            let me = client.get("/api/whoami")?;
            let p = me["project"].as_str().context("say whose note it is, e.g. imaginarium/N-100")?.to_owned();
            (p, id.trim().to_owned())
        }
    };
    let number = number.trim_start_matches(['N', 'n', '-']);
    if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit()) {
        bail!("a note is named like N-100 (or imaginarium/N-100)");
    }
    let mut path = format!("/p/{}/N-{number}/file", url_encode(&slug));
    if let Some(v) = version {
        path.push_str(&format!("?v={v}"));
    }
    match out {
        Some(to) => {
            client
                .download(&path, to)
                .with_context(|| format!("{slug}/N-{number}: no such note, or no such version"))?;
            eprintln!("Saved {slug}/N-{number} as {}", to.display());
        }
        None => {
            let mut stdout = std::io::stdout().lock();
            client
                .download_to(&path, &mut stdout)
                .with_context(|| format!("{slug}/N-{number}: no such note, or no such version"))?;
        }
    }
    Ok(())
}

#[derive(Args)]
pub struct TimeArgs {
    #[command(flatten)]
    pub client: ClientArgs,
    /// What it's on: a task (T-12), a step (P9.3d) or a PR (#58). Left out: the one task in doing,
    /// or the one step under way.
    #[arg(long)]
    pub on: Option<String>,
    /// What to call it in the log; the command itself if left out.
    #[arg(long)]
    pub what: Option<String>,
    /// The command, after `--`, e.g. `-- cargo test --workspace`. It can start with a wrapper such
    /// as `systemd-run --user --scope -p MemoryMax=8G` (Linux; a Mac has no such cap).
    #[arg(last = true, required = true)]
    pub command: Vec<String>,
}

/// Children's CPU (user + sys) once they're waited for, in ms.
#[cfg(target_os = "macos")]
fn children_cpu_ms() -> Option<i64> {
    crate::macos::children_cpu_ms()
}

/// Children's CPU (user + sys) from /proc/self/stat once they're waited for, in ms.
#[cfg(target_os = "linux")]
fn children_cpu_ms() -> Option<i64> {
    let text = std::fs::read_to_string("/proc/self/stat").ok()?;
    let f: Vec<&str> = text[text.rfind(')')? + 1..].split_whitespace().collect();
    // After ')': … cutime(13) cstime(14), in clock ticks (100 a second).
    let ticks: i64 = f.get(13)?.parse::<i64>().ok()? + f.get(14)?.parse::<i64>().ok()?;
    Some(ticks * 10)
}

/// Every process's parent and resident memory in KB.
#[cfg(unix)]
type ProcessTree = (std::collections::HashMap<u32, u32>, std::collections::HashMap<u32, u64>);

#[cfg(target_os = "macos")]
fn process_tree() -> ProcessTree {
    let procs = crate::macos::processes();
    let parent = procs.iter().map(|(pid, p)| (*pid as u32, p.ppid as u32)).collect();
    let rss = procs.iter().map(|(pid, p)| (*pid as u32, p.rss_kb)).collect();
    (parent, rss)
}

#[cfg(target_os = "linux")]
fn process_tree() -> ProcessTree {
    let mut parent: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
    let mut rss: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
    let Ok(list) = std::fs::read_dir("/proc") else { return (parent, rss) };
    for e in list.filter_map(Result::ok) {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
        let Some(close) = text.rfind(')') else { continue };
        let f: Vec<&str> = text[close + 1..].split_whitespace().collect();
        if let (Some(pp), Some(r)) =
            (f.get(1).and_then(|x| x.parse().ok()), f.get(21).and_then(|x| x.parse::<u64>().ok()))
        {
            parent.insert(pid, pp);
            rss.insert(pid, r * 4);
        }
    }
    (parent, rss)
}

/// The resident memory of a process and everything it started, in KB.
#[cfg(unix)]
fn tree_rss_kb(root: u32) -> u64 {
    let (parent, rss) = process_tree();
    rss.iter()
        .filter(|(pid, _)| {
            let mut p = **pid;
            for _ in 0..64 {
                if p == root {
                    return true;
                }
                match parent.get(&p) {
                    Some(&pp) if pp > 1 => p = pp,
                    _ => return false,
                }
            }
            false
        })
        .map(|(_, kb)| kb)
        .sum()
}

/// Measures a command and everything it starts, from its start to its end: its memory is looked at
/// four times a second.
#[cfg(unix)]
struct Meter {
    peak_kb: std::sync::Arc<std::sync::atomic::AtomicU64>,
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    sampler: std::thread::JoinHandle<()>,
}

#[cfg(unix)]
impl Meter {
    fn start(child: &std::process::Child) -> Meter {
        use std::sync::atomic::Ordering::Relaxed;
        let pid = child.id();
        let peak_kb = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (p, d) = (peak_kb.clone(), done.clone());
        let sampler = std::thread::spawn(move || {
            while !d.load(Relaxed) {
                p.fetch_max(tree_rss_kb(pid), Relaxed);
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        });
        Meter { peak_kb, done, sampler }
    }

    /// Once the command has ended: its CPU time in ms and peak memory in KB.
    fn stop(self) -> (Option<i64>, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        self.done.store(true, Relaxed);
        let _ = self.sampler.join();
        (children_cpu_ms(), self.peak_kb.load(Relaxed))
    }
}

/// On Windows a job object counts both.
#[cfg(windows)]
struct Meter(Option<crate::windows::Job>);

#[cfg(windows)]
impl Meter {
    fn start(child: &std::process::Child) -> Meter {
        Meter(crate::windows::Job::of(child).ok())
    }

    fn stop(self) -> (Option<i64>, u64) {
        match self.0.and_then(|j| j.usage().ok()) {
            Some((cpu, kb)) => (Some(cpu), kb),
            None => (None, 0),
        }
    }
}

/// Runs a command, measures wall time, CPU (user + sys of everything it started) and peak memory
/// (sampled), prints them and logs them in AgentFlow. Exits with the command's exit code.
pub fn time(config_path: &Path, a: TimeArgs) -> anyhow::Result<i32> {
    let client = Client::new(config_path, &a.client)?;
    let what = a.what.clone().unwrap_or_else(|| a.command.join(" ")).chars().take(200).collect::<String>();
    // A flow remote times itself: its job is its row in Timings, with the builder's wall time.
    // Measured here it'd be the client waiting (0 s CPU, 15 MB), so it only gets the --on.
    let remote = wraps_flow_remote(&a.command);
    let start = std::time::Instant::now();
    let mut cmd = std::process::Command::new(&a.command[0]);
    cmd.args(&a.command[1..]);
    if let (true, Some(on)) = (remote, &a.on) {
        cmd.env("AGENTFLOW_ON", on);
    }
    let mut child = cmd.spawn().with_context(|| format!("couldn't start {}", a.command[0]))?;
    let meter = Meter::start(&child);
    let status = child.wait()?;
    let wall_ms = start.elapsed().as_millis() as i64;
    let (cpu_ms, peak_kb) = meter.stop();
    let peak_mb = (peak_kb / 1024) as i64;
    let code = crate::sys::exit_code(status);
    eprintln!(
        "flow time: wall {}, CPU {}, peak {} (sampled), exit {code}",
        crate::times::fmt_wall(wall_ms),
        cpu_ms.map(|c| format!("{:.0} s", c as f64 / 1000.0)).unwrap_or_else(|| "?".into()),
        crate::times::fmt_mb(peak_mb),
    );
    if remote {
        eprintln!("flow time: the job is its own timing, on its page and in Timings");
        return Ok(code);
    }
    let body = serde_json::json!({"what": what, "wall_ms": wall_ms, "cpu_ms": cpu_ms, "peak_mb": peak_mb,
        "exit_code": code, "on": a.on.clone().unwrap_or_default()});
    match client.post_json("/api/timings", &body) {
        Ok(r) => eprintln!("flow time: logged on {}", r["on"].as_str().unwrap_or("?")),
        Err(e) => eprintln!("flow time: not logged: {e:#}"),
    }
    Ok(code)
}

/// Whether a command is `flow remote …`, maybe behind wrappers (`timeout 600 flow remote …`,
/// `~/.local/bin/flow remote …`).
fn wraps_flow_remote(command: &[String]) -> bool {
    command.windows(2).any(|w| std::path::Path::new(&w[0]).file_stem().is_some_and(|n| n == "flow") && w[1] == "remote")
}

pub fn remote(config_path: &Path, a: RemoteArgs) -> anyhow::Result<i32> {
    let client = Client::new(config_path, &a.client)?.with_timeout(std::time::Duration::from_secs(60));
    if !a.cancel.is_empty() {
        let mut failed = 0;
        for id in &a.cancel {
            match client.post_json(&format!("/api/remote/jobs/{id}/cancel"), &serde_json::json!({})) {
                Ok(_) => eprintln!("{}", crate::ui::ok(&format!("cancelled job #{id}"))),
                Err(e) => {
                    failed += 1;
                    eprintln!("{}", crate::ui::error(&e.context(format!("job #{id}"))));
                }
            }
        }
        return Ok(if failed == 0 { 0 } else { 1 });
    }
    crate::remote::check_command(&a.command)?;
    let dir = std::fs::canonicalize(&a.dir).with_context(|| format!("{} doesn't exist", a.dir.display()))?;
    // A snapshot of the checkout (only what the server lacks travels), for builders that connect
    // themselves; an SSH builder reads the checkout on the server's machine as before.
    let (top, subdir, up) = if a.setup {
        (dir.clone(), String::new(), None)
    } else {
        let (top, sub) = crate::snapshot::top_of(&dir)?;
        // Only a connected builder takes a snapshot; one that's offline would refuse the job
        // anyway, so nothing travels for it. An SSH builder (or an older server that doesn't
        // say) gets one only when it's a daemon.
        match crate::snapshot::target(&client, a.server.as_deref()) {
            Err(e) => {
                eprintln!("{}", crate::ui::note(&format!("· AgentFlow can't be reached ({e:#}); build here instead")));
                return Ok(75);
            }
            Ok(Some((kind, false, _))) if kind == "daemon" => {
                eprintln!("the build server is offline; build here instead");
                return Ok(75);
            }
            Ok(Some((kind, true, base))) if kind == "daemon" => {
                (top.clone(), sub, Some(crate::snapshot::upload(&client, &top, &base)?))
            }
            Ok(_) => (top, sub, None),
        }
    };
    let body = serde_json::json!({
        "name": a.name, "dir": if a.setup { dir.clone() } else { top.clone() }, "command": a.command, "fetch": a.fetch, "gpu": a.gpu,
        "server": a.server, "subdir": subdir, "setup": a.setup, "on": a.on,
        "manifest": up.as_ref().map(|u| u.manifest.clone()).unwrap_or_default(),
        "bundle": up.as_ref().map(|u| u.bundle.clone()).unwrap_or_default(),
    });
    // An SSH builder reads the checkout itself; the field stays the checkout's path.
    let body = if a.setup {
        body
    } else {
        let mut b = body;
        b["dir"] = serde_json::json!(dir);
        b
    };
    let res = match client
        .http
        .post(format!("{}/api/remote/jobs", client.base))
        .bearer_auth(&client.token)
        .json(&body)
        .send()
    {
        Ok(res) => res,
        // Not reached at all, so no job was made: building here is safe, as when the builder is
        // offline (08-8).
        Err(e) if e.is_connect() => {
            eprintln!("{}", crate::ui::note(&format!("· AgentFlow can't be reached ({e}); build here instead")));
            return Ok(75);
        }
        Err(e) => return Err(e.into()),
    };
    let status = res.status();
    let v: serde_json::Value = res.json().unwrap_or(serde_json::Value::Null);
    if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
        eprintln!(
            "{}",
            crate::ui::note(&format!("· {}", v["error"].as_str().unwrap_or("the build server is offline")))
        );
        // 78: none assigned to the project; 75: offline.
        return Ok(if v["none_picked"].as_bool() == Some(true) { 78 } else { 75 });
    }
    if !status.is_success() {
        bail!("{status}: {}", v["error"].as_str().unwrap_or("couldn't start the job"));
    }
    let id = v["id"].as_i64().context("no job id")?;
    {
        use crate::ui::{Tone, paint};
        let on = crate::ui::color(true);
        eprintln!(
            "{} on {}  {}",
            paint(Tone::Number, &format!("Job #{id}"), on),
            paint(Tone::Bold, v["server"].as_str().unwrap_or(""), on),
            paint(Tone::Dim, v["url"].as_str().unwrap_or(""), on)
        );
    }
    // Ctrl-C cancels the job there too.
    let (cancel_base, cancel_token) = (client.base.clone(), client.token.clone());
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
        if rt.block_on(tokio::signal::ctrl_c()).is_ok() {
            drop(rt);
            let _ = reqwest::blocking::Client::new()
                .post(format!("{cancel_base}/api/remote/jobs/{id}/cancel"))
                .bearer_auth(&cancel_token)
                .send();
            eprintln!("\nCancelled job #{id}.");
            std::process::exit(130);
        }
    });
    let mut after = 0u64;
    let mut last_reason = String::new();
    // AgentFlow restarting (an install) is a pause, not the end: the job runs on and AgentFlow
    // follows it again; keep asking for up to two minutes.
    let mut unreachable_since: Option<std::time::Instant> = None;
    loop {
        let o = match client.get(&format!("/api/remote/jobs/{id}/output?after={after}")) {
            Ok(o) => {
                if unreachable_since.take().is_some() {
                    eprintln!("{}", crate::ui::note("· AgentFlow is back"));
                }
                o
            }
            Err(e) => {
                let since = unreachable_since.get_or_insert_with(|| {
                    eprintln!(
                        "{}",
                        crate::ui::note(&format!("· AgentFlow isn't answering ({e:#}); the job runs on, waiting"))
                    );
                    std::time::Instant::now()
                });
                if since.elapsed() > std::time::Duration::from_secs(120) {
                    return Err(e.context("AgentFlow didn't answer for two minutes"));
                }
                std::thread::sleep(std::time::Duration::from_secs(2));
                continue;
            }
        };
        let text = o["text"].as_str().unwrap_or("");
        if !text.is_empty() {
            // The job's lines: AgentFlow's notes dimmed, warnings yellow, errors red (as on its page
            // and in `flow builder status`).
            let on = crate::ui::color(false);
            for line in text.split_inclusive('\n') {
                let bare = line.trim_end_matches('\n');
                let tone = if bare.starts_with("· ") {
                    crate::ui::Tone::Dim
                } else {
                    match crate::remote::line_severity(bare) {
                        "error" => crate::ui::Tone::Bad,
                        "warn" => crate::ui::Tone::Commit,
                        _ => crate::ui::Tone::Plain,
                    }
                };
                print!("{}{}", crate::ui::paint(tone, bare, on), &line[bare.len()..]);
            }
            std::io::Write::flush(&mut std::io::stdout())?;
        }
        after = o["next"].as_u64().unwrap_or(after);
        let state = o["state"].as_str().unwrap_or("");
        let reason = o["reason"].as_str().unwrap_or("").to_owned();
        if matches!(state, "queued" | "paused") && reason != last_reason && !reason.is_empty() {
            eprintln!("{}", crate::ui::note(&format!("· {state}: {reason}")));
        }
        last_reason = reason;
        if o["finished"].as_bool().unwrap_or(false) && text.is_empty() {
            let results: Vec<String> = o["results"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            if state == "done" && !results.is_empty() {
                let long =
                    Client::with_token(&client.base, &client.token).with_timeout(std::time::Duration::from_secs(1800));
                match crate::snapshot::fetch_results(&long, id, &top, &a.fetch, &results) {
                    Ok(got) if !got.is_empty() => {
                        eprintln!("{}", crate::ui::note(&format!("· brought back {}", got.join(", "))))
                    }
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("· couldn't bring the results back: {e:#}");
                        return Ok(1);
                    }
                }
            }
            return Ok(match state {
                "done" => 0,
                "cancelled" => 130,
                _ => o["exit_code"].as_i64().filter(|c| *c != 0 && *c != 255).unwrap_or(1) as i32,
            });
        }
        if text.is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
    }
}

#[derive(Args)]
pub struct ContributeArgs {
    #[command(flatten)]
    pub client: ClientArgs,
    /// pr (a new PR: your commits on top of their branch), issue (a new issue), comment (on one
    /// already sent, --on C-4), or commits (new commits for a PR already sent, --on C-4).
    pub kind: String,
    /// Their repository, e.g. ophymx/formulary (pr, issue).
    #[arg(long, default_value = "")]
    pub repo: String,
    /// Their branch the PR goes into (pr).
    #[arg(long, default_value = "main")]
    pub base: String,
    /// The branch name on the owner's fork (pr), e.g. center-fences.
    #[arg(long, default_value = "")]
    pub branch: String,
    /// The PR's or issue's title.
    #[arg(long, default_value = "")]
    pub title: String,
    /// The text for them (Markdown), from a file; `-` reads it from stdin.
    #[arg(long)]
    pub body_file: Option<PathBuf>,
    /// For the owner only: why, in a sentence or two.
    #[arg(long, default_value = "")]
    pub why: String,
    /// Your project's task it's for, e.g. T-88.
    #[arg(long, default_value = "")]
    pub task: String,
    /// The owner's decision that agreed to it, e.g. D-31.
    #[arg(long, default_value = "")]
    pub agreed: String,
    /// The contribution a comment or commits are for, e.g. C-4.
    #[arg(long, default_value = "")]
    pub on: String,
    /// A new version of this draft (after the owner asked for changes), e.g. C-7.
    #[arg(long, default_value = "")]
    pub revise: String,
    /// The git checkout with the commits (pr, commits): everything on top of their branch up to
    /// HEAD is sent.
    #[arg(long, default_value = ".")]
    pub dir: PathBuf,
}

/// Sends a draft for someone else's repository to the owner, who sends it (or not) from its page.
pub fn contribute(config_path: &Path, a: ContributeArgs) -> anyhow::Result<()> {
    let client = Client::new(config_path, &a.client)?.with_timeout(std::time::Duration::from_secs(10 * 60));
    let body = match &a.body_file {
        Some(p) if p.as_os_str() == "-" => {
            let mut s = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
            s
        }
        Some(p) => std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?,
        None => String::new(),
    };
    let kind = a.kind.trim();
    // The commits: everything on top of their branch (or the PR's branch on the fork), as a bundle.
    let bundle = match kind {
        "pr" | "commits" => {
            let (url, branch) = if kind == "pr" {
                if a.repo.trim().is_empty() {
                    bail!("--repo names their repository, e.g. ophymx/formulary");
                }
                (format!("https://github.com/{}.git", a.repo.trim()), a.base.trim().to_owned())
            } else {
                let on = if a.on.trim().is_empty() { a.revise.trim() } else { a.on.trim() };
                let me = client.get("/api/whoami")?;
                let slug = me["project"].as_str().context("your token isn't a project's")?.to_owned();
                let c = client.get(&format!("/api/contributions/{slug}/{on}"))?;
                let fork =
                    c["fork"].as_str().filter(|f| !f.is_empty()).context("that PR wasn't sent through AgentFlow")?;
                (format!("https://github.com/{fork}.git"), c["branch"].as_str().unwrap_or("").to_owned())
            };
            let dir = &a.dir;
            let fetch = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["fetch", "-q", "--no-tags", &url, &branch])
                .status()
                .context("running git")?;
            if !fetch.success() {
                bail!("couldn't fetch {branch} of {url}");
            }
            let base = git_out(dir, &["rev-parse", "FETCH_HEAD"]).context("no FETCH_HEAD")?;
            let count = git_out(dir, &["rev-list", "--count", &format!("{base}..HEAD")]).unwrap_or_default();
            if count == "0" || count.is_empty() {
                bail!("HEAD has no commits on top of {branch}");
            }
            let tmp = crate::snapshot::cache_tempfile()?;
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["bundle", "create", "-q"])
                .arg(tmp.path())
                .arg(format!("{base}..HEAD"))
                .status()?;
            if !ok.success() {
                bail!("git bundle failed");
            }
            use base64::Engine as _;
            println!("{count} commit(s) on top of {branch}.");
            base64::engine::general_purpose::STANDARD.encode(std::fs::read(tmp.path())?)
        }
        _ => String::new(),
    };
    let draft = serde_json::json!({
        "type": kind,
        "repo": a.repo.trim(),
        "base": a.base.trim(),
        "branch": a.branch.trim(),
        "title": a.title.trim(),
        "body": body,
        "why": a.why.trim(),
        "task": a.task.trim(),
        "agreed": a.agreed.trim(),
        "on": a.on.trim(),
        "revise": a.revise.trim(),
        "bundle": bundle,
    });
    let res = client.post_json("/api/contributions", &draft)?;
    println!(
        "Draft {} is waiting for the owner: {}
Nothing is posted until they press Send; their Send, \"Ask for changes\" or Drop reaches you like any other news.",
        res["id"].as_str().unwrap_or(""),
        res["url"].as_str().unwrap_or("")
    );
    Ok(())
}

/// Uploads a screenshot to the project's Screenshots.
pub fn screenshot(config_path: &Path, a: ScreenshotArgs) -> anyhow::Result<()> {
    let client = Client::new(config_path, &a.client)?.with_timeout(std::time::Duration::from_secs(120));
    let file = std::fs::File::open(&a.file).with_context(|| format!("opening {}", a.file.display()))?;
    let query = query_pairs(&[
        ("name", a.name.clone()),
        ("category", a.category.clone()),
        ("description", a.description.clone()),
        ("record", a.record.clone().unwrap_or_default()),
        ("design_url", a.design_url.clone().unwrap_or_default()),
        ("state", a.state.clone().unwrap_or_default()),
        ("project", a.project.clone().unwrap_or_default()),
    ]);
    let res = client.post_file(&format!("/api/screenshots?{query}"), file)?;
    println!("Uploaded as {}: {}", res["id"].as_str().unwrap_or(""), res["url"].as_str().unwrap_or(""));
    Ok(())
}

fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn query_pairs(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{k}={}", url_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

pub fn publish(config_path: &Path, a: PublishArgs) -> anyhow::Result<()> {
    let client = Client::new(config_path, &a.client)?.with_timeout(std::time::Duration::from_secs(30 * 60));
    if !a.path.exists() {
        bail!("{} doesn't exist", a.path.display());
    }
    let (commit, branch) = match &a.checkout {
        Some(dir) => (
            git_out(dir, &["rev-parse", "--short=7", "HEAD"]).context("the checkout isn't a git repository")?,
            git_out(dir, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default(),
        ),
        None => (a.commit.clone().unwrap_or_default(), a.branch.clone().unwrap_or_default()),
    };
    crate::builds::check_summary(&a.summary)?;
    // Pack next to the user's cache, not in /tmp: builds are big and /tmp is small here.
    let cache = expand_home("~/.cache/agentflow");
    std::fs::create_dir_all(&cache)?;
    let mut tmp = tempfile::NamedTempFile::new_in(&cache)?;
    crate::builds::pack(&a.path, tmp.as_file_mut())?;
    let file = tmp.reopen()?;
    let query = query_pairs(&[
        ("product", a.product.clone()),
        ("summary", a.summary.clone()),
        ("commit", commit),
        ("branch", branch),
        ("entry", a.entry.clone().unwrap_or_default()),
        ("tag", a.tag.clone().unwrap_or_default()),
        ("features", if a.features.is_empty() { String::new() } else { serde_json::to_string(&a.features)? }),
        ("platform", a.platform.clone().unwrap_or_default()),
        ("needs", if a.needs.is_empty() { String::new() } else { serde_json::to_string(&a.needs)? }),
        ("built_at", a.built_at.clone().unwrap_or_default()),
        ("number", a.number.map(|n| n.to_string()).unwrap_or_default()),
    ]);
    // Everything the server would refuse is asked first, its disk included: no need to send up to
    // 2 GB for that.
    let size = file.metadata()?.len();
    client.post_json(&format!("/api/builds?{query}&check=true&size={size}"), &serde_json::json!({}))?;
    let res = client.post_file(&format!("/api/builds?{query}"), file)?;
    println!(
        "Published {} as #{} ({}). The owner runs it with: {}",
        a.product,
        res["number"],
        res["name"].as_str().unwrap_or(""),
        res["run"].as_str().unwrap_or("")
    );
    Ok(())
}

#[derive(Args)]
pub struct RunArgs {
    #[command(flatten)]
    pub client: ClientArgs,
    /// The product; leave out to list them.
    pub product: Option<String>,
    /// A build's number or part of its name, or "list". The newest if left out.
    pub build: Option<String>,
    /// Arguments for the app (after --).
    #[arg(last = true)]
    pub args: Vec<String>,
}

/// A build's line, as viber-run printed it: number, date, topic (branch), commit.
fn build_fields(b: &serde_json::Value) -> (String, String, String, String) {
    let number = format!("#{}", b["number"]);
    // "2026-11-12T10:28:00Z" → "2026-11-12 10:28"
    let date = b["published"].as_str().unwrap_or("").replace('T', " ").chars().take(16).collect::<String>();
    let topic = b["branch"].as_str().unwrap_or("").to_owned();
    let commit = b["commit"].as_str().unwrap_or("").chars().take(7).collect::<String>();
    (number, date, topic, commit)
}

pub fn run(config_path: &Path, a: RunArgs) -> anyhow::Result<()> {
    use crate::ui::{Tone, fit, paint, wrap};
    let on = crate::ui::color(false);
    let client = Client::new(config_path, &a.client)?.with_timeout(std::time::Duration::from_secs(30 * 60));
    let Some(product) = a.product else {
        let list = client.get("/api/builds")?;
        let products = list["products"].as_array().cloned().unwrap_or_default();
        if products.is_empty() {
            println!("No builds on {} yet.", client.base);
            return Ok(());
        }
        let host = client.base.trim_start_matches("https://").trim_start_matches("http://");
        println!("{}\n", paint(Tone::Bold, &format!("Products on {host}"), on));
        for p in products {
            let name = format!("{:<13}", p["product"].as_str().unwrap_or(""));
            let n = p["builds"].as_i64().unwrap_or(0);
            let count = format!("{n:>2} build{}", if n == 1 { " " } else { "s" });
            let (number, date, topic, commit) = build_fields(&p["latest"]);
            println!(
                "{}",
                fit(
                    "  ",
                    16,
                    &[
                        (Tone::Bold, &name),
                        (Tone::Dim, &count),
                        (Tone::Plain, "newest"),
                        (Tone::Number, &number),
                        (Tone::Dim, &date),
                        (Tone::Topic, &topic),
                        (Tone::Commit, &commit)
                    ],
                    on
                )
            );
            let summary = p["latest"]["summary"].as_str().unwrap_or("");
            if !summary.is_empty() {
                println!("{}", wrap(16, Tone::Dim, summary, on));
            }
        }
        println!(
            "\n{}        starts the newest\n{}   shows its builds",
            paint(Tone::Bold, "flow run <product>", on),
            paint(Tone::Bold, "flow run <product> list", on)
        );
        return Ok(());
    };
    crate::builds::check_product(&product)?;
    let all = client.get(&format!("/api/builds/{product}"))?["builds"].as_array().cloned().unwrap_or_default();
    if all.is_empty() {
        bail!("{product} has no builds");
    }
    // Only builds for this machine (a Windows exe is a download on its page).
    let here = crate::builds::this_platform();
    let for_here = |b: &serde_json::Value| b["platform"].as_str().unwrap_or(crate::builds::DEFAULT_PLATFORM) == here;
    if let Some(n) = a.build.as_deref().and_then(build_number)
        && let Some(b) = all.iter().find(|b| b["number"].as_i64() == Some(n))
        && !for_here(b)
    {
        bail!(
            "#{} is for {}, not this machine ({here}); download it from its page: {}",
            b["number"],
            b["platform"].as_str().unwrap_or("?"),
            b["page"].as_str().unwrap_or("")
        );
    }
    let builds: Vec<serde_json::Value> = all.iter().filter(|b| for_here(b)).cloned().collect();
    if builds.is_empty() {
        bail!("{product} has no builds for {here}");
    }
    let cache_root = expand_home("~/.local/share/agentflow/builds").join(&product);
    if a.build.as_deref() == Some("list") {
        let last = std::fs::read_to_string(cache_root.join(".last")).unwrap_or_default();
        println!("{}\n", paint(Tone::Bold, &format!("{product} builds, newest first"), on));
        for b in &builds {
            let name = b["name"].as_str().unwrap_or("");
            let (mark, tone) = if name == last.trim() {
                (" ●", Tone::Good)
            } else if cached_build(&cache_root.join(name), b["number"].as_i64().unwrap_or(0)).is_some() {
                (" ✓", Tone::Dim)
            } else {
                ("  ", Tone::Plain)
            };
            let (number, date, topic, commit) = build_fields(b);
            let number = format!("{number:>5}");
            println!(
                "{}",
                fit(
                    "",
                    10,
                    &[
                        (tone, mark),
                        (Tone::Number, &number),
                        (Tone::Dim, &date),
                        (Tone::Topic, &topic),
                        (Tone::Commit, &commit)
                    ],
                    on
                )
            );
            let summary = b["summary"].as_str().unwrap_or("");
            if !summary.is_empty() {
                println!("{}", wrap(10, Tone::Dim, summary, on));
            }
        }
        println!(
            "\n{} started last   {} already here\n{} starts one",
            paint(Tone::Good, "●", on),
            paint(Tone::Dim, "✓", on),
            paint(Tone::Bold, &format!("flow run {product} <number>"), on)
        );
        return Ok(());
    }
    let Some(pick) = pick_build(&builds, a.build.as_deref()) else {
        let want = a.build.as_deref().unwrap_or("");
        let newest = all.iter().filter_map(|b| b["number"].as_i64()).max().unwrap_or(0);
        match build_number(want) {
            Some(n) if n > newest => bail!("no build #{n} of {product} yet; the newest is #{newest}"),
            Some(n) => bail!("{product} has no build #{n}; flow run {product} list shows them"),
            None => bail!("no build of {product} matches {want:?}; flow run {product} list shows them"),
        }
    };
    let number = pick["number"].as_i64().unwrap_or(0);
    let name = pick["name"].as_str().unwrap_or("").to_owned();
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        bail!("the server sent an odd build name");
    }
    let dir = cache_root.join(&name);
    let manifest = match cached_build(&dir, number) {
        Some(m) => m,
        None => {
            let on_err = crate::ui::color(true);
            eprintln!(
                "{} Fetching {} {}",
                paint(Tone::Number, "↓", on_err),
                paint(Tone::Bold, &product, on_err),
                paint(Tone::Number, &format!("#{number}"), on_err)
            );
            let detail = client.get(&format!("/api/builds/{product}/{number}"))?;
            let manifest = crate::builds::Manifest {
                files: serde_json::from_value(detail["files"].clone()).context("the build's file list")?,
                total: 0,
            };
            for f in &manifest.files {
                crate::builds::safe_relative(Path::new(&f.path))?;
            }
            std::fs::create_dir_all(&cache_root)?;
            let tmp = tempfile::NamedTempFile::new_in(&cache_root)?;
            client.download(&format!("/api/builds/{product}/{number}/archive"), tmp.path())?;
            let staging = tempfile::tempdir_in(&cache_root)?;
            crate::builds::unpack_verified(std::fs::File::open(tmp.path())?, staging.path(), &manifest)?;
            let mut verified = serde_json::to_value(&manifest)?;
            verified["number"] = number.into();
            std::fs::write(staging.path().join(".verified"), serde_json::to_vec(&verified)?)?;
            let staged = staging.keep();
            if dir.exists() {
                std::fs::remove_dir_all(&dir)?;
            }
            if let Err(e) = std::fs::rename(&staged, &dir) {
                let _ = std::fs::remove_dir_all(&staged);
                // Another `flow run` of the same build may have finished first; that's fine.
                if !dir.join(".verified").exists() {
                    return Err(anyhow::anyhow!("keeping the build in {}: {e}", dir.display()));
                }
            }
            manifest
        }
    };
    let path = crate::builds::entry_path(&dir, &manifest, pick["entry"].as_str().unwrap_or(""))?;
    let on_err = crate::ui::color(true);
    let (num, date, topic, commit) = build_fields(pick);
    eprintln!(
        "{}",
        fit(
            "",
            2,
            &[
                (Tone::Good, "▶"),
                (Tone::Bold, &product),
                (Tone::Number, &num),
                (Tone::Dim, &date),
                (Tone::Topic, &topic),
                (Tone::Commit, &commit)
            ],
            on_err
        )
    );
    let summary = pick["summary"].as_str().unwrap_or("");
    if !summary.is_empty() {
        eprintln!("{}", wrap(2, Tone::Plain, summary, on_err));
    }
    // The one started last, marked ● in the list; started now, so the sweep keeps it among the
    // latest.
    let _ = std::fs::write(cache_root.join(".last"), &name);
    let _ = std::fs::File::open(&dir).and_then(|f| f.set_modified(std::time::SystemTime::now()));
    sweep_builds(&cache_root, &name);
    let err = crate::sys::exec(std::process::Command::new(&path).args(&a.args).current_dir(&dir));
    Err(anyhow::anyhow!("starting {}: {err}", path.display()))
}

/// Which build `flow run <product> [build]` starts, of the builds for this machine (newest first):
/// the newest, the one with that number, or the newest whose name holds the text. A number is
/// only a number: names hold the date and time ("2026-11-06-1028-…"), so "28" started #9 while
/// #28 didn't exist yet (T-234).
fn pick_build<'a>(builds: &'a [serde_json::Value], want: Option<&str>) -> Option<&'a serde_json::Value> {
    match want {
        None => builds.first(),
        Some(want) => match build_number(want) {
            Some(n) => builds.iter().find(|b| b["number"].as_i64() == Some(n)),
            None => builds.iter().find(|b| b["name"].as_str().is_some_and(|name| name.contains(want))),
        },
    }
}

/// "28" or "#28": a build's number.
fn build_number(want: &str) -> Option<i64> {
    let digits = want.strip_prefix('#').unwrap_or(want);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// A build an earlier `flow run` kept, if it's this one: the manifest it was checked against
/// (".verified"), fetched as this number. A name a withdrawn build freed can come back on a new
/// build (07-10), so the name alone doesn't say; a build kept before the number was written down
/// is fetched again.
fn cached_build(dir: &Path, number: i64) -> Option<crate::builds::Manifest> {
    #[derive(serde::Deserialize)]
    struct Kept {
        #[serde(flatten)]
        manifest: crate::builds::Manifest,
        number: Option<i64>,
    }
    let kept: Kept = serde_json::from_slice(&std::fs::read(dir.join(".verified")).ok()?).ok()?;
    (kept.number == Some(number)).then_some(kept.manifest)
}

/// How many builds of a product `flow run` keeps: those started (or fetched) last.
const KEEP_BUILDS: usize = 5;

/// Removes the builds of a product started longest ago, past the last [`KEEP_BUILDS`] (`keep`,
/// the one starting now, among them), and what an interrupted download left (`.tmp…`, an hour
/// old). They are a cache: a build that's gone is fetched again (08-9).
fn sweep_builds(cache_root: &Path, keep: &str) {
    let Ok(entries) = std::fs::read_dir(cache_root) else { return };
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let mut builds = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(md) = e.metadata() else { continue };
        let modified = md.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if name.starts_with(".tmp") {
            if modified < hour_ago {
                let _ = if md.is_dir() { std::fs::remove_dir_all(e.path()) } else { std::fs::remove_file(e.path()) };
            }
        } else if md.is_dir() && !name.starts_with('.') && name != keep {
            builds.push((modified, e.path()));
        }
    }
    builds.sort_by_key(|b| std::cmp::Reverse(b.0));
    for (_, path) in builds.into_iter().skip(KEEP_BUILDS - 1) {
        let _ = std::fs::remove_dir_all(path);
    }
}

#[cfg(test)]
mod tests {
    use super::wraps_flow_remote;

    #[test]
    fn flow_time_knows_a_flow_remote() {
        let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert!(wraps_flow_remote(&v("flow remote --name x -- cargo test")));
        assert!(wraps_flow_remote(&v("timeout 900 /home/a/.local/bin/flow remote --name x -- true")));
        assert!(!wraps_flow_remote(&v("cargo build --release")));
        assert!(!wraps_flow_remote(&v("flow publish remote")));
    }

    use super::*;

    /// 08-8: a killed command's code says so.
    #[test]
    fn a_killed_command_exits_with_its_signal() {
        let run = |script: &str| {
            crate::sys::exit_code(std::process::Command::new("sh").args(["-c", script]).status().unwrap())
        };
        assert_eq!(run("kill -9 $$"), 137);
        assert_eq!(run("exit 3"), 3);
    }

    /// T-234: `flow run lituus 28` before #28 existed started #9, whose name holds "1028".
    #[test]
    fn a_number_picks_a_build_by_number_only() {
        let builds = [
            serde_json::json!({"number": 27, "name": "2026-11-29-0910-main-0a1b2c3"}),
            serde_json::json!({"number": 9, "name": "2026-11-06-1028-ux-keyboard-4d5e6f7"}),
            serde_json::json!({"number": 5, "name": "2026-11-03-1500-main-a28b9c0"}),
        ];
        assert_eq!(pick_build(&builds, None).unwrap()["number"], 27, "the newest");
        assert_eq!(pick_build(&builds, Some("27")).unwrap()["number"], 27);
        assert_eq!(pick_build(&builds, Some("#9")).unwrap()["number"], 9);
        assert_eq!(pick_build(&builds, Some("ux-keyboard")).unwrap()["number"], 9, "names still match by text");
        assert_eq!(pick_build(&builds, Some("a28b")).unwrap()["number"], 5);
        assert_eq!(pick_build(&builds, Some("28")).map(|b| b["number"].clone()), None, "there is no build #28");
        assert_eq!(pick_build(&builds, Some("#28")).map(|b| b["number"].clone()), None);
    }

    /// 07-10: a kept build counts only as the number it was fetched as.
    #[test]
    fn a_kept_build_is_used_only_for_its_own_number() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = serde_json::json!({"files": [], "total": 0});
        std::fs::write(dir.path().join(".verified"), manifest.to_string()).unwrap();
        assert!(cached_build(dir.path(), 3).is_none(), "kept before numbers were written down");
        let mut kept = manifest.clone();
        kept["number"] = 3.into();
        std::fs::write(dir.path().join(".verified"), kept.to_string()).unwrap();
        assert!(cached_build(dir.path(), 3).is_some());
        assert!(cached_build(dir.path(), 4).is_none(), "another build under the same name");
    }

    /// 08-9: the builds started last stay, the rest go, and so do old partial downloads.
    #[test]
    fn flow_run_keeps_the_latest_builds() {
        let root = tempfile::tempdir().unwrap();
        let now = std::time::SystemTime::now();
        let at = |path: &Path, ago_s: u64| {
            let t = now - std::time::Duration::from_secs(ago_s);
            std::fs::File::open(path).unwrap().set_modified(t).unwrap();
        };
        for i in 0..8u64 {
            let d = root.path().join(format!("b{i}"));
            std::fs::create_dir(&d).unwrap();
            at(&d, 100 * i);
        }
        // The one starting now was started long ago before.
        at(&root.path().join("b7"), 10_000);
        std::fs::write(root.path().join(".last"), "b7").unwrap();
        std::fs::write(root.path().join(".tmpOLD"), "half a build").unwrap();
        at(&root.path().join(".tmpOLD"), 7200);
        std::fs::create_dir(root.path().join(".tmpNEW")).unwrap();
        sweep_builds(root.path(), "b7");
        let mut left: Vec<String> =
            std::fs::read_dir(root.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into()).collect();
        left.sort();
        assert_eq!(left, [".last", ".tmpNEW", "b0", "b1", "b2", "b3", "b7"]);
    }

    /// T-182: the hooks give `flow` 15 seconds (onboard.rs, "timeout": 15). A server that takes the
    /// connection and never answers must fail well inside that, so "AgentFlow is unreachable"
    /// still reaches the agent.
    #[test]
    fn a_silent_server_fails_inside_the_hooks_time() {
        // Takes the connection (the kernel's backlog does) and never answers.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("t.token");
        std::fs::write(&token, "af_prj_x\n").unwrap();
        let args =
            ClientArgs { url: Some(format!("http://{}", silent.local_addr().unwrap())), token_file: Some(token) };
        let started = std::time::Instant::now();
        let res = Client::for_hook(&dir.path().join("none.toml"), &args).unwrap().get("/api/news");
        let took = started.elapsed();
        assert!(res.is_err());
        assert!(took < std::time::Duration::from_secs(12), "flow waited {took:?}; the hook is ended at 15 s");
    }
}
