//! End-to-end tests of the HTTP layer: a real server on a random local port, real requests.
//!
//! The tests are split by area, one file each; this file holds the test server and the helpers they share.

use std::net::SocketAddr;

use reqwest::StatusCode;
use reqwest::header::{ACCEPT, CONTENT_TYPE, COOKIE, LOCATION, ORIGIN, SET_COOKIE};
use serde_json::{Value, json};

use super::*;
use crate::auth::TokenKind;
use crate::q;

mod access;
mod accounts;
mod build_jobs;
mod documents;
mod external_apis;
mod library;
mod log_page;
mod plan_usage;
mod planning;
mod project_pages;
mod pull_requests;
mod test_builds;

pub struct TestServer {
    pub base: String,
    pub db: Db,
    pub http: reqwest::Client,
    pub github: std::sync::Arc<crate::github::fake::FakeGitHub>,
    /// Stands in for GitHub when the owner sends a draft.
    pub poster: std::sync::Arc<crate::outgoing::fake::FakePoster>,
    pub state: AppState,
    _data: tempfile::TempDir,
}

impl TestServer {
    pub async fn start() -> Self {
        Self::start_with(|_, _| {}).await
    }

    /// With changes to the config (given the test's data folder).
    pub async fn start_with(tweak: impl FnOnce(&mut Config, &std::path::Path)) -> Self {
        // `AGENTFLOW_TEST_LOG=warn` (or any filter) shows the server's log with a failing test's
        // output: what a page answered "it's in the server log" for.
        if let Ok(filter) = std::env::var("AGENTFLOW_TEST_LOG") {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
                .with_test_writer()
                .try_init();
        }
        let db = Db::open_memory();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Builds and keys go to a folder of the test's own, never the real data directory.
        let data = tempfile::tempdir().unwrap();
        // A handbook of the test's own, brought in from an old checkout like at a first start.
        let handbook = data.path().join("ai-handbook");
        std::fs::create_dir(&handbook).unwrap();
        std::fs::write(handbook.join("MACHINE.md"), "# MACHINE\n\nThe server.\n\n## Ports\n\nUse 10.0.8.1.\n").unwrap();
        {
            let (h, d) = (handbook.clone(), data.path().to_owned());
            db.run(async move |c| {
                crate::handbook::import(c, &h).await?;
                crate::handbook::mirror(c, &d).await
            })
            .await
            .unwrap();
        }
        let config = Config {
            listen: addr,
            public_url: format!("http://{addr}"),
            data_dir: data.path().display().to_string(),
            handbook_dir: handbook.display().to_string(),
            build_free_gb: 0,
            transcripts_dir: data.path().join("transcripts").display().to_string(),
            // "GitHub" is a folder of bare repositories.
            git_host: format!("file://{}", data.path().join("gh").display()),
            // Never GitHub's releases: a test built from a tag would fetch them.
            releases_url: String::new(),
            ..Config::default()
        };
        let mut config = config;
        tweak(&mut config, data.path());
        let github = std::sync::Arc::new(crate::github::fake::FakeGitHub::default());
        let mut state = AppState::new(db.clone(), config, crate::push::Vapid::random(), github.clone());
        let poster = std::sync::Arc::new(crate::outgoing::fake::FakePoster::default());
        state.poster = poster.clone();
        let app = router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        Self { base: format!("http://{addr}"), db, http, github, poster, state, _data: data }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    pub async fn token(&self, kind: TokenKind, project: Option<&str>) -> String {
        let project = project.map(str::to_owned);
        self.db
            .run(async move |c| {
                if let Some(p) = &project
                    && crate::projects::get(c, p).await?.is_none()
                {
                    crate::projects::create(c, p, p, "test").await?;
                }
                Ok(auth::create_token(c, kind, "test", project.as_deref()).await?.1)
            })
            .await
            .unwrap()
    }

    /// Signs in through a one-time link and returns the session cookie.
    /// The admin, with a profile, made the first time it's asked for.
    pub async fn admin(&self) -> i64 {
        self.db
            .run(async |c| {
                if let Some(a) = crate::people::admin(c).await? {
                    return Ok(a.id);
                }
                let id = crate::people::create(c, true, None, webauthn_rs::prelude::Uuid::new_v4()).await?;
                q!("UPDATE people SET username = 'giosuel', email = 'me@giosuel.ch', icon = 'owl' WHERE id = ?1", id)
                    .exec(c)
                    .await?;
                Ok(id)
            })
            .await
            .unwrap()
    }

    /// Signs the admin in through a one-time link and returns the session cookie.
    pub async fn owner_cookie(&self) -> String {
        let admin = self.admin().await;
        self.cookie_for(admin).await
    }

    /// Signs a person in through a one-time link and returns the session cookie.
    pub async fn cookie_for(&self, person: i64) -> String {
        let link = self
            .db
            .run(async move |c| {
                auth::create_login_link(c, auth::purpose::SIGNIN, Some(person), None, auth::LINK_MINUTES).await
            })
            .await
            .unwrap();
        let res =
            self.http.post(self.url(&format!("/login/link/{link}"))).header(ORIGIN, &self.base).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let cookie = res.headers()[SET_COOKIE].to_str().unwrap();
        cookie.split(';').next().unwrap().to_owned()
    }

    pub async fn log_summaries(&self) -> Vec<String> {
        self.db
            .run(async |c| {
                let rows = q!("SELECT summary FROM log ORDER BY seq")
                    .col::<String>(c)
                    .await
                    .map(|v| v.into_iter().map(anyhow::Ok))?;
                rows.collect::<Result<Vec<_>, _>>()
            })
            .await
            .unwrap()
    }
}

/// Sends one JSON-RPC message to /mcp and returns the JSON response (from JSON or an SSE body).
pub async fn mcp_call(
    s: &TestServer,
    token: &str,
    session: Option<&str>,
    body: Value,
) -> (Option<String>, Option<Value>) {
    let mut req = s
        .http
        .post(s.url("/mcp"))
        .bearer_auth(token)
        .header(ACCEPT, "application/json, text/event-stream")
        .header(CONTENT_TYPE, "application/json")
        .header("host", "localhost")
        .json(&body);
    if let Some(id) = session {
        req = req.header("mcp-session-id", id).header("mcp-protocol-version", "2025-06-18");
    }
    let res = req.send().await.unwrap();
    assert!(res.status().is_success(), "MCP {} -> {}", body["method"], res.status());
    let session = res.headers().get("mcp-session-id").map(|v| v.to_str().unwrap().to_owned());
    let text = res.text().await.unwrap();
    let json = text
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .find(|v| v.get("id").is_some())
        .or_else(|| serde_json::from_str(&text).ok());
    (session, json)
}

/// Opens an MCP session and returns its id.
pub async fn mcp_session(s: &TestServer, token: &str) -> String {
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}});
    let (session, res) = mcp_call(s, token, None, init).await;
    assert_eq!(res.unwrap()["result"]["serverInfo"]["name"], "agentflow");
    let session = session.expect("session id");
    mcp_call(s, token, Some(&session), json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await;
    session
}

