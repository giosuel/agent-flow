//! Projects, their agent and their milestones.

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::q;
use crate::records::event;
use crate::sql::{Conn, Row};
use crate::util::now_ms;

#[derive(Debug, Clone, Serialize)]
pub struct Project {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub description: String,
    pub status: String,
    pub repo: String,
    pub checkout: String,
    pub machine: String,
    pub stack: Vec<String>,
    pub platform: String,
    pub model: String,
    pub effort: String,
    pub pm_rules: Vec<String>,
    pub git_rules: String,
    pub ports: Vec<String>,
    pub build_product: String,
    /// merge, squash or rebase: how its PRs' Merge buttons merge.
    pub merge_method: String,
    pub agent: Agent,
}

/// The project's one agent, as it last introduced itself (`hello`) and when it was last heard from.
#[derive(Debug, Clone, Serialize)]
pub struct Agent {
    pub session: String,
    pub machine: String,
    pub model: String,
    pub effort: String,
    pub note: String,
    pub seen_at: Option<i64>,
}

impl Agent {
    /// Online means heard from within the last 15 minutes.
    pub fn online(&self, now: i64) -> bool {
        self.seen_at.is_some_and(|t| now - t < 15 * 60_000)
    }
}

const PROJECT_COLUMNS: &str = "id, slug, name, description, status, repo, checkout, machine, stack, platform, model, effort, \
     pm_rules, git_rules, ports, build_product, agent_session, agent_machine, agent_model, agent_effort, agent_note, agent_seen_at, \
     merge_method";

fn json_list(s: String) -> Vec<String> {
    serde_json::from_str(&s).unwrap_or_default()
}

fn project_from_row(r: &Row) -> anyhow::Result<Project> {
    Ok(Project {
        id: r.get(0)?,
        slug: r.get(1)?,
        name: r.get(2)?,
        description: r.get(3)?,
        status: r.get(4)?,
        repo: r.get(5)?,
        checkout: r.get(6)?,
        machine: r.get(7)?,
        stack: json_list(r.get(8)?),
        platform: r.get(9)?,
        model: r.get(10)?,
        effort: r.get(11)?,
        pm_rules: json_list(r.get(12)?),
        git_rules: r.get(13)?,
        ports: json_list(r.get(14)?),
        build_product: r.get(15)?,
        agent: Agent {
            session: r.get(16)?,
            machine: r.get(17)?,
            model: r.get(18)?,
            effort: r.get(19)?,
            note: r.get(20)?,
            seen_at: r.get(21)?,
        },
        merge_method: r.get(22)?,
    })
}

pub async fn list(c: &mut Conn) -> anyhow::Result<Vec<Project>> {
    q!(format!(
        "SELECT {PROJECT_COLUMNS} FROM projects ORDER BY status = 'archived', coalesce(agent_seen_at, 0) DESC, name"
    ))
    .rows(c)
    .await?
    .iter()
    .map(project_from_row)
    .collect()
}

pub async fn get(c: &mut Conn, slug: &str) -> anyhow::Result<Option<Project>> {
    q!(format!("SELECT {PROJECT_COLUMNS} FROM projects WHERE slug = ?1"), slug)
        .opt(c)
        .await?
        .map(|r| project_from_row(&r))
        .transpose()
}

pub async fn get_by_id(c: &mut Conn, id: i64) -> anyhow::Result<Project> {
    project_from_row(&q!(format!("SELECT {PROJECT_COLUMNS} FROM projects WHERE id = ?1"), id).row(c).await?)
}

pub async fn require(c: &mut Conn, slug: &str) -> anyhow::Result<Project> {
    get(c, slug).await?.with_context(|| format!("no project {slug:?}"))
}

/// The project's details an agent may set. Missing fields stay as they are.
#[derive(Debug, Default, Clone, Deserialize, schemars::JsonSchema)]
pub struct ProjectPatch {
    pub name: Option<String>,
    pub description: Option<String>,
    /// active, paused or archived
    pub status: Option<String>,
    /// GitHub repository as owner/name, e.g. "giosuel/vinculum". Empty until the owner creates it.
    pub repo: Option<String>,
    /// Where the checkout lives, e.g. "~/vinculum".
    pub checkout: Option<String>,
    /// Machine the project is worked on, e.g. "giosuel.ch", "HEADQUARTERS".
    pub machine: Option<String>,
    /// Moved into the project document (2026-11-12); not set through the API any more.
    #[serde(skip)]
    #[schemars(skip)]
    pub stack: Option<Vec<String>>,
    /// Moved into the project document (2026-11-12); not set through the API any more.
    #[serde(skip)]
    #[schemars(skip)]
    pub platform: Option<String>,
    /// Default AI model for the project, e.g. "Claude Opus 5.5".
    pub model: Option<String>,
    /// Default effort, e.g. "high".
    pub effort: Option<String>,
    /// Moved into the project document (2026-11-12); not set through the API any more.
    #[serde(skip)]
    #[schemars(skip)]
    pub pm_rules: Option<Vec<String>>,
    /// Moved into the project document (2026-11-12); not set through the API any more.
    #[serde(skip)]
    #[schemars(skip)]
    pub git_rules: Option<String>,
    /// Ports the project's dev servers use, e.g. ["5173 vite"].
    pub ports: Option<Vec<String>>,
    /// The viber-run product name for test builds.
    pub build_product: Option<String>,
    /// No longer used: the owner merges PRs on GitHub (D-294). Still accepted (merge, squash or
    /// rebase) so older calls work.
    pub merge_method: Option<String>,
}

