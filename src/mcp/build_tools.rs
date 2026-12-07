//! Tools for test builds: the agent's view of what it published and what the owner said.

use axum::http::request::Parts;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{ErrorData, schemars, tool, tool_router};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::pr_tools::ProjectArg;
use super::{FlowMcp, Outcome, actor_of, target_project, writable};
use crate::activity::Action;
use crate::builds;
use crate::records::{self, Kind};

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UpdateBuild {
    /// The build, e.g. "B-27".
    pub id: String,
    /// What the owner should try, each "Title: what to do". Replaces the list; with at least one,
    /// the build waits for the owner's feedback (and they're notified).
    pub features: Option<Vec<String>>,
    /// Set or clear (empty) the tag this build is, e.g. "v0.0.5-m4".
    pub tag: Option<String>,
    /// Take it back: the owner shouldn't try this one.
    #[serde(default)]
    pub withdraw: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UsageArgs {
    /// Every project with tokens in the last 7 days, not only yours.
    #[serde(default)]
    pub all: bool,
}

#[tool_router(router = build_tools, vis = "pub(super)")]
impl FlowMcp {
    #[tool(description = "The owner's plan usage and what tokens cost (the owner, 2026-11-17: agents can query the \
        usage). The plan's 5-hour and weekly windows: % used, when they reset, how big 100% is in dollars at API \
        prices and in new tokens, and what's left. Your project's tokens and their cost today, in the current \
        5-hour window and over 7 days, with its costliest tasks; all: every project. Look before a big job or \
        many subagents. `flow usage` in a terminal shows the same.")]
    async fn usage(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<UsageArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = actor_of(&parts);
        let a = actor.clone();
        let outcome = self
            .state
            .db
            .run(async move |c| {
                let project = match &a {
                    crate::auth::Actor::Project { project_id, .. } if !p.all => Some(*project_id),
                    _ => None,
                };
                let v =
                    crate::usage_report::report(c, project, crate::util::now_ms(), &crate::tz::Tz::default()).await?;
                Ok(Outcome::new(v).summary("usage"))
            })
            .await;
        self.finish(&actor, "usage", Action::Read, outcome).await
    }

    #[tool(description = "Your project's test builds, newest first: number, name, what's in it, whether the owner \
        tried it, and their feedback. Publish new ones with `flow publish` (a command, not a tool).")]
    async fn builds(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ProjectArg>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = actor_of(&parts);
        let a = actor.clone();
        let outcome = self
            .state
            .db
            .run(async move |c| {
                let project = target_project(c, &a, p.project.as_deref(), false).await?;
                let mut list = records::query(c, &records::Query { project_id: Some(project.id), kinds: vec![Kind::Build], limit: 30, ..Default::default() }).await?;
                list.sort_by_key(|r| std::cmp::Reverse(r.number));
                let mut out = Vec::new();
                for r in list {
                    let feedback: Vec<Value> = records::links_of(c, &r).await?
                        .into_iter()
                        .filter(|l| l.relation == "feedback_on" && !l.outgoing)
                        .map(|l| json!({"id": l.other.ref_id, "feature": l.other.title, "verdict": l.other.state, "owner_words": l.other.str("owner_words")}))
                        .collect();
                    out.push(json!({"id": r.ref_id, "name": r.str("name"), "summary": r.title, "state": r.state,
                        "features": r.data.get("features"), "tag": r.data.get("tag"), "feedback": feedback}));
                }
                Ok(Outcome::new(json!({"builds": out})).summary("builds").project(project.slug))
            })
            .await;
        self.finish(&actor, "builds", Action::Read, outcome).await
    }

    #[tool(description = "Change one of your builds: what the owner should try (features), its tag, or withdraw it.")]
    async fn update_build(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<UpdateBuild>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = actor_of(&parts);
        let a = actor.clone();
        let outcome = self
            .state
            .db
            .run(async move |c| {
                let mut tx = crate::sql::tx(c).await?;
                let r = writable(&mut tx, &a, &p.id).await?;
                if r.kind != Kind::Build {
                    anyhow::bail!("{} isn't a build", r.ref_id);
                }
                let mut data = Map::new();
                let mut newly_ready = false;
                if let Some(fs) = &p.features {
                    let list: Vec<Value> = fs.iter().filter_map(|f| builds::feature(f)).collect();
                    let ready = !list.is_empty() && r.state == "published";
                    newly_ready = ready && !r.data.get("ready_for_feedback").and_then(Value::as_bool).unwrap_or(false);
                    data.insert("features".into(), list.into());
                    data.insert("ready_for_feedback".into(), ready.into());
                }
                if let Some(t) = &p.tag {
                    data.insert("tag".into(), if t.trim().is_empty() { Value::Null } else { t.trim().into() });
                }
                let state = p.withdraw.then(|| "withdrawn".to_owned());
                if p.withdraw {
                    data.insert("ready_for_feedback".into(), false.into());
                }
                let (r, _) = records::update(&mut tx, &r, &a.name(), records::Patch { state, data, ..Default::default() }).await?;
                let name = crate::projects::get_by_id(&mut tx, r.project_id).await?.name;
                tx.commit().await?;
                Ok((Outcome::new(json!({"id": r.ref_id, "state": r.state, "ready_for_feedback": r.data.get("ready_for_feedback")}))
                    .summary(format!("build {} updated", r.short_id()))
                    .project(r.project.clone())
                    .target(r.ref_id.clone()), newly_ready.then(|| (name, r.clone())), p.withdraw.then_some(r)))
            })
            .await;
        let outcome = outcome.map(|(o, notify, withdrawn)| {
            if let Some((name, r)) = notify {
                crate::web::notify_build(&self.state, &name, &r);
            }
            // A withdrawn build can't be downloaded any more; its archive only takes up space.
            if let Some(r) = withdrawn {
                let dir = crate::builds::dir(&self.state.config.data_dir());
                for path in [
                    crate::builds::archive_path(&dir, r.str("product"), r.str("name")),
                    crate::builds::manifest_path(&dir, r.str("product"), r.str("name")),
                ] {
                    if crate::builds::check_product(r.str("product")).is_ok() && !r.str("name").is_empty() {
                        let _ = std::fs::remove_file(path);
                    }
                }
            }
            o
        });
        self.finish(&actor, "update_build", Action::Write, outcome).await
    }
}
