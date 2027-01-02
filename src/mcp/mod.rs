//! The MCP endpoint (`/mcp`, streamable HTTP) the project agents talk to. The HTTP layer has
//! already authenticated the request; each tool reads the identity from the request parts, does
//! its work and writes its own activity-log row.

mod build_tools;
mod call;
mod handbook_tools;
mod message_tools;
mod pr_tools;
mod project_tools;
mod schema;
pub(crate) use project_tools::{Hello, hello_reply};
mod record_tools;

use std::sync::Arc;

use axum::http::request::Parts;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::Extension;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use serde_json::json;

use crate::activity::{self, Action, Entry, Via};
use crate::auth::Actor;
use crate::sql::Conn;
use crate::web::AppState;
use call::{CALL, Call};

/// What every agent sees when it connects. The handbook comes later through `handbook_read()`.
const INSTRUCTIONS: &str = "AgentFlow is the owner's project-management server. Each project has one agent \
(you, for your project); it records the project's milestones, steps, tasks, decisions, ADRs, questions for the \
owner, notes, PRs and builds here instead of in Markdown files, and only it writes here (subagents report back \
to it, apart from handing in notes with `flow note`). Start every session with `hello`: it returns your project document (how to work on the project, its \
stack, its roadmap if it has one; keep it current with `edit_project_doc`), `where` (the steps under way, their \
tasks in doing, the next one, what's blocked) and the notes coming back to you; after your context is reset or \
summarized, call `hello` again with `brief: true`. Work in steps: add a step's tasks \
in one `add_tasks` call, each with an estimate; set a task to doing when you start it (that starts the step) and \
done when it is; `conclude_step` once its tasks are done, with a few lines. A step is one PR (a big step, one per \
theme), each of its tasks a commit in it (give them its branch), not a PR per task; the owner merges it on GitHub \
once they've tried it (a PR that isn't a draft is ready; fix conflicts and failing CI when you hear of them). Its \
open PR doesn't hold the step: conclude it and start the next step on top, but keep stacks a step or two deep, and \
when two steps' PRs wait, tell the owner what to try and merge. Every release gets its Push tag button by itself, \
and pushing a release's tag closes its milestone. Time is \
counted from the tasks' states; log builds and tests with `flow time [--on T-12] -- <command>`. Ask the \
owner with `ask_question`, one question per call, with numbered options and your recommendation, and repeat the \
same questions with their ids in your chat reply (`in_chat` when the owner is talking with you right now: no \
notification); `blocks` names the tasks that wait for the answer. A question has a scope (a milestone, by default \
the current one, or \"project\"), and its answer becomes a decision there by itself (one given in chat: \
`answer_question`); then check whether it changes an earlier decision and edit, archive, re-scope or replace that \
one (`update_decision`). Record other things the owner decides with `record_decision`, quoting their words, in \
the milestone they belong to or \"project\" for what holds across it. You see project-wide decisions and those of \
milestones that aren't closed; `find_records` reaches the rest with include_closed. Milestones, steps, tasks, \
decisions and questions are yours to add, edit and archive freely (nothing is deleted; include_archived finds \
archived ones). The owner's answers and other news come in the replies of your write calls and with \
`since_last_check`. Show the \
owner what you see with screenshots: `flow screenshot <file> --name \"…\" --category \"…\"` (mockups with \
--design-url); hand in files (reports, plans, logs) with `flow note <file> --name \"…\" --category \"…\"` and \
short notes or known issues with `add_note`. Handovers, reports and plans meant for another agent, a subagent's \
session or later go into AgentFlow that way, not into a scratchpad; refer to them by their id (N-12), which the \
owner can click, and read one back with `get_record` (its file's text) or `flow note --get N-12`. Subagents may run `flow note` too; AgentFlow marks those notes as a subagent's. Never post or push to other people's repositories yourself (PRs, \
issues, comments, commits), even if a token would let you: draft them with `flow contribute pr|commits` or \
`draft_contribution` (issue, comment), and the owner sends them from AgentFlow. When something is ready for the \
owner to try, add it with `add_to_test` (a category of your choosing, and the build it comes with); open items \
come along with every release and build until the owner tried them: they mark each Works, Problem or Skip on the \
Builds tab (you hear it as news), and you mark what they tell you with `resolve_tests`. For heavy builds and \
tests, use your project's build servers, and only those (hello's `builds` lists them with their system, \
whether each is online and what each is for): `flow remote --name \"Release build\" [--fetch \
target/release/app] -- cargo build --release` runs it on the default one, `--server <name>` on another of \
yours (every job needs a name, its title in AgentFlow), and prints the output; exit code 75 means it's \
offline, so build here; 78 means your project has none, so build here. \
Services that need a key (speech, images, …): the owner keeps the keys in AgentFlow, and you call the ones your \
project may use through it, without ever getting a key (hello's `external_apis` has the addresses and the owner's \
rules; `flow api`); `ask_for_api` asks the owner for another. \
The owner's plan is shared by every agent: `usage` (or `flow usage`) tells how much of its 5-hour and weekly \
windows is used and what your tokens cost; look before a big job or many subagents. Your token can \
change only your own project and read all others. Every call is logged.";

