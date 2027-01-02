//! `flow api`: an agent's external APIs (D-339, D-340) from a terminal: which it may call, asking
//! the owner for one, and calling one without writing AgentFlow's token into a curl command.

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::{Args, Subcommand};
use serde_json::Value;

use crate::cli::{Client, ClientArgs};

#[derive(Args)]
pub struct ApiArgs {
    #[command(flatten)]
    pub client: ClientArgs,
    #[command(subcommand)]
    pub what: Option<ApiCommand>,
}

#[derive(Subcommand)]
pub enum ApiCommand {
    /// The external APIs your project may call, how, and the owner's rules for each (the default).
    List,
    /// Ask the owner for one: `flow api ask elevenlabs "Narration for the first video"`.
    Ask {
        /// Its name, as `flow api list` shows it.
        name: String,
        /// What you need it for: the owner decides by it.
        reason: String,
    },
    /// Call one: `flow api call elevenlabs /v1/voices`, or with data
    /// `flow api call openai /v1/images/generations -d @request.json -o answer.json`.
    /// Prints the answer; exits with 1 when the service or AgentFlow refused.
    Call {
        name: String,
        /// The path at the service, with its query: "/v1/voices?page_size=5".
        path: String,
        /// GET, or POST with data.
        #[arg(short = 'X', long)]
        method: Option<String>,
        /// What to send: text, `@file`, or `@-` for stdin. Goes as JSON unless -H says otherwise.
        #[arg(short, long)]
        data: Option<String>,
        /// A header for the service: "anthropic-version: 2023-06-01".
        #[arg(short = 'H', long = "header")]
        headers: Vec<String>,
        /// Save the answer in this file (audio, images).
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
}

pub fn run(config_path: &Path, a: ApiArgs) -> anyhow::Result<i32> {
    let client = Client::new(config_path, &a.client)?;
    match a.what.unwrap_or(ApiCommand::List) {
        ApiCommand::List => print!("{}", list_text(&client.get("/api/external-apis")?)),
        ApiCommand::Ask { name, reason } => {
            check_name(&name)?;
            let r = client
                .post_json(&format!("/api/external-apis/{name}/ask"), &serde_json::json!({ "reason": reason }))?;
            println!("{}", crate::ui::ok(&format!("asked for {name}. {}", r["next"].as_str().unwrap_or(""))));
        }
        ApiCommand::Call { name, path, method, data, headers, out } => {
            check_name(&name)?;
            return call(client, &name, &path, method, data, &headers, out.as_deref());
        }
    }
    Ok(0)
}

fn check_name(name: &str) -> anyhow::Result<()> {
    crate::extapis::check_name(name).map_err(|_| anyhow::anyhow!("{name:?} isn't an API's name; flow api lists them"))
}

fn call(
    client: Client,
    name: &str,
    path: &str,
    method: Option<String>,
    data: Option<String>,
    headers: &[String],
    out: Option<&Path>,
) -> anyhow::Result<i32> {
    // Generating audio or images may take minutes.
    let client = client.with_timeout(std::time::Duration::from_secs(30 * 60));
    let body = data
        .map(|d| -> anyhow::Result<Vec<u8>> {
            Ok(match d.strip_prefix('@') {
                Some("-") => {
                    let mut b = Vec::new();
                    std::io::stdin().read_to_end(&mut b)?;
                    b
                }
                Some(file) => std::fs::read(file).with_context(|| format!("reading {file}"))?,
                None => d.into_bytes(),
            })
        })
        .transpose()?;
    let method = method.unwrap_or_else(|| if body.is_some() { "POST" } else { "GET" }.into()).to_uppercase();
    let method = reqwest::Method::from_bytes(method.as_bytes()).context("the method")?;
    let slash = if path.starts_with('/') { "" } else { "/" };
    let mut req =
        client.http.request(method, format!("{}/ext/{name}{slash}{path}", client.base)).bearer_auth(&client.token);
    let mut typed = false;
    for h in headers {
        let Some((k, v)) = h.split_once(':') else { bail!("-H takes \"name: value\", not {h:?}") };
        typed |= k.trim().eq_ignore_ascii_case("content-type");
        req = req.header(k.trim(), v.trim());
    }
    if let Some(b) = body {
        if !typed {
            req = req.header("content-type", "application/json");
        }
        req = req.body(b);
    }
    let mut res = req.send()?;
    let status = res.status();
    if res.headers().contains_key("x-agentflow-refused") {
        let v: Value = res.json().unwrap_or_default();
        bail!("{}", v["error"].as_str().unwrap_or("AgentFlow refused the call"));
    }
    let text = |k: &str| res.headers().get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
    let kind = text("content-type");
    // An error's text isn't the audio that was asked for: it goes to the terminal.
    match out.filter(|_| status.is_success()) {
        Some(file) => {
            let mut f = std::fs::File::create(file).with_context(|| format!("making {}", file.display()))?;
            let n = res.copy_to(&mut f)?;
            eprintln!("{}", crate::ui::ok(&format!("{} ({kind}, {})", file.display(), crate::notes::size(n as i64))));
        }
        None => {
            let words = kind.starts_with("text/") || kind.contains("json") || kind.contains("xml") || kind.is_empty();
            if !words && status.is_success() && std::io::stdout().is_terminal() {
                bail!("the answer is {kind}: save it with --out <file>");
            }
            let mut o = std::io::stdout().lock();
            res.copy_to(&mut o)?;
            o.flush()?;
        }
    }
    if !status.is_success() {
        eprintln!("\n{name} answered {status}");
        return Ok(1);
    }
    Ok(0)
}

fn list_text(v: &Value) -> String {
    use std::fmt::Write;
    let s = |v: &Value, k: &str| v[k].as_str().unwrap_or("").to_owned();
    let mut out = String::new();
    for a in v["yours"].as_array().into_iter().flatten() {
        let _ = writeln!(out, "{} ({}): {}", s(a, "name"), s(a, "title"), s(a, "state"));
        let _ = writeln!(out, "  call     {}/… in place of {}/…", s(a, "call"), s(a, "in_place_of"));
        if !s(a, "rules").is_empty() {
            let _ = writeln!(out, "  rules    {}", s(a, "rules").replace('\n', "\n           "));
        }
        let paths: Vec<&str> = a["allowed_paths"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if !paths.is_empty() {
            let _ = writeln!(out, "  paths    {}", paths.join(", "));
        }
        let today = a["calls_today"].as_i64().unwrap_or(0);
        let of = a["calls_a_day"].as_i64().map(|n| format!(" of {n}")).unwrap_or_default();
        let _ = writeln!(out, "  today    {today}{of} calls");
    }
    let others: Vec<String> = v["others"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| format!("{}{}", s(a, "name"), if a["asked"] == true { " (asked)" } else { "" }))
        .collect();
    if !others.is_empty() {
        let _ = writeln!(out, "To ask the owner for (flow api ask <name> \"why\"): {}", others.join(", "));
    }
    if out.is_empty() {
        out.push_str("No external APIs yet: the owner adds them in Settings › External APIs.\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_says_how_to_call_and_the_rules() {
        let t = list_text(&serde_json::json!({
            "yours": [{"name": "elevenlabs", "title": "ElevenLabs", "state": "ready", "call": "https://flow.x/ext/elevenlabs",
                "in_place_of": "https://api.elevenlabs.io", "rules": "Ask first.", "allowed_paths": ["/v1/voices"],
                "calls_today": 3, "calls_a_day": 50}],
            "others": [{"name": "openai", "title": "OpenAI", "asked": true}]}));
        for part in [
            "elevenlabs (ElevenLabs): ready",
            "https://flow.x/ext/elevenlabs/… in place of https://api.elevenlabs.io/…",
            "Ask first.",
            "3 of 50 calls",
            "openai (asked)",
        ] {
            assert!(t.contains(part), "{part}: {t}");
        }
        assert!(list_text(&Value::Null).starts_with("No external APIs yet"));
    }
}