/// Slugs end up in record ids and URLs: lowercase letters, digits and dashes.
/// A GitHub repository as owner/name: letters, digits, `-`, `_` and `.`.
pub fn looks_like_repo(repo: &str) -> bool {
    let ok =
        |p: &str| !p.is_empty() && p.len() <= 100 && p.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    matches!(repo.split_once('/'), Some((o, n)) if ok(o) && ok(n) && !n.contains('/'))
}

pub fn check_slug(slug: &str) -> anyhow::Result<()> {
    let ok = !slug.is_empty()
        && slug.len() <= 40
        && slug.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !slug.starts_with('-');
    if !ok {
        bail!("{slug:?}: use lowercase letters, digits and dashes, e.g. \"cold-trace\"");
    }
    // Messages are addressed by slug, so these names mean someone else.
    if RESERVED_SLUGS.contains(&slug) {
        bail!("{slug:?} is reserved; pick another slug");
    }
    Ok(())
}

pub const RESERVED_SLUGS: &[&str] = &["all", "owner", "consultant"];

/// The project that publishes builds as `product`: the one whose build_product it is, or the one
/// with that slug if it hasn't set a build_product of its own. Products are unique, so at most one.
pub async fn by_build_product(c: &mut Conn, product: &str) -> anyhow::Result<Option<Project>> {
    let id: Option<i64> = q!(
        "SELECT id FROM projects WHERE build_product = ?1 OR (build_product = '' AND slug = ?1) ORDER BY id LIMIT 1",
        product
    )
    .opt_one(c)
    .await?;
    match id {
        Some(id) => Ok(Some(get_by_id(c, id).await?)),
        None => Ok(None),
    }
}

/// A milestone's id and its steps' ids: "tasks of M4" includes those of K1–K4.
pub fn with_steps(all: &[Milestone], id: i64) -> Vec<i64> {
    std::iter::once(id).chain(all.iter().filter(|s| s.parent_id == Some(id)).map(|s| s.id)).collect()
}

pub async fn create(c: &mut Conn, slug: &str, name: &str, actor: &str) -> anyhow::Result<Project> {
    check_slug(slug)?;
    if get(c, slug).await?.is_some() {
        bail!("project {slug} exists already");
    }
    if by_build_product(c, slug).await?.is_some() {
        bail!("another project publishes builds as {slug:?}; pick another slug");
    }
    // An agent signs with its project's slug: one named like a person would be taken for them.
    // That holds for a name someone had before, too: it's still on what they did.
    if crate::people::name_owner(c, slug).await?.is_some() {
        bail!("someone on this AgentFlow is or was called {slug:?}; pick another slug");
    }
    let now = now_ms();
    let id = q!("INSERT INTO projects (slug, name, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)", slug, name, now)
        .insert(c)
        .await
        .with_context(|| format!("project {slug} exists already"))?;
    event(c, Some(id), None, "project.created", &format!("Project {name} added"), actor).await?;
    // The project's agent reads its feed from here on, whatever it uses first (MCP, the API).
    crate::waiting::cursor(c, id).await?;
    get_by_id(c, id).await
}

/// The project (its slug) that has this repository, other than `project_id`.
pub async fn repo_taken(c: &mut Conn, repo: &str, project_id: i64) -> anyhow::Result<Option<String>> {
    let repo = repo.trim();
    if repo.is_empty() {
        return Ok(None);
    }
    q!("SELECT slug FROM projects WHERE id != ?2 AND lower(trim(repo)) = lower(?1)", repo, project_id).opt_one(c).await
}