/// Calls a tool and returns its parsed JSON text (or the error text as a string value).
pub async fn mcp_tool(s: &TestServer, token: &str, session: &str, name: &str, args: Value) -> (bool, Value) {
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": name, "arguments": args}});
    let (_, res) = mcp_call(s, token, Some(session), call).await;
    let res = res.expect("a response");
    if let Some(err) = res.get("error") {
        return (false, err.clone());
    }
    let result = &res["result"];
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    let is_error = result["isError"].as_bool().unwrap_or(false);
    (!is_error, serde_json::from_str(text).unwrap_or(Value::String(text.to_owned())))
}

async fn owner_page(s: &TestServer, cookie: &str, path: &str) -> String {
    s.http.get(s.url(path)).header(COOKIE, cookie).send().await.unwrap().text().await.unwrap()
}

/// Plan's link to the step the board shows: its picked row in the step list (D-219, D-308).
fn step_bar_link(html: &str) -> String {
    // The list has a header like Milestones' (the owner, 2026-12-07).
    assert!(html.contains(r#"<div class="card-head srail-head"><h2 id="steps-h">Steps</h2>"#), "{html}");
    let row = html.find(r#"<a class="srail-row"#).expect("a step list");
    let on = html[row..].find(r#" on" href=""#).expect("a picked step") + row + r#" on" href=""#.len();
    html[on..].split('"').next().unwrap().to_owned()
}

/// Waits (up to 10 s) until each PR's record is in `state`, for work that runs after a redirect.
async fn wait_for_records(s: &TestServer, slug: &str, numbers: &[i64], state: &str) {
    for _ in 0..200 {
        let (slug, numbers, want) = (slug.to_owned(), numbers.to_vec(), state.to_owned());
        let all = s
            .state
            .db
            .run(async move |c| {
                let p = crate::projects::require(c, &slug).await?;
                let mut all = true;
                for n in numbers {
                    let st: String =
                        q!("SELECT state FROM records WHERE project_id = ?1 AND kind = 'pr' AND number = ?2", p.id, n)
                            .one(c)
                            .await?;
                    all &= st == want;
                }
                anyhow::Ok(all)
            })
            .await
            // The tests' in-memory database shares its cache: a read that meets the merge's write
            // fails at once ("table is locked") instead of waiting. Not yet, then.
            .unwrap_or(false);
        if all {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("PRs {numbers:?} of {slug} never became {state}");
}

/// Writes a Log entry by the owner, and returns its seq.
async fn log_entry(s: &TestServer, action: crate::activity::Action, summary: &str) -> i64 {
    let summary = summary.to_owned();
    s.db.run(async move |c| {
        let owner = crate::auth::Actor::Owner {
            session_id: 1,
            method: "passkey".into(),
            person: 1,
            admin: true,
            ready: true,
            name: "giosuel".into(),
        };
        let e = crate::activity::Entry::new(&owner, crate::activity::Via::Page, action, summary);
        crate::activity::write_conn(c, &e).await?;
        crate::logview::latest_seq(c).await
    })
    .await
    .unwrap()
}

/// git in a folder, for the tests that need repositories.
fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// The commits on top of `base` in `work`, as `flow contribute` sends them.
fn bundle_b64(work: &std::path::Path, base: &str) -> String {
    use base64::Engine as _;
    let file = work.join("draft.bundle");
    git_in(work, &["bundle", "create", "-q", file.to_str().unwrap(), &format!("{base}..HEAD")]);
    base64::engine::general_purpose::STANDARD.encode(std::fs::read(&file).unwrap())
}