pub fn service(state: AppState) -> StreamableHttpService<FlowMcp, LocalSessionManager> {
    let host = state.config.public_host().to_owned();
    let listen = state.config.listen.to_string();
    let bare_host = host.split(':').next().unwrap_or(&host).to_owned();
    let config = StreamableHttpServerConfig::default()
        // DNS-rebinding protection: only our own names. Authentication is the real gate.
        .with_allowed_hosts([host, bare_host, listen, "localhost".into(), "127.0.0.1".into()]);
    StreamableHttpService::new(
        move || Ok(FlowMcp::new(state.clone())),
        Arc::new(LocalSessionManager::default()),
        config,
    )
}

#[derive(Clone)]
pub struct FlowMcp {
    state: AppState,
    tool_router: ToolRouter<Self>,
}

impl FlowMcp {
    fn new(state: AppState) -> Self {
        let mut tool_router = Self::tool_router()
            + Self::project_tools()
            + Self::record_tools()
            + Self::pr_tools()
            + Self::build_tools()
            + Self::message_tools()
            + Self::handbook_tools();
        for route in tool_router.map.values_mut() {
            route.attr.input_schema = std::sync::Arc::new(schema::inline(&route.attr.input_schema));
        }
        Self { state, tool_router }
    }

    async fn log(&self, actor: &Actor, action: Action, summary: String) {
        activity::write(&self.state.db, Entry::new(actor, Via::Mcp, action, summary)).await;
    }

    /// Turns a tool's outcome into its reply and its activity-log row. Errors go back to the agent
    /// as a tool error it can read and fix, not as a protocol error.
    async fn finish(
        &self,
        actor: &Actor,
        tool: &str,
        action: Action,
        outcome: anyhow::Result<Outcome>,
    ) -> Result<CallToolResult, ErrorData> {
        // The tool's own time, without the news below.
        let (took, done) = CALL.try_with(Call::took).unwrap_or_default();
        // Every reply says when something is waiting to be read, so a busy session notices a
        // message without having to ask. (since_last_check is the reading itself.)
        let a = actor.clone();
        // A write call's reply carries the news itself (marked read), so a busy agent hears the
        // owner's answers at its next call without asking; other replies say how much is waiting.
        let carry = action == Action::Write && outcome.is_ok() && matches!(actor, Actor::Project { .. });
        let (unread, news) = self
            .state
            .db
            .run(async move |c| match &a {
                Actor::Project { project_id, slug, .. } => {
                    // A sign of life; the first call of a new agent also starts its read cursor.
                    crate::projects::seen(c, *project_id).await?;
                    if carry {
                        let news = crate::waiting::read_news(c, *project_id, slug).await?;
                        Ok((0, crate::waiting::news_list(c, &news).await?))
                    } else {
                        Ok((crate::waiting::unread_count(c, *project_id, slug).await?, Vec::new()))
                    }
                }
                _ => Ok((0, Vec::new())),
            })
            .await
            .unwrap_or((0, Vec::new()));
        match outcome {
            Ok(o) => {
                let mut e = Entry::new(actor, Via::Mcp, action, o.summary.unwrap_or_else(|| tool.to_owned()));
                let reply = (action == Action::Read).then_some(&o.reply);
                let _ = CALL.try_with(|c| {
                    e.detail = Some(c.detail(done, reply, None));
                    e.duration_ms = Some(took);
                    e.target = c.target(tool, actor.project());
                });
                if let Some(p) = o.project {
                    e = e.project(p);
                }
                if let Some(t) = o.target {
                    e = e.target(t);
                }
                activity::write(&self.state.db, e).await;
                let mut reply = o.reply;
                if !news.is_empty()
                    && let Some(obj) = reply.as_object_mut()
                {
                    obj.insert("news".into(), serde_json::Value::Array(news));
                }
                if unread > 0
                    && !matches!(tool, "since_last_check" | "hello")
                    && let Some(obj) = reply.as_object_mut()
                {
                    obj.insert(
                        "unread".into(),
                        serde_json::json!(format!("{unread} new for you; call since_last_check")),
                    );
                }
                Ok(json_result(reply))
            }
            Err(err) => {
                let msg = format!("{err:#}");
                let mut e = Entry::new(actor, Via::Mcp, action, format!("{tool} refused: {msg}")).severity("warn");
                let _ = CALL.try_with(|c| {
                    e.detail = Some(c.detail(done, None, Some(&msg)));
                    e.duration_ms = Some(took);
                    e.target = c.target(tool, actor.project());
                });
                activity::write(&self.state.db, e).await;
                Ok(error_result(msg))
            }
        }
    }
}