/// Applies a patch and returns the names of the fields that changed.
pub async fn update(
    c: &mut Conn,
    project_id: i64,
    patch: &ProjectPatch,
    actor: &str,
) -> anyhow::Result<Vec<&'static str>> {
    let mut changed = Vec::new();
    async fn set(
        c: &mut Conn,
        changed: &mut Vec<&'static str>,
        project_id: i64,
        col: &'static str,
        value: String,
    ) -> anyhow::Result<()> {
        let n = q!(
            format!("UPDATE projects SET {col} = ?1 WHERE id = ?2 AND NOT ({col} IS NOT DISTINCT FROM ?1)"),
            value,
            project_id
        )
        .exec(c)
        .await?;
        if n > 0 {
            changed.push(col);
        }
        Ok(())
    }
    if let Some(v) = &patch.status
        && !["active", "paused", "archived"].contains(&v.as_str())
    {
        bail!("status must be active, paused or archived");
    }
    if let Some(v) = patch.build_product.as_deref().map(str::trim) {
        // Empty means "builds under the slug", which must be free too.
        let product = if v.is_empty() { get_by_id(c, project_id).await?.slug } else { v.to_owned() };
        crate::builds::check_product(&product)?;
        let taken: Option<i64> = q!(
            "SELECT id FROM projects WHERE id != ?2 AND (build_product = ?1 OR (build_product = '' AND slug = ?1))",
            &product,
            project_id
        )
        .opt_one(c)
        .await?;
        if taken.is_some() {
            bail!("another project publishes builds as {product:?} already");
        }
    }
    if let Some(v) = patch.repo.as_deref().map(str::trim)
        && !v.is_empty()
        && v != get_by_id(c, project_id).await?.repo
    {
        // AgentFlow's Merge and Push tag buttons act on this repository with the server's token,
        // and its PRs become this project's: it must be a real owner/name, and no other project's.
        if !looks_like_repo(v) || crate::github::check_repo(v).is_err() {
            bail!("repo {v:?} isn't owner/name, e.g. \"giosuel/vinculum\"");
        }
        if let Some(slug) = repo_taken(c, v, project_id).await? {
            bail!("{v} is the repository of the project {slug} already");
        }
    }
    if let Some(v) = &patch.merge_method {
        if !["merge", "squash", "rebase"].contains(&v.trim()) {
            bail!("merge_method is merge, squash or rebase");
        }
        set(c, &mut changed, project_id, "merge_method", v.trim().into()).await?;
        // Waiting Merge buttons AgentFlow made follow the new method.
        let p = get_by_id(c, project_id).await?;
        let rows = q!(
            format!(
                "SELECT a.id, r.number, coalesce({}, '') FROM actions a JOIN records r ON r.id = a.record_id
             WHERE r.project_id = ?1 AND r.kind = 'pr' AND a.kind = 'merge' AND a.added_by = 'agentflow' AND a.state = 'waiting'",
                crate::sql::Dialect::of(c).json_text("r.data", "head_sha")
            ),
            project_id
        )
        .rows(c)
        .await?;
        for r in rows {
            let (id, number, head): (i64, i64, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
            q!(
                "UPDATE actions SET command = ?1 WHERE id = ?2",
                crate::prs::merge_command_at(p.repo.trim(), number, v.trim(), &head),
                id
            )
            .exec(c)
            .await?;
        }
    }
    if let Some(v) = &patch.name {
        if v.trim().is_empty() {
            bail!("the name can't be empty");
        }
        set(c, &mut changed, project_id, "name", v.trim().into()).await?;
    }
    for (col, v) in [
        ("description", &patch.description),
        ("status", &patch.status),
        ("repo", &patch.repo),
        ("checkout", &patch.checkout),
        ("machine", &patch.machine),
        ("platform", &patch.platform),
        ("model", &patch.model),
        ("effort", &patch.effort),
        ("git_rules", &patch.git_rules),
        ("build_product", &patch.build_product),
    ] {
        if let Some(v) = v {
            set(c, &mut changed, project_id, col, v.trim().into()).await?;
        }
    }
    for (col, v) in [("stack", &patch.stack), ("pm_rules", &patch.pm_rules), ("ports", &patch.ports)] {
        if let Some(v) = v {
            let clean: Vec<&str> = v.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
            set(c, &mut changed, project_id, col, serde_json::to_string(&clean)?).await?;
        }
    }
    if !changed.is_empty() {
        q!("UPDATE projects SET updated_at = ?1 WHERE id = ?2", now_ms(), project_id).exec(c).await?;
        event(
            c,
            Some(project_id),
            None,
            "project.updated",
            &format!("Project details changed: {}", changed.join(", ")),
            actor,
        )
        .await?;
    }
    Ok(changed)
}

/// The agent introduces itself at the start of a session.
/// Returns when the agent said hello before (None the first time).
pub async fn hello(
    c: &mut Conn,
    project_id: i64,
    session: &str,
    machine: &str,
    model: &str,
    effort: &str,
) -> anyhow::Result<Option<i64>> {
    let prev: Option<i64> = q!("SELECT agent_hello_at FROM projects WHERE id = ?1", project_id).one(c).await?;
    q!("UPDATE projects SET agent_hello_at = ?1 WHERE id = ?2", now_ms(), project_id).exec(c).await?;
    q!(
        // A new session starts without the last one's "working on" note (it'd be stale).
        "UPDATE projects SET agent_session = ?1, agent_machine = ?2, agent_model = ?3, agent_effort = ?4, agent_seen_at = ?5,
         agent_note = '' WHERE id = ?6",
        session.trim(),
        machine.trim(),
        model.trim(),
        effort.trim(),
        now_ms(),
        project_id
    )
    .exec(c)
    .await?;
    Ok(prev)
}

/// Every call from a project's token counts as a sign of life.
pub async fn seen(c: &mut Conn, project_id: i64) -> anyhow::Result<()> {
    q!("UPDATE projects SET agent_seen_at = ?1 WHERE id = ?2", now_ms(), project_id).exec(c).await?;
    Ok(())
}

/// What the agent says it's doing right now, shown on the project page.
pub async fn set_agent_note(c: &mut Conn, project_id: i64, note: &str) -> anyhow::Result<()> {
    q!("UPDATE projects SET agent_note = ?1 WHERE id = ?2", crate::activity::redact(note.trim()), project_id)
        .exec(c)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Milestones

#[derive(Debug, Clone, Serialize)]
pub struct Milestone {
    pub id: i64,
    pub project_id: i64,
    pub parent_id: Option<i64>,
    pub name: String,
    pub title: String,
    pub description: String,
    pub position: f64,
    pub state: String,
    pub tag: String,
    pub reopened_because: String,
    pub closed_at: Option<i64>,
    /// When its first task went to doing (or it was set active).
    pub started_at: Option<i64>,
    /// A concluded step's summary, in the agent's words.
    pub summary: String,
    /// A review step: reviewers, commit, the owner's words, reports (JSON); empty otherwise.
    pub review: String,
    /// Archived (hidden from the lists, kept, restorable), and why.
    pub archived_at: Option<i64>,
    pub archived_reason: String,
}

const MILESTONE_COLUMNS: &str = "id, project_id, parent_id, name, title, description, position, state, tag, reopened_because, closed_at, started_at, summary, review, archived_at, archived_reason";

fn milestone_from_row(r: &Row) -> anyhow::Result<Milestone> {
    Ok(Milestone {
        id: r.get(0)?,
        project_id: r.get(1)?,
        parent_id: r.get(2)?,
        name: r.get(3)?,
        title: r.get(4)?,
        description: r.get(5)?,
        position: r.get(6)?,
        state: r.get(7)?,
        tag: r.get(8)?,
        reopened_because: r.get(9)?,
        closed_at: r.get(10)?,
        started_at: r.get(11)?,
        summary: r.get(12)?,
        review: r.get(13)?,
        archived_at: r.get(14)?,
        archived_reason: r.get(15)?,
    })
}

/// All milestones and steps of a project, in order (steps after their milestone's siblings sort).
/// Archived ones are left out.
pub async fn milestones(c: &mut Conn, project_id: i64) -> anyhow::Result<Vec<Milestone>> {
    q!(
        format!(
            "SELECT {MILESTONE_COLUMNS} FROM milestones WHERE project_id = ?1 AND archived_at IS NULL ORDER BY position, id"
        ),
        project_id
    )
    .rows(c)
    .await?
    .iter()
    .map(milestone_from_row)
    .collect()
}

/// Archived milestones and steps, in order.
pub async fn archived_milestones(c: &mut Conn, project_id: i64) -> anyhow::Result<Vec<Milestone>> {
    q!(
        format!(
            "SELECT {MILESTONE_COLUMNS} FROM milestones WHERE project_id = ?1 AND archived_at IS NOT NULL ORDER BY position, id"
        ),
        project_id
    )
    .rows(c)
    .await?
    .iter()
    .map(milestone_from_row)
    .collect()
}

/// Finds a milestone or step by name among the live ones, or among the archived ones too.
pub async fn find_milestone_any(
    c: &mut Conn,
    project_id: i64,
    name: &str,
    archived: bool,
) -> anyhow::Result<Milestone> {
    match find_milestone(c, project_id, name).await {
        Ok(m) => Ok(m),
        Err(e) if !archived => Err(e),
        Err(e) => {
            let all = archived_milestones(c, project_id).await?;
            find_in(&all, c, name).await.map_err(|_| e)
        }
    }
}

async fn find_in(all: &[Milestone], c: &mut Conn, name: &str) -> anyhow::Result<Milestone> {
    let name = name.trim();
    let (parent, step) = match name.split_once('/') {
        Some((p, s)) => (Some(p), s),
        None => (None, name),
    };
    let mut hits: Vec<&Milestone> = Vec::new();
    for m in all.iter().filter(|m| m.name.eq_ignore_ascii_case(step)) {
        let fits = match parent {
            None => true,
            Some(p) => match m.parent_id {
                Some(id) => get_milestone(c, id).await.is_ok_and(|pm| pm.name.eq_ignore_ascii_case(p)),
                None => false,
            },
        };
        if fits {
            hits.push(m);
        }
    }
    match hits.as_slice() {
        [m] => Ok((*m).clone()),
        [] => bail!("no milestone {name:?}"),
        _ => bail!("{name:?} names more than one; write it as MILESTONE/STEP"),
    }
}

/// The scope a question or decision lands in when none is given (the owner, 2026-11-12: "the
/// default being the current milestone"): the active milestone; with several, the one whose step
/// has a task in doing, otherwise the one started last. None (project-wide) when none is active.
pub async fn default_scope(c: &mut Conn, project_id: i64) -> anyhow::Result<Option<Milestone>> {
    let all = milestones(c, project_id).await?;
    let active: Vec<&Milestone> = all.iter().filter(|m| m.parent_id.is_none() && m.state == "active").collect();
    if active.len() <= 1 {
        return Ok(active.first().map(|m| (*m).clone()));
    }
    let doing: Vec<Option<i64>> =
        q!("SELECT milestone_id FROM records WHERE project_id = ?1 AND kind = 'task' AND state = 'doing'", project_id)
            .col(c)
            .await?;
    for id in doing.into_iter().flatten() {
        if let Some(m) = all.iter().find(|m| m.id == id) {
            let top = m.parent_id.unwrap_or(m.id);
            if let Some(a) = active.iter().find(|a| a.id == top) {
                return Ok(Some((*a).clone()));
            }
        }
    }
    Ok(active.iter().max_by_key(|m| (m.started_at.unwrap_or(0), m.id)).map(|m| (*m).clone()))
}

/// A scope as an agent writes it: "project", a milestone ("M9"), or a step ("P9.3", meaning its
/// milestone). None or empty: the default scope. Returns the milestone, or None for project-wide.
pub async fn scope(c: &mut Conn, project_id: i64, raw: Option<&str>) -> anyhow::Result<Option<Milestone>> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => default_scope(c, project_id).await,
        Some(s) if s.eq_ignore_ascii_case("project") => Ok(None),
        Some(s) => {
            let m = find_milestone(c, project_id, s)
                .await
                .map_err(|e| anyhow::anyhow!("scope is \"project\" or a milestone, e.g. \"M9\": {e:#}"))?;
            Ok(Some(match m.parent_id {
                Some(p) => get_milestone(c, p).await?,
                None => m,
            }))
        }
    }
}