/// What a tool did: its reply, and what the log should say about it.
pub struct Outcome {
    pub reply: serde_json::Value,
    pub summary: Option<String>,
    pub project: Option<String>,
    pub target: Option<String>,
}

impl Outcome {
    pub fn new(reply: serde_json::Value) -> Self {
        Self { reply, summary: None, project: None, target: None }
    }

    pub fn summary(mut self, s: impl Into<String>) -> Self {
        self.summary = Some(s.into());
        self
    }

    pub fn project(mut self, p: impl Into<String>) -> Self {
        self.project = Some(p.into());
        self
    }

    pub fn target(mut self, t: impl Into<String>) -> Self {
        self.target = Some(t.into());
        self
    }
}

/// A record a tool may change: in the caller's own project (any, for the consultant).
pub async fn writable(c: &mut Conn, actor: &Actor, id: &str) -> anyhow::Result<crate::records::Record> {
    let r = crate::records::find_str(c, id, actor.project()).await?;
    if !actor.can_write_project(r.project_id) {
        anyhow::bail!("your token can change only your own project's records; {} belongs to {}", r.ref_id, r.project);
    }
    Ok(r)
}

/// The project a tool acts on. A project token acts on its own project and may read others; the
/// consultant (admin) names the project; the owner's devices only read.
pub async fn target_project(
    conn: &mut Conn,
    actor: &Actor,
    project: Option<&str>,
    write: bool,
) -> anyhow::Result<crate::projects::Project> {
    let project = project.map(str::trim).filter(|p| !p.is_empty());
    match actor {
        Actor::Project { slug, .. } => match project {
            Some(p) if p != slug && write => {
                anyhow::bail!("your token can change only {slug}; ask {p}'s agent or the consultant")
            }
            Some(p) => crate::projects::require(conn, p).await,
            None => crate::projects::require(conn, slug).await,
        },
        Actor::Admin { .. } | Actor::System(_) => {
            crate::projects::require(conn, project.ok_or_else(|| anyhow::anyhow!("say which project"))?).await
        }
        Actor::Device { .. } | Actor::Owner { .. } => {
            if write {
                anyhow::bail!(
                    "this token can only read here; only files can be handed in with it (flow note|screenshot --project <slug>)"
                );
            }
            crate::projects::require(conn, project.ok_or_else(|| anyhow::anyhow!("say which project"))?).await
        }
        Actor::Builder { .. } => anyhow::bail!("a builder's token is only for building"),
        Actor::Anonymous => anyhow::bail!("not signed in"),
    }
}

/// The project a file is handed in to (`flow note`, `flow screenshot`). Like a write, except that
/// people's machines (device tokens) may hand files in too, into the project they name: the
/// owner hands in what they found on their own machines, e.g. a stack trace from HEADQUARTERS
/// (2026-12-13, "when trying to upload a file from hq, i got this error"). Their other writes
/// stay refused.
pub async fn handin_project(
    conn: &mut Conn,
    actor: &Actor,
    project: Option<&str>,
) -> anyhow::Result<crate::projects::Project> {
    match actor {
        Actor::Device { .. } | Actor::Owner { .. } => {
            let Some(p) = project.map(str::trim).filter(|p| !p.is_empty()) else {
                anyhow::bail!("say which project it's for: --project <slug>");
            };
            crate::projects::require(conn, p).await
        }
        _ => target_project(conn, actor, project, true).await,
    }
}

fn actor_of(parts: &Parts) -> Actor {
    parts.extensions.get::<Actor>().cloned().unwrap_or(Actor::Anonymous)
}

pub fn json_result(value: serde_json::Value) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(serde_json::to_string_pretty(&value).unwrap_or_default())])
}

pub fn error_result(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.into())])
}

#[tool_router]
impl FlowMcp {
    #[tool(
        description = "Who AgentFlow thinks you are: your project, your token's kind, and the server version. Call it once to check the connection."
    )]
    async fn whoami(&self, Extension(parts): Extension<Parts>) -> Result<CallToolResult, ErrorData> {
        let actor = actor_of(&parts);
        self.log(&actor, Action::Read, "whoami".into()).await;
        Ok(json_result(json!({
            "kind": actor.kind(),
            "name": actor.name(),
            "project": actor.project(),
            "version": env!("APP_VERSION"),
        })))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for FlowMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("agentflow", env!("APP_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }

    /// As the macro would write it, with the call at hand for the Log (`finish`).
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, ErrorData> {
        let call = Call::new(request.arguments.as_ref());
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        CALL.scope(call, self.tool_router.call(tcc)).await
    }
}