/// How a scope reads: "M9" or "project".
pub async fn scope_name(c: &mut Conn, milestone_id: Option<i64>) -> String {
    match milestone_id {
        Some(id) => get_milestone(c, id).await.map(|m| m.name).unwrap_or_else(|_| "project".into()),
        None => "project".into(),
    }
}

/// Finds a milestone or step by name ("M4", or "K2" for a step; "M4/K2" when a step name repeats).
pub async fn find_milestone(c: &mut Conn, project_id: i64, name: &str) -> anyhow::Result<Milestone> {
    let all = milestones(c, project_id).await?;
    let name = name.trim();
    if let Some((parent, step)) = name.split_once('/') {
        let p = all.iter().find(|m| m.parent_id.is_none() && m.name.eq_ignore_ascii_case(parent));
        if let Some(p) = p
            && let Some(m) = all.iter().find(|m| m.parent_id == Some(p.id) && m.name.eq_ignore_ascii_case(step))
        {
            return Ok(m.clone());
        }
        bail!("no milestone {name:?}");
    }
    let mut hits = all.iter().filter(|m| m.name.eq_ignore_ascii_case(name));
    match (hits.next(), hits.next()) {
        (Some(m), None) => Ok(m.clone()),
        (Some(_), Some(_)) => bail!("{name:?} names more than one step; write it as MILESTONE/STEP, e.g. M4/{name}"),
        (None, _) => {
            let archived = archived_milestones(c, project_id).await?;
            if let Ok(m) = find_in(&archived, c, name).await {
                bail!("{} is archived; restore_milestone brings it back", m.name);
            }
            bail!("no milestone {name:?}")
        }
    }
}

/// Makes a step a review step.
pub async fn set_review(c: &mut Conn, m: &Milestone, review: &serde_json::Value) -> anyhow::Result<()> {
    q!("UPDATE milestones SET review = ?1 WHERE id = ?2", review.to_string(), m.id).exec(c).await?;
    Ok(())
}

pub async fn get_milestone(c: &mut Conn, id: i64) -> anyhow::Result<Milestone> {
    milestone_from_row(&q!(format!("SELECT {MILESTONE_COLUMNS} FROM milestones WHERE id = ?1"), id).row(c).await?)
}

pub struct NewMilestone<'a> {
    pub name: &'a str,
    pub title: &'a str,
    pub description: &'a str,
    pub parent: Option<i64>,
    /// Insert before this milestone; at the end when None.
    pub before: Option<i64>,
}

/// A milestone's or step's name, new or renamed: "M4/fixes" would read as the step "fixes" of M4
/// in every lookup, and nothing could reach it by name again.
fn check_milestone_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.len() > 20 || name.contains('/') {
        bail!("a milestone name is short, without '/', e.g. M4, A3, P5 or K2");
    }
    Ok(())
}

pub async fn add_milestone(
    c: &mut Conn,
    project_id: i64,
    m: &NewMilestone<'_>,
    actor: &str,
) -> anyhow::Result<Milestone> {
    let name = m.name.trim();
    check_milestone_name(name)?;
    if m.title.trim().is_empty() {
        bail!("a milestone needs a title");
    }
    if let Some(parent) = m.parent {
        let p = get_milestone(c, parent).await?;
        if p.project_id != project_id || p.parent_id.is_some() {
            bail!("steps belong to a milestone of the same project, one level deep");
        }
    }
    let position = position_before(c, project_id, m.before).await?;
    let now = now_ms();
    let id = q!(
        "INSERT INTO milestones (project_id, parent_id, name, title, description, position, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        project_id,
        m.parent,
        name,
        m.title.trim(),
        m.description.trim(),
        position,
        now
    )
    .insert(c)
    .await
    .with_context(|| format!("{name} exists already (maybe archived: names stay taken; rename one of them)"))?;
    let what = if m.parent.is_some() { "Step" } else { "Milestone" };
    event(c, Some(project_id), None, "milestone.added", &format!("{what} {name} added: {}", m.title.trim()), actor)
        .await?;
    get_milestone(c, id).await
}

/// A position that sorts just before `before` (or after everything).
async fn position_before(c: &mut Conn, project_id: i64, before: Option<i64>) -> anyhow::Result<f64> {
    match before {
        None => {
            let max: Option<f64> =
                q!("SELECT max(position) FROM milestones WHERE project_id = ?1", project_id).one(c).await?;
            Ok(max.unwrap_or(0.0) + 1.0)
        }
        Some(id) => {
            let target: f64 = q!("SELECT position FROM milestones WHERE id = ?1 AND project_id = ?2", id, project_id)
                .one(c)
                .await
                .context("no such milestone to insert before")?;
            let prev: Option<f64> =
                q!("SELECT max(position) FROM milestones WHERE project_id = ?1 AND position < ?2", project_id, target)
                    .one(c)
                    .await?;
            Ok(match prev {
                Some(p) => (p + target) / 2.0,
                None => target - 1.0,
            })
        }
    }
}

#[derive(Debug, Default, Clone, Deserialize, schemars::JsonSchema)]
pub struct MilestonePatch {
    pub name: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    /// planned, active or closed.
    pub state: Option<String>,
    /// The tag that closed it, e.g. "v0.0.5-m4".
    pub tag: Option<String>,
    /// Why a closed milestone or step is reopened, if there's something worth saying.
    pub reopened_because: Option<String>,
    /// Move it before this milestone (by name); "end" moves it to the end.
    pub move_before: Option<String>,
    /// When it really started and ended, e.g. "2026-10-14" or "2026-10-14 09:30" (UTC): for
    /// history brought in from elsewhere (an import).
    pub started_at: Option<String>,
    pub closed_at: Option<String>,
    /// A step's summary: rewrite it, e.g. when tasks were moved in from other steps (conclude_step
    /// writes it for steps concluded here). Empty removes it.
    pub summary: Option<String>,
    /// Move a step to another milestone, e.g. "P10".
    pub step_of: Option<String>,
}

pub async fn update_milestone(
    c: &mut Conn,
    m: &Milestone,
    patch: &MilestonePatch,
    actor: &str,
) -> anyhow::Result<Milestone> {
    let mut notes = Vec::new();
    let now = now_ms();
    if let Some(state) = &patch.state
        && state != &m.state
    {
        if !["planned", "active", "closed"].contains(&state.as_str()) {
            bail!("state must be planned, active or closed");
        }
        if m.state == "closed" {
            // Milestones and steps reopen freely (the owner, 2026-11-12); the event log keeps it.
            let why = patch.reopened_because.as_deref().map(str::trim).unwrap_or("");
            q!("UPDATE milestones SET reopened_because = ?1, closed_at = NULL WHERE id = ?2", why, m.id)
                .exec(c)
                .await?;
            notes.push(if why.is_empty() { "reopened".into() } else { format!("reopened: {why}") });
        }
        if state == "closed" {
            q!("UPDATE milestones SET closed_at = ?1 WHERE id = ?2", now, m.id).exec(c).await?;
        }
        if state == "active" {
            q!("UPDATE milestones SET started_at = coalesce(started_at, ?1) WHERE id = ?2", now, m.id).exec(c).await?;
        }
        q!("UPDATE milestones SET state = ?1 WHERE id = ?2", state, m.id).exec(c).await?;
        notes.push(format!("now {state}"));
    }
    for (col, v) in
        [("name", &patch.name), ("title", &patch.title), ("description", &patch.description), ("tag", &patch.tag)]
    {
        if let Some(v) = v {
            if (col == "name" || col == "title") && v.trim().is_empty() {
                bail!("{col} can't be empty");
            }
            if col == "name" && v.trim() != m.name {
                check_milestone_name(v.trim())?;
            }
            let n = q!(format!("UPDATE milestones SET {col} = ?1 WHERE id = ?2 AND {col} != ?1"), v.trim(), m.id)
                .exec(c)
                .await?;
            if n > 0 {
                notes.push(format!("{col} changed"));
            }
        }
    }
    for (col, v) in [("started_at", &patch.started_at), ("closed_at", &patch.closed_at)] {
        if let Some(v) = v.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            let at = crate::util::parse_day_or_time(v)?;
            if at > now {
                bail!("{col} is in the future");
            }
            if col == "closed_at" && m.state != "closed" && patch.state.as_deref() != Some("closed") {
                bail!("closed_at is for a closed milestone (state closed)");
            }
            q!(format!("UPDATE milestones SET {col} = ?1 WHERE id = ?2"), at, m.id).exec(c).await?;
            notes.push(format!("{col} set to {v}"));
        }
    }
    if let Some(sum) = patch.summary.as_deref().map(str::trim) {
        let n = q!(
            "UPDATE milestones SET summary = ?1 WHERE id = ?2 AND summary != ?1",
            crate::activity::redact(sum),
            m.id
        )
        .exec(c)
        .await?;
        if n > 0 {
            notes.push(if sum.is_empty() { "summary removed".into() } else { "summary set".into() });
        }
    }
    if let Some(parent) = patch.step_of.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        let p = find_milestone(c, m.project_id, parent).await?;
        if m.parent_id.is_none() {
            bail!("{} is a milestone; only steps move to another milestone", m.name);
        }
        if p.parent_id.is_some() {
            bail!("{} is a step; steps belong to a milestone", p.name);
        }
        if m.parent_id != Some(p.id) {
            q!("UPDATE milestones SET parent_id = ?1 WHERE id = ?2", p.id, m.id)
                .exec(c)
                .await
                .with_context(|| format!("{} has a step {} already", p.name, m.name))?;
            notes.push(format!("now a step of {}", p.name));
        }
    }
    if let Some(before) = &patch.move_before {
        let pos = if before.eq_ignore_ascii_case("end") {
            position_before(c, m.project_id, None).await?
        } else {
            let target = find_milestone(c, m.project_id, before).await?;
            position_before(c, m.project_id, Some(target.id)).await?
        };
        q!("UPDATE milestones SET position = ?1 WHERE id = ?2", pos, m.id).exec(c).await?;
        notes.push(format!("moved before {before}"));
    }
    if !notes.is_empty() {
        q!("UPDATE milestones SET updated_at = ?1 WHERE id = ?2", now, m.id).exec(c).await?;
        event(c, Some(m.project_id), None, "milestone.updated", &format!("{}: {}", m.name, notes.join(", ")), actor)
            .await?;
    }
    get_milestone(c, m.id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[tokio::test]
    async fn a_repository_belongs_to_one_project() -> anyhow::Result<()> {
        let db = Db::open_memory();
        let mut conn = db.conn().await?;
        let c = &mut *conn;
        let a = create(c, "a", "A", "t").await?;
        let b = create(c, "b", "B", "t").await?;
        let repo = |v: &str| ProjectPatch { repo: Some(v.into()), ..Default::default() };
        update(c, b.id, &repo("giosuel/b"), "b").await?;
        for bad in ["giosuel/b", "Giosuel/B", "not a repo", "a/b/c", "https://github.com/giosuel/a", "x"] {
            assert!(update(c, a.id, &repo(bad), "a").await.is_err(), "{bad}");
        }
        assert_eq!(get_by_id(c, a.id).await?.repo, "");
        update(c, a.id, &repo(" giosuel/a "), "a").await?;
        assert_eq!(get_by_id(c, a.id).await?.repo, "giosuel/a");
        // Saying the same again, or taking it away, is fine.
        update(c, b.id, &repo("giosuel/b"), "b").await?;
        update(c, a.id, &repo(""), "a").await?;
        Ok(())
    }

    #[test]
    fn slugs() {
        for ok in ["vinculum", "cold-trace", "p2"] {
            assert!(check_slug(ok).is_ok(), "{ok}");
        }
        for bad in ["", "Cold", "a b", "-x", "a/b", "ä", "all", "owner", "consultant"] {
            assert!(check_slug(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn projects_and_milestones() -> anyhow::Result<()> {
        let db = Db::open_memory();
        let mut conn = db.conn().await?;
        let c = &mut *conn;
        let p = create(c, "vinculum", "Vinculum", "admin").await?;
        assert!(create(c, "vinculum", "again", "admin").await.is_err());
        for reserved in RESERVED_SLUGS {
            assert!(create(c, reserved, "x", "admin").await.is_err(), "{reserved}");
        }
        // A product is one project's: nobody publishes as another's slug or product.
        let i = create(c, "imaginarium", "Imaginarium", "admin").await?;
        let product = |v: &str| ProjectPatch { build_product: Some(v.into()), ..Default::default() };
        assert!(update(c, p.id, &product("imaginarium"), "admin").await.is_err());
        assert!(update(c, p.id, &product("Bad Name"), "admin").await.is_err());
        update(c, i.id, &product("imag"), "admin").await?;
        assert!(update(c, p.id, &product("imag"), "admin").await.is_err());
        assert!(create(c, "imag", "x", "admin").await.is_err());
        assert_eq!(by_build_product(c, "imag").await?.map(|x| x.id), Some(i.id));
        assert!(by_build_product(c, "imaginarium").await?.is_none(), "it publishes as imag now");
        let changed = update(
            c,
            p.id,
            &ProjectPatch {
                stack: Some(vec!["Rust".into(), " Slint ".into(), "".into()]),
                status: None,
                ..Default::default()
            },
            "vinculum",
        )
        .await?;
        assert_eq!(changed, vec!["stack"]);
        assert_eq!(get(c, "vinculum").await?.unwrap().stack, vec!["Rust", "Slint"]);
        assert!(
            update(c, p.id, &ProjectPatch { status: Some("gone".into()), ..Default::default() }, "x").await.is_err()
        );

        let m = |name, before| NewMilestone { name, title: "t", description: "", parent: None, before };
        let m3 = add_milestone(c, p.id, &m("M3", None), "a").await?;
        let m4 = add_milestone(c, p.id, &m("M4", None), "a").await?;
        let p4 = add_milestone(c, p.id, &m("P4", Some(m4.id)), "a").await?;
        let names: Vec<_> = milestones(c, p.id).await?.into_iter().map(|m| m.name).collect();
        assert_eq!(names, ["M3", "P4", "M4"]);
        assert!(add_milestone(c, p.id, &m("M4", None), "a").await.is_err());

        let k1 = add_milestone(
            c,
            p.id,
            &NewMilestone { name: "K1", title: "k", description: "", parent: Some(m4.id), before: None },
            "a",
        )
        .await?;
        assert_eq!(find_milestone(c, p.id, "k1").await?.id, k1.id);
        assert_eq!(find_milestone(c, p.id, "M4/K1").await?.id, k1.id);

        let closed = update_milestone(
            c,
            &m3,
            &MilestonePatch { state: Some("closed".into()), tag: Some("v0.0.4-m3".into()), ..Default::default() },
            "a",
        )
        .await?;
        assert_eq!(closed.state, "closed");
        // Reopening needs no reason any more (the owner, 2026-11-12: agents edit freely).
        let open =
            update_milestone(c, &closed, &MilestonePatch { state: Some("active".into()), ..Default::default() }, "a")
                .await?;
        assert_eq!(open.state, "active");
        let closed =
            update_milestone(c, &open, &MilestonePatch { state: Some("closed".into()), ..Default::default() }, "a")
                .await?;
        let reopened = update_milestone(
            c,
            &closed,
            &MilestonePatch {
                state: Some("active".into()),
                reopened_because: Some("missed a fix".into()),
                ..Default::default()
            },
            "a",
        )
        .await?;
        assert_eq!(reopened.reopened_because, "missed a fix");

        // A rename follows a new milestone's rule: "M4/fixes" would read as a step of M4.
        for bad in ["P4/fixes", "a-name-that-is-much-too-long"] {
            let patch = MilestonePatch { name: Some(bad.into()), ..Default::default() };
            assert!(update_milestone(c, &p4, &patch, "a").await.is_err(), "{bad}");
        }
        assert!(find_milestone(c, p.id, "P4").await.is_ok());

        update_milestone(c, &p4, &MilestonePatch { move_before: Some("end".into()), ..Default::default() }, "a")
            .await?;
        let names: Vec<_> =
            milestones(c, p.id).await?.into_iter().filter(|m| m.parent_id.is_none()).map(|m| m.name).collect();
        assert_eq!(names, ["M3", "M4", "P4"]);
        Ok(())
    }
}
