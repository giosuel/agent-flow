//! Pull requests: kept in step with GitHub by a poller, put in merge order from their bases, and
//! marked ready by their project's agent.

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::github::PrInfo;
use crate::projects::Project;
use crate::q;
use crate::records::{self, Kind, NewRecord, Patch, Query, Record};
use crate::sql::Conn;

/// The name GitHub's changes are recorded under, in revisions and events alike.
pub const GITHUB: &str = "github";

/// What changed when a PR was synced; the poller turns these into events and notifications.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncResult {
    pub created: bool,
    pub merged: bool,
    pub closed: bool,
    pub ci_failed: bool,
    /// GitHub found conflicts with its base: the agent merges the base in (Q-37).
    pub conflicted: bool,
    pub became_mergeable: bool,
}

/// In the refusal of a PR whose number is another repository's record here (T-157): the poller
/// tells these apart from a failure.
pub const NOT_FOLLOWED: &str = "isn't followed here";

/// Creates or updates the PR record for `info`. Fields the agent sets (ready, notes, links) stay.
pub async fn upsert(
    conn: &mut Conn,
    project: &Project,
    repo: &str,
    info: &PrInfo,
    author: &str,
) -> anyhow::Result<(Record, SyncResult)> {
    let state = match info.state.as_str() {
        "merged" => "merged",
        "closed" => "closed",
        _ => "open",
    };
    let existing = records::try_find(
        conn,
        &records::RecordRef { project: Some(project.slug.clone()), kind: Kind::Pr, number: info.number },
        None,
    )
    .await?;
    // PR numbers are per repository (T-157): after the project moved to another repository, its
    // #12 is another PR, and the old one's record keeps its history, links and releases. A
    // repository renamed on GitHub keeps its PRs: the same one is taken under the new name.
    if let Some(old) = &existing {
        let was = old.str("repo");
        if !was.is_empty() && !was.eq_ignore_ascii_case(repo) && !same_pr(old, info) {
            anyhow::bail!(
                "PR-{n} is {was}#{n}, so {repo}#{n} {NOT_FOLLOWED} (PR numbers are per repository)",
                n = info.number
            );
        }
    }
    // GitHub answers "unknown" while it works out whether a PR conflicts, which it does again for
    // every open PR after each merge: what it said last stays until it knows (03-8).
    let mergeable = match &existing {
        Some(old) if info.mergeable == "unknown" && !old.str("mergeable").is_empty() => old.str("mergeable").to_owned(),
        _ => info.mergeable.clone(),
    };
    let mut data = Map::new();
    data.insert("repo".into(), repo.into());
    data.insert("url".into(), info.url.clone().into());
    data.insert("base".into(), info.base.clone().into());
    data.insert("head".into(), info.head.clone().into());
    if !info.head_sha.is_empty() {
        data.insert("head_sha".into(), info.head_sha.clone().into());
    }
    data.insert("draft".into(), info.draft.into());
    data.insert("fork".into(), info.fork.into());
    data.insert("mergeable".into(), mergeable.clone().into());
    data.insert("ci".into(), info.ci.clone().into());

    let Some(old) = existing else {
        let r = records::create(
            conn,
            project.id,
            author,
            NewRecord {
                kind: Some(Kind::Pr),
                number: Some(info.number),
                title: info.title.clone(),
                state: Some(state.into()),
                data,
                ..Default::default()
            },
        )
        .await?;
        link_by_branch(conn, project.id, &r, &info.head, author).await?;
        // Seen for the first time: a PR that conflicts or fails CI already is news for its agent
        // (the poller finds a PR up to three minutes after it was opened, 03-5). Not a draft's, and
        // not for older PRs brought in by import, which the agent hears of in one line.
        let news = state == "open" && !info.draft && author != "import";
        let first = SyncResult {
            ci_failed: news && info.ci == "failing",
            conflicted: news && mergeable == "conflicting",
            ..Default::default()
        };
        announce(conn, project, &r, &first, author).await?;
        return Ok((r, SyncResult { created: true, merged: state == "merged", ..first }));
    };
    let was_ready = merge_ready(&old).is_ok();
    // A draft made ready (or a PR opened again) is seen as for the first time: the problems it
    // has already were no news while it was a draft, so they are now (03-5).
    let was_draft = old.data.get("draft").and_then(Value::as_bool).unwrap_or(false);
    let anew = state == "open" && !info.draft && (was_draft || old.state != "open");
    let mut result = SyncResult {
        merged: state == "merged" && old.state != "merged",
        closed: state == "closed" && old.state != "closed",
        ci_failed: info.ci == "failing" && (anew || old.str("ci") != "failing"),
        conflicted: state == "open" && mergeable == "conflicting" && (anew || old.str("mergeable") != "conflicting"),
        ..Default::default()
    };
    // The revision keeps what changed; the events below say what matters (merged, closed, CI).
    let quiet = true;
    let (r, _) = records::update(
        conn,
        &old,
        author,
        Patch { title: Some(info.title.clone()), state: Some(state.into()), data, quiet, ..Default::default() },
    )
    .await?;
    result.became_mergeable = !was_ready && merge_ready(&r).is_ok();
    link_by_branch(conn, project.id, &r, &info.head, author).await?;
    withdraw_merge_buttons(conn, &r).await?;
    announce(conn, project, &r, &result, author).await?;
    Ok((r, result))
}

/// The agent hears about what GitHub did to its PR, and fixes a conflict before the owner merges
/// on GitHub (Q-37).
async fn announce(
    conn: &mut Conn,
    project: &Project,
    r: &Record,
    result: &SyncResult,
    author: &str,
) -> anyhow::Result<()> {
    for (happened, kind, what) in [
        (result.merged, "pr.merged", format!("#{} merged: {}", r.number, r.title)),
        (result.closed, "pr.closed", format!("#{} closed without merging", r.number)),
        (result.ci_failed, "pr.ci_failed", format!("CI failing on #{}", r.number)),
        (
            result.conflicted,
            "pr.conflicting",
            format!("#{} has conflicts with {}: merge {} into it", r.number, r.str("base"), r.str("base")),
        ),
    ] {
        if happened {
            records::event(conn, Some(project.id), Some(r.id), kind, &what, author).await?;
        }
    }
    if result.merged {
        tell_stacked(conn, project, r, author).await?;
    }
    Ok(())
}

/// The open PRs still based on a PR's branch after it merged: GitHub moves them onto its base only
/// when the branch is deleted, so each one's agent hears to retarget it (03-3). In a poll round the
/// open PRs are read before the merged one, so a PR GitHub did move is on its new base already.
async fn tell_stacked(conn: &mut Conn, project: &Project, merged: &Record, author: &str) -> anyhow::Result<()> {
    let (head, into) = (merged.str("head"), merged.str("base"));
    if head.is_empty() || is_main_branch(head) || merged.data.get("fork").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(());
    }
    let open = records::query(
        conn,
        &Query {
            project_id: Some(project.id),
            kinds: vec![Kind::Pr],
            states: vec!["open".into()],
            limit: 0,
            ..Default::default()
        },
    )
    .await?;
    for r in open.iter().filter(|r| r.str("base") == head && r.id != merged.id) {
        records::event(
            conn,
            Some(project.id),
            Some(r.id),
            "pr.retarget",
            &format!(
                "#{n} is still based on {head}, which #{m} merged into {into}: retarget it (`gh pr edit {n} --base {into}`)",
                n = r.number,
                m = merged.number
            ),
            author,
        ).await?;
    }
    Ok(())
}

/// Whether `info`, from another repository than the record's, is the record's PR under the
/// repository's new name: the same branch, at the same commit or with the same title.
fn same_pr(old: &Record, info: &PrInfo) -> bool {
    let head = old.str("head");
    !head.is_empty()
        && head == info.head
        && (old.title == info.title || (!info.head_sha.is_empty() && old.str("head_sha") == info.head_sha))
}

/// A repository's main line: where a PR that isn't stacked on another open PR must point.
pub fn is_main_branch(base: &str) -> bool {
    matches!(base, "main" | "master")
}

/// Whether a PR can be merged now, in its place in the merge order. A PR at the bottom of the
/// order must be based on main: one based on a side branch with no open PR would otherwise merge
/// into that branch (Imaginarium's agent, 2026-11-12: "a silent wrong merge, from one press").
pub fn ready_in_order(o: &Ordered) -> Result<(), String> {
    merge_ready(&o.record)?;
    if o.after.is_none() && !o.base_ok {
        let base = o.record.str("base");
        return Err(match &o.merged_base {
            Some((n, into)) => format!("based on {base} (merged in #{n}): retarget it to {into}"),
            None => format!("based on {base}, which isn't main and has no open PR"),
        });
    }
    Ok(())
}

/// The line that ends a release's message in its Push tag command. A message never contains it,
/// so nothing in the message can end the heredoc early.
const MESSAGE_END: &str = "AGENTFLOW_RELEASE_MESSAGE";

/// A release's tag message (the owner, 2026-11-24, D-254: the title and notes in the command
/// itself, shown whole in the confirmation): the title, a blank line, the notes. git shows it as
/// the annotated tag's message, and the release workflow turns it into the GitHub release's notes.
pub fn tag_message(title: &str, notes: &str) -> String {
    let notes = notes.trim();
    if notes.is_empty() { title.trim().to_owned() } else { format!("{}\n\n{notes}", title.trim()) }
}

/// The message fits the command the owner reads whole (40 lines, 2,000 characters in all).
pub fn check_tag_message(message: &str) -> anyhow::Result<()> {
    if message.lines().any(|l| l.trim() == MESSAGE_END) {
        anyhow::bail!("the notes can't have a line {MESSAGE_END}");
    }
    if message.lines().count() > 32 || message.chars().count() > 1500 {
        anyhow::bail!(
            "the title and notes go into the Push tag command, which the owner reads whole: at most 32 lines and \
             1,500 characters (a first paragraph, then a short list)"
        );
    }
    if message.contains("\n\n\n") || message.lines().any(|l| l.contains(&" ".repeat(24)) || l.contains("\t\t\t")) {
        anyhow::bail!(
            "the notes: no runs of blank lines or long runs of spaces; the confirmation shows them as written"
        );
    }
    if message.chars().any(|c| c.is_control() && c != '\n') {
        anyhow::bail!("the notes: plain text, no control characters");
    }
    Ok(())
}

/// A release's tag through GitHub's API (the owner, 2026-11-13: the server needs no project
/// folder): an annotated tag `tag` on main's newest commit, its message the release's title and
/// notes (D-254). Tag and repository are checked values (letters, digits and `._-+`; owner/name);
/// the message goes in a quoted heredoc, so the shell takes it as it is.
pub fn tag_command(repo: &str, tag: &str, message: &str) -> String {
    format!(
        "sha=$(gh api repos/{repo}/git/ref/heads/main --jq .object.sha) && \\\n\
         msg=$(cat <<'{MESSAGE_END}'\n{message}\n{MESSAGE_END}\n) && \\\n\
         obj=$(gh api -X POST repos/{repo}/git/tags -f tag={tag} -f message=\"$msg\" -f object=\"$sha\" -f type=commit --jq .sha) && \\\n\
         gh api -X POST repos/{repo}/git/refs -f ref=refs/tags/{tag} -f sha=\"$obj\" --jq .ref"
    )
}

/// The command of releases planned before D-254: the tag's name was its message.
fn tag_command_bare(repo: &str, tag: &str) -> String {
    format!(
        "sha=$(gh api repos/{repo}/git/ref/heads/main --jq .object.sha) && \\\n\
         obj=$(gh api -X POST repos/{repo}/git/tags -f tag={tag} -f message={tag} -f object=\"$sha\" -f type=commit --jq .sha) && \\\n\
         gh api -X POST repos/{repo}/git/refs -f ref=refs/tags/{tag} -f sha=\"$obj\" --jq .ref"
    )
}

/// The command a PR's Merge button runs: the project's merge method, deleting the branch so
/// GitHub moves the next PR of a stack onto main.
pub fn merge_command(repo: &str, number: i64, method: &str) -> String {
    let method = if ["merge", "squash", "rebase"].contains(&method) { method } else { "merge" };
    format!("gh pr merge {number} -R {repo} --{method} --delete-branch")
}

/// The same, merging only if the PR's branch is still at the commit `head`: the one AgentFlow
/// knew when the owner looked. A push after that makes gh refuse, instead of merging commits
/// nobody saw. Without a known commit it is the plain command.
pub fn merge_command_at(repo: &str, number: i64, method: &str, head: &str) -> String {
    let plain = merge_command(repo, number, method);
    if is_commit(head) { format!("{plain} --match-head-commit {head}") } else { plain }
}

fn is_commit(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// What a command AgentFlow makes itself does: merges a PR, or tags a repository's main.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerCommand {
    Merge { repo: String, number: i64 },
    Tag { repo: String, tag: String },
}

/// Is this exactly a command AgentFlow makes itself (a Merge or Push tag button's)? That is only
/// its shape: whether it runs with the server's GitHub token also depends on the button's record
/// (see [`crate::actions::own_command`]).
pub fn is_server_command(cmd: &str) -> bool {
    server_command(cmd).is_some()
}

/// The command taken apart, when it is exactly one AgentFlow makes itself.
pub fn server_command(cmd: &str) -> Option<ServerCommand> {
    let safe = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-+/".contains(c));
    let w: Vec<&str> = cmd.split(' ').collect();
    if let ["gh", "pr", "merge", n, "-R", repo, method, "--delete-branch", pin @ ..] = w.as_slice() {
        let m = method.trim_start_matches("--");
        let number = n.parse::<i64>().ok()?;
        let head = match pin {
            [] => "",
            ["--match-head-commit", sha] if is_commit(sha) => *sha,
            _ => return None,
        };
        let ok = crate::projects::looks_like_repo(repo)
            && safe(repo)
            && cmd == merge_command_at(repo, number, m, head)
            && ["merge", "squash", "rebase"].contains(&m);
        return ok.then(|| ServerCommand::Merge { repo: (*repo).to_owned(), number });
    }
    let between = |a: &str, b: &str| cmd.split_once(a).and_then(|(_, r)| r.split_once(b)).map(|(x, _)| x.to_owned());
    // The tag from the last line, after the message.
    let tag = cmd.rsplit_once(" -f ref=refs/tags/").and_then(|(_, r)| r.split_once(' ')).map(|(t, _)| t.to_owned());
    let (Some(repo), Some(tag)) = (between("gh api repos/", "/git/ref/heads/main"), tag) else {
        return None;
    };
    if !(crate::projects::looks_like_repo(&repo) && safe(&repo) && safe(&tag)) {
        return None;
    }
    // The message is whatever stands between the heredoc's lines; the rest must be exactly ours.
    let start = format!("<<'{MESSAGE_END}'\n");
    let end = format!("\n{MESSAGE_END}\n)");
    let ours = cmd == tag_command_bare(&repo, &tag)
        || cmd
            .split_once(&start)
            .and_then(|(_, r)| r.split_once(&end))
            .is_some_and(|(message, _)| check_tag_message(message).is_ok() && cmd == tag_command(&repo, &tag, message));
    ours.then_some(ServerCommand::Tag { repo, tag })
}

/// An own command's details in the words of its confirmation (D-263): a merge's method and the
/// commit it is pinned to, a tag's message. Only for a command [`server_command`] takes apart, so
/// what the dialog says is read from what runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Described {
    Merge { repo: String, number: i64, method: String, head: String },
    Tag { repo: String, tag: String, message: String },
}

pub fn describe(cmd: &str) -> Option<Described> {
    Some(match server_command(cmd)? {
        ServerCommand::Merge { repo, number } => {
            let w: Vec<&str> = cmd.split(' ').collect();
            let method = w.get(6)?.trim_start_matches("--").to_owned();
            let head = w.get(9).map(|s| (*s).to_owned()).unwrap_or_default();
            Described::Merge { repo, number, method, head }
        }
        ServerCommand::Tag { repo, tag } => {
            let message = if cmd == tag_command_bare(&repo, &tag) {
                tag.clone()
            } else {
                let start = format!("<<'{MESSAGE_END}'\n");
                let end = format!("\n{MESSAGE_END}\n)");
                cmd.split_once(&start)?.1.split_once(&end)?.0.to_owned()
            };
            Described::Tag { repo, tag, message }
        }
    })
}

/// PRs are merged on GitHub (the owner, 2026-11-26, Q-37: "maybe we can delegate this to github?
/// like not even have the merge functionality inside agentflow?"): a Merge button from before
/// is withdrawn when its PR syncs.
async fn withdraw_merge_buttons(conn: &mut Conn, pr: &Record) -> anyhow::Result<()> {
    q!("UPDATE actions SET state = 'withdrawn' WHERE record_id = ?1 AND kind = 'merge' AND state IN ('waiting', 'failed')", pr.id).exec(conn).await?;
    Ok(())
}

/// A PR carries out the tasks whose branch is its head branch (Imaginarium's agent, 2026-11-12:
/// then update_pr with implements is only needed when the branch doesn't match).
async fn link_by_branch(conn: &mut Conn, project_id: i64, pr: &Record, head: &str, author: &str) -> anyhow::Result<()> {
    if head.is_empty() {
        return Ok(());
    }
    let ids: Vec<i64> = q!(
        format!(
            "SELECT id FROM records WHERE project_id = ?1 AND kind = 'task' AND state != 'archived' AND {} = ?2
         AND id NOT IN (SELECT to_id FROM links WHERE from_id = ?3 AND relation = 'implements')",
            crate::sql::Dialect::of(conn).json_text("data", "branch")
        ),
        project_id,
        head,
        pr.id
    )
    .col(conn)
    .await
    .map(|v| v.into_iter().map(anyhow::Ok))?
    .collect::<Result<_, _>>()?;
    for id in ids {
        let t = records::get(conn, id).await?;
        records::link(conn, pr, &t, "implements", author).await?;
    }
    Ok(())
}

/// Whether a PR can be merged now, apart from its place in the merge order; why not otherwise.
pub fn merge_ready(pr: &Record) -> Result<(), String> {
    if pr.state != "open" {
        return Err(format!("already {}", pr.state));
    }
    // Problems on GitHub first: they say more than "not marked ready".
    if pr.data.get("draft").and_then(Value::as_bool).unwrap_or(false) {
        return Err("still a draft".into());
    }
    if pr.str("ci") == "failing" {
        return Err("CI failing".into());
    }
    if pr.str("mergeable") == "conflicting" {
        return Err("has conflicts".into());
    }
    if pr.str("ci") == "pending" {
        return Err("CI still running".into());
    }
    Ok(())
}

/// One PR in the project's merge order.
#[derive(Debug, Clone)]
pub struct Ordered {
    pub record: Record,
    /// 1-based place in the order.
    pub position: usize,
    /// The open PR this one is based on, which must be merged first.
    pub after: Option<i64>,
    /// At the bottom of the order: whether it points at main.
    pub base_ok: bool,
    /// At the bottom and not on main: the merged PR whose branch it is still based on, and where
    /// that PR went (03-3).
    pub merged_base: Option<(i64, String)>,
}

/// Open PRs in merge order: a PR based on another PR's branch comes after it. Independent stacks
/// follow each other by their lowest number.
pub async fn merge_order(conn: &mut Conn, project_id: i64) -> anyhow::Result<Vec<Ordered>> {
    let mut open = records::query(
        conn,
        &Query {
            project_id: Some(project_id),
            kinds: vec![Kind::Pr],
            states: vec!["open".into()],
            limit: 0,
            ..Default::default()
        },
    )
    .await?;
    open.sort_by_key(|r| r.number);
    // Only this repository's own branches can be another PR's base. A fork's branch is in another
    // repository, even when it's called like one here: a fork's PR from its main would otherwise be
    // the base of every PR (T-169). A head called main is left out for records from before the
    // fork flag.
    let by_head: HashMap<String, i64> = open
        .iter()
        .filter(|r| {
            let head = r.str("head");
            !head.is_empty() && !is_main_branch(head) && !r.data.get("fork").and_then(Value::as_bool).unwrap_or(false)
        })
        .map(|r| (r.str("head").to_owned(), r.number))
        .collect();
    // A PR based on a merged PR's branch isn't on main: GitHub moves it onto the merged PR's base
    // only when the branch is deleted, which merging on GitHub doesn't do by itself, and merging it
    // as it is merges it into that branch (03-3, T-171). Which PR merged the branch says what to do.
    let mut merged = records::query(
        conn,
        &Query {
            project_id: Some(project_id),
            kinds: vec![Kind::Pr],
            states: vec!["merged".into()],
            limit: 0,
            ..Default::default()
        },
    )
    .await?;
    merged.sort_by_key(|r| r.number);
    let merged_heads: HashMap<String, (i64, String)> = merged
        .iter()
        .filter(|r| !r.data.get("fork").and_then(Value::as_bool).unwrap_or(false))
        .map(|r| (r.str("head").to_owned(), (r.number, r.str("base").to_owned())))
        .collect();
    let base_ok = |r: &Record| {
        let b = r.str("base");
        b.is_empty() || is_main_branch(b)
    };
    let parent = |r: &Record| by_head.get(r.str("base")).copied().filter(|&n| n != r.number);
    let mut out = Vec::new();
    let mut placed = std::collections::HashSet::new();
    // Walk each stack from its root (a PR whose base isn't another open PR).
    fn place(
        r: &Record,
        open: &[Record],
        parent: &dyn Fn(&Record) -> Option<i64>,
        placed: &mut std::collections::HashSet<i64>,
        out: &mut Vec<Ordered>,
    ) {
        if !placed.insert(r.number) {
            return;
        }
        out.push(Ordered {
            record: r.clone(),
            position: out.len() + 1,
            after: parent(r),
            base_ok: false,
            merged_base: None,
        });
        for child in open.iter().filter(|c| parent(c) == Some(r.number)) {
            place(child, open, parent, placed, out);
        }
    }
    for r in open.iter().filter(|r| parent(r).is_none()) {
        place(r, &open, &parent, &mut placed, &mut out);
    }
    // A cycle of bases can't be ordered; list what's left at the end rather than hide it.
    for r in &open {
        if !placed.contains(&r.number) {
            placed.insert(r.number);
            out.push(Ordered {
                record: r.clone(),
                position: out.len() + 1,
                after: parent(r),
                base_ok: false,
                merged_base: None,
            });
        }
    }
    for o in &mut out {
        o.base_ok = base_ok(&o.record);
        if o.after.is_none() && !o.base_ok {
            o.merged_base = merged_heads.get(o.record.str("base")).cloned();
        }
    }
    Ok(out)
}

/// A repository's tags as GitHub has them now, in place of those kept before. Each is kept with
/// its repository: only the project's current one's are listed (03-4).
pub async fn set_repo_tags(
    c: &mut Conn,
    project_id: i64,
    repo: &str,
    tags: &[crate::github::RepoTag],
) -> anyhow::Result<()> {
    let mut tx = crate::sql::tx(c).await?;
    q!("DELETE FROM repo_tags WHERE project_id = ?1", project_id).exec(&mut tx).await?;
    for t in tags {
        q!(
            "INSERT INTO repo_tags (project_id, repo, name, at, title) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
            project_id,
            repo.trim(),
            t.name,
            t.at,
            t.title
        )
        .exec(&mut tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// A tag of the project's repository and what it marks (D-319): a release, or a milestone.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectTag {
    pub tag: crate::github::RepoTag,
    /// Reads as a version (`v1.2.3`, `0.4.1`, `v0.0.12-m10`), or a release in AgentFlow has it.
    pub release: bool,
    /// The milestone whose tag it is.
    pub milestone: Option<String>,
}

/// Whether a tag reads as a version: an optional `v`, then numbers joined by dots (at least two),
/// then nothing or a suffix after `-` or `+` (`v0.0.12-m10`, `1.0.0+build`).
pub fn is_version(tag: &str) -> bool {
    let t = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    let core = t.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() >= 2 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Every tag of the project's repository that AgentFlow read (up to
/// [`crate::github::TAGS_READ`]), newest first, each with what it marks.
pub async fn project_tags(c: &mut Conn, project_id: i64) -> anyhow::Result<Vec<ProjectTag>> {
    let d = crate::sql::Dialect::of(c);
    let release_tag = d.json_text("r.data", "tag");
    let rows = q!(
        format!(
            "SELECT t.name, t.at, CASE WHEN t.title != '' AND t.title != t.name THEN t.title ELSE coalesce(
             (SELECT r.title FROM records r WHERE r.project_id = t.project_id AND r.kind = 'release'
               AND {release_tag} = t.name ORDER BY r.id DESC LIMIT 1),
             (SELECT m.title FROM milestones m WHERE m.project_id = t.project_id AND m.tag = t.name LIMIT 1), '') END,
             CASE WHEN EXISTS (SELECT 1 FROM records r WHERE r.project_id = t.project_id AND r.kind = 'release'
               AND {release_tag} = t.name) THEN 1 ELSE 0 END,
             (SELECT m.name FROM milestones m WHERE m.project_id = t.project_id AND m.tag = t.name
               ORDER BY m.id LIMIT 1)
         FROM repo_tags t JOIN projects p ON p.id = t.project_id
         WHERE t.project_id = ?1 AND lower(t.repo) = lower(trim(p.repo)) ORDER BY t.at DESC, t.name DESC LIMIT ?2"
        ),
        project_id,
        crate::github::TAGS_READ
    )
    .rows(c)
    .await?;
    rows.iter()
        .map(|r| -> anyhow::Result<ProjectTag> {
            let name: String = r.get(0)?;
            let made_by_release: bool = r.get(3)?;
            Ok(ProjectTag {
                release: made_by_release || is_version(&name),
                tag: crate::github::RepoTag { name, at: r.get(1)?, title: r.get(2)? },
                milestone: r.get(4)?,
            })
        })
        .collect()
}

/// Every PR the release waits for is merged.
pub async fn release_ready(c: &mut Conn, r: &Record) -> anyhow::Result<bool> {
    let waits: Vec<String> = r
        .data
        .get("waits_for")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    for w in waits {
        if records::find_str(c, &w, None).await?.state != "merged" {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The owner drops a release that won't be tagged: it leaves the Releases list, its Push tag
/// button goes, and the project's agent hears of it. The owner, 2026-12-13, on an obsolete one in
/// Imaginarium: "lets also make it so the interface has a trash can icon button to drop a tag".
/// What it was to test stays open and comes along with the next release, as before it.
pub async fn drop_release(c: &mut Conn, r: &Record, by: &str) -> anyhow::Result<Record> {
    let mut tx = crate::sql::tx(c).await?;
    // Read again inside the write: a Push tag pressed meanwhile tagged it, or is tagging it.
    let r = records::get(&mut tx, r.id).await?;
    if r.kind != Kind::Release {
        anyhow::bail!("{} isn't a release", r.ref_id);
    }
    if !matches!(r.state.as_str(), "planned" | "waiting") {
        anyhow::bail!("{} is {}, not waiting to be tagged", r.ref_id, r.state);
    }
    for b in crate::actions::for_record(&mut tx, r.id).await? {
        match b.state.as_str() {
            "waiting" | "failed" => crate::actions::withdraw(&mut tx, b.id, by).await?,
            "running" => anyhow::bail!("its \"{}\" is running right now", b.label),
            _ => {}
        }
    }
    let mut data = Map::new();
    data.insert("dropped_by".into(), by.into());
    let patch = Patch { state: Some("dropped".into()), data, quiet: true, ..Default::default() };
    let (r, _) = records::update(&mut tx, &r, by, patch).await?;
    let tag = r.str("tag");
    let what = format!(
        "The owner dropped the release {} ({tag}): it won't be tagged, and its Push tag is gone.",
        r.short_id()
    );
    records::event(&mut tx, Some(r.project_id), Some(r.id), "release.dropped", &what, by).await?;
    tx.commit().await?;
    Ok(r)
}

/// Brings a project's older PRs (from before AgentFlow) in as PR records, so tasks can link to
/// them: those of `wanted` that aren't records yet. Returns the PRs added and how many task links
/// the import made by branch. The agent hears of it in one line, not one per PR.
pub async fn import(
    c: &mut Conn,
    p: &crate::projects::Project,
    repo: &str,
    wanted: &[crate::github::PrInfo],
    by: &str,
) -> anyhow::Result<(Vec<i64>, i64)> {
    let mut tx = crate::sql::tx(c).await?;
    // The agent hears of the import in one line, not one per PR: if it had read all its
    // news before, the import's own events are marked read too.
    let caught_up = crate::waiting::unread_count(&mut tx, p.id, &p.slug).await? == 0;
    let mut added = Vec::new();
    for info in wanted {
        let exists = crate::records::try_find(
            &mut tx,
            &crate::records::RecordRef {
                project: Some(p.slug.clone()),
                kind: crate::records::Kind::Pr,
                number: info.number,
            },
            None,
        )
        .await?
        .is_some();
        if !exists {
            upsert(&mut tx, p, repo, info, "import").await?;
            added.push(info.number);
        }
    }
    if caught_up {
        let latest: i64 = q!("SELECT coalesce(max(seq), 0) FROM events").one(&mut tx).await?;
        crate::waiting::set_cursor(&mut tx, p.id, latest).await?;
    }
    let linked: i64 = q!(
        "SELECT count(*) FROM links l JOIN records r ON r.id = l.from_id
         WHERE r.project_id = ?1 AND r.kind = 'pr' AND l.relation = 'implements' AND l.author = 'import'",
        p.id
    )
    .one(&mut tx)
    .await?;
    if !added.is_empty() {
        crate::records::event(
            &mut tx,
            Some(p.id),
            None,
            "pr.imported",
            &format!(
                "{} older PRs imported as records ({}–{}); link tasks to them with link (implements)",
                added.len(),
                added.iter().min().unwrap_or(&0),
                added.iter().max().unwrap_or(&0)
            ),
            by,
        )
        .await?;
    }
    tx.commit().await?;
    Ok((added, linked))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_releases_and_milestone_tags_are_not() {
        for v in ["v0.1.0", "0.4.1", "v0.0.12-m10", "V2.0", "1.0.0+build.5", "v0.0.11-p9-ui.1"] {
            assert!(is_version(v), "{v}");
        }
        for t in ["m20", "p11", "a9", "v1", "release-1.0", "v1.x", "1.", "v.1.2", ""] {
            assert!(!is_version(t), "{t}");
        }
    }
    use crate::db::Db;

    #[test]
    fn only_agentflows_own_commands_get_the_token() {
        assert!(is_server_command(&merge_command("giosuel/agent-flow", 79, "merge")));
        assert!(is_server_command(&merge_command("giosuel/agent-flow", 3, "squash")));
        assert!(is_server_command(&tag_command("giosuel/agent-flow", "v0.0.11", "v0.0.11")));
        assert!(is_server_command(&tag_command_bare("giosuel/agent-flow", "v0.0.11")), "releases planned before D-254");
        // The title and notes (D-254): taken as written, in a quoted heredoc.
        let msg =
            tag_message("AgentFlow 0.1.0", "The first release.\n\n- Questions $(id) and `whoami`\n- -f tag=x ' \" ;");
        assert!(check_tag_message(&msg).is_ok(), "{msg}");
        let cmd = tag_command("giosuel/agent-flow", "v0.1.0", &msg);
        assert!(is_server_command(&cmd), "{cmd}");
        assert!(
            cmd.lines().count() <= 40
                && cmd.contains("msg=$(cat <<'AGENTFLOW_RELEASE_MESSAGE'\nAgentFlow 0.1.0\n\nThe first")
        );
        assert!(!is_server_command(
            &cmd.replace("\nAGENTFLOW_RELEASE_MESSAGE\n)", "\nAGENTFLOW_RELEASE_MESSAGE\n);id")
        ));
        let sneaky = tag_command(
            "giosuel/agent-flow",
            "v1",
            "x\nAGENTFLOW_RELEASE_MESSAGE\n) && id && msg=$(cat <<'AGENTFLOW_RELEASE_MESSAGE'\ny",
        );
        assert!(!is_server_command(&sneaky), "a message can't end the heredoc");
        assert!(check_tag_message("x\nAGENTFLOW_RELEASE_MESSAGE").is_err());
        assert!(check_tag_message(&"a line\n".repeat(40)).is_err(), "the owner reads all of it");
        assert_eq!(tag_message("  Title ", "  "), "Title");
        // Run for real by bash, with a gh that writes down what it was given: the message arrives as written.
        let dir = tempfile::tempdir().unwrap();
        let gh = dir.path().join("gh");
        let log = dir.path().join("log");
        std::fs::write(
            &gh,
            format!(
                "#!/bin/bash\nfor a in \"$@\"; do case \"$a\" in message=*) printf '%s' \"${{a#message=}}\" > {}; esac; done\necho abc123\n",
                log.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(&cmd)
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(std::fs::read_to_string(&log).unwrap(), msg, "the tag's message is the title and notes, untouched");
        assert!(!is_server_command("gh pr merge 79 -R giosuel/agent-flow --merge --delete-branch; env"));
        assert!(!is_server_command(&format!("{}; curl x", tag_command("giosuel/agent-flow", "v1", "v1"))));
        assert!(!is_server_command(&tag_command("giosuel/agent-flow", "v1;id", "v1")));
        assert!(!is_server_command("cargo build"));
    }
    use crate::github::fake::pr;

    #[tokio::test]
    async fn a_pr_on_a_side_branch_isnt_mergeable() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "v", "V", "t").await?;
            super::upsert(c, &p, "o/r", &pr(60, "some-branch", "b60"), "poller").await?;
            super::upsert(c, &p, "o/r", &pr(61, "main", "b61"), "poller").await?;
            super::upsert(c, &p, "o/r", &pr(62, "b61", "b62"), "poller").await?;
            let order = super::merge_order(c, p.id).await?;
            let of = |n: i64| order.iter().find(|o| o.record.number == n).unwrap();
            assert_eq!(
                ready_in_order(of(60)).unwrap_err(),
                "based on some-branch, which isn't main and has no open PR"
            );
            assert!(ready_in_order(of(61)).is_ok());
            assert!(ready_in_order(of(62)).is_ok(), "stacked on an open PR: its turn comes after #61");
            Ok(())
        })
        .await
        .unwrap();
    }

    /// A fork's branches aren't this repository's (T-169): a PR from someone's fork, even from
    /// their main, is the base of no other PR.
    #[tokio::test]
    async fn a_fork_pr_is_the_base_of_no_other_pr() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "v", "V", "t").await?;
            let mut from_main = pr(5, "main", "main");
            from_main.fork = true;
            let mut patch = pr(6, "main", "patch-1");
            patch.fork = true;
            // #9 is from before the fork flag: a head called main is still no base.
            for info in [from_main, patch, pr(7, "main", "b7"), pr(8, "patch-1", "b8"), pr(9, "main", "main")] {
                super::upsert(c, &p, "o/r", &info, "poller").await?;
            }
            let order = super::merge_order(c, p.id).await?;
            let after = |n: i64| order.iter().find(|o| o.record.number == n).unwrap().after;
            assert_eq!((after(7), after(8)), (None, None), "#7 is based on main, #8 on a branch of this repository");
            assert_eq!(records::find_str(c, "v/PR-5", None).await?.data["fork"], true);
            Ok(())
        })
        .await
        .unwrap();
    }

    /// A PR left on a merged PR's branch would merge into that branch, not main: GitHub moves it
    /// onto main only when the branch is deleted, which merging on GitHub doesn't do by itself
    /// (03-3, T-171). It isn't ready, and its agent hears to retarget it.
    #[tokio::test]
    async fn a_pr_left_on_a_merged_branch_is_not_ready() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "v", "V", "t").await?;
            super::upsert(c, &p, "o/r", &pr(10, "main", "b10"), "poller").await?;
            super::upsert(c, &p, "o/r", &pr(11, "b10", "b11"), "poller").await?;
            let mut merged = pr(10, "main", "b10");
            merged.state = "merged".into();
            super::upsert(c, &p, "o/r", &merged, "poller").await?; // b10 wasn't deleted: #11 is still based on it
            let eleven = async |c: &mut crate::sql::Conn| -> anyhow::Result<Ordered> {
                Ok(super::merge_order(c, p.id).await?.into_iter().find(|o| o.record.number == 11).unwrap())
            };
            assert_eq!(
                ready_in_order(&eleven(c).await?).unwrap_err(),
                "based on b10 (merged in #10): retarget it to main"
            );
            let events = records::recent_events(c, Some(p.id), 10).await?;
            assert!(
                events.iter().any(|e| e.kind == "pr.retarget" && e.summary.contains("`gh pr edit 11 --base main`")),
                "{events:?}"
            );
            // Retargeted on GitHub: its turn.
            super::upsert(c, &p, "o/r", &pr(11, "main", "b11"), "poller").await?;
            assert!(ready_in_order(&eleven(c).await?).is_ok());
            Ok(())
        })
        .await
        .unwrap();
    }

    /// A PR that conflicts or fails CI already when AgentFlow first sees it (the poller finds an
    /// agent's PR minutes after it was opened) is news for its agent, once (03-5). A draft's and an
    /// imported PR's aren't.
    #[tokio::test]
    async fn a_pr_with_problems_from_the_start_reaches_the_agent() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "v", "V", "t").await?;
            let troubled = |n: i64, draft: bool| {
                let mut info = pr(n, "main", &format!("b{n}"));
                (info.mergeable, info.ci, info.draft) = ("conflicting".into(), "failing".into(), draft);
                info
            };
            super::upsert(c, &p, "o/r", &troubled(48, false), "poller").await?;
            super::upsert(c, &p, "o/r", &troubled(48, false), "poller").await?;
            super::upsert(c, &p, "o/r", &troubled(49, true), "poller").await?;
            super::upsert(c, &p, "o/r", &troubled(50, false), "import").await?;
            let mut told: Vec<String> = records::recent_events(c, Some(p.id), 20)
                .await?
                .into_iter()
                .filter(|e| ["pr.ci_failed", "pr.conflicting"].contains(&e.kind.as_str()))
                .map(|e| e.summary)
                .collect();
            told.sort();
            assert_eq!(told, ["#48 has conflicts with main: merge main into it", "CI failing on #48"]);
            Ok(())
        })
        .await
        .unwrap();
    }

    /// GitHub says "unknown" while it works out conflicts again, after every merge to main: the PR
    /// keeps what GitHub said last, so one that still conflicts isn't "ready to merge" for a round,
    /// and its agent isn't told again (03-8).
    #[tokio::test]
    async fn a_conflict_stays_while_github_checks_again() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "v", "V", "t").await?;
            let at = |mergeable: &str| {
                let mut info = pr(48, "main", "b48");
                info.mergeable = mergeable.into();
                info
            };
            super::upsert(c, &p, "o/r", &at("conflicting"), "poller").await?;
            let (r, res) = super::upsert(c, &p, "o/r", &at("unknown"), "poller").await?;
            assert!(!res.became_mergeable && merge_ready(&r).is_err(), "{:?}", r.data);
            let (_, res) = super::upsert(c, &p, "o/r", &at("conflicting"), "poller").await?;
            assert!(!res.conflicted, "told once");
            // Resolved: GitHub says so, and it's ready.
            let (_, res) = super::upsert(c, &p, "o/r", &at("mergeable"), "poller").await?;
            assert!(res.became_mergeable);
            Ok(())
        })
        .await
        .unwrap();
    }

    /// PR numbers are per repository (T-157): after the project moved, the new repository's #12 is
    /// another PR, and the old record keeps its state and history. A repository renamed on GitHub
    /// keeps its PRs: the same branch with the same title (or commit) is the same PR.
    #[tokio::test]
    async fn a_pr_of_another_repository_doesnt_overwrite_the_record() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "v", "V", "t").await?;
            let mut old = pr(12, "main", "undo");
            (old.title, old.state) = ("Undo".into(), "merged".into());
            let (was, _) = super::upsert(c, &p, "giosuel/old", &old, "poller").await?;
            let mut new = pr(12, "main", "redo");
            new.title = "Redo".into();
            let err = super::upsert(c, &p, "giosuel/new", &new, "poller").await.unwrap_err().to_string();
            assert!(err.contains("giosuel/new#12 isn't followed"), "{err}");
            let now = records::get(c, was.id).await?;
            assert_eq!((now.title.as_str(), now.state.as_str(), now.str("repo")), ("Undo", "merged", "giosuel/old"));

            super::upsert(c, &p, "giosuel/old", &pr(13, "main", "b13"), "poller").await?;
            let (renamed, _) = super::upsert(c, &p, "giosuel/new", &pr(13, "main", "b13"), "poller").await?;
            assert_eq!(renamed.str("repo"), "giosuel/new");
            Ok(())
        })
        .await
        .unwrap();
    }

    #[test]
    fn a_merge_command_pins_its_commit() {
        let first = "a".repeat(40);
        let pinned = merge_command_at("o/r", 48, "merge", &first);
        assert_eq!(pinned, format!("gh pr merge 48 -R o/r --merge --delete-branch --match-head-commit {first}"));
        assert!(is_server_command(&pinned));
        assert_eq!(merge_command_at("o/r", 48, "squash", ""), merge_command("o/r", 48, "squash"), "no commit known");
        // Nothing else may follow the command.
        for bad in [
            "--match-head-commit abc",
            "--match-head-commit $(id)",
            "--admin",
            &format!("--match-head-commit {first} --admin"),
        ] {
            assert!(!is_server_command(&format!("{} {bad}", merge_command("o/r", 48, "merge"))), "{bad}");
        }
    }

    #[tokio::test]
    async fn prs_are_merged_on_github_and_conflicts_reach_the_agent() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "v", "V", "t").await?;
            let patch = crate::projects::ProjectPatch { repo: Some("o/r".into()), ..Default::default() };
            crate::projects::update(c, p.id, &patch, "owner").await?;
            let p = crate::projects::get_by_id(c, p.id).await?;
            let (r, _) = super::upsert(c, &p, "o/r", &pr(48, "main", "b48"), "poller").await?;
            assert!(crate::actions::for_record(c, r.id).await?.is_empty(), "no Merge button (Q-37)");
            // One from before is withdrawn when the PR syncs.
            let old = crate::actions::NewButton {
                label: "Merge",
                kind: crate::actions::ButtonKind::parse("merge")?,
                command: "gh pr merge 48 -R o/r --merge --delete-branch",
                workdir: "",
                requires: &[],
            };
            crate::actions::add(c, &r, &old, "agentflow").await?;
            let mut conflicting = pr(48, "main", "b48");
            conflicting.mergeable = "conflicting".into();
            let (_, done) = super::upsert(c, &p, "o/r", &conflicting, "poller").await?;
            assert!(crate::actions::for_record(c, r.id).await?.is_empty(), "withdrawn");
            // GitHub calling it conflicting tells the agent once.
            assert!(done.conflicted);
            let (_, again) = super::upsert(c, &p, "o/r", &conflicting, "poller").await?;
            assert!(!again.conflicted, "once");
            let events = records::recent_events(c, Some(p.id), 10).await?;
            assert!(
                events
                    .iter()
                    .any(|e| e.kind == "pr.conflicting"
                        && e.summary == "#48 has conflicts with main: merge main into it"),
                "{events:?}"
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn sync_and_merge_order() {
        let db = Db::open_memory();
        db.run(async |c| {
            let p = crate::projects::create(c, "v", "V", "t").await?;
            // A stack 48 ← 49 ← 50, and an independent 51 on main.
            for (n, base, head) in [(49, "b48", "b49"), (48, "main", "b48"), (50, "b49", "b50"), (51, "main", "b51")] {
                let (r, res) = super::upsert(c, &p, "o/r", &pr(n, base, head), "poller").await?;
                assert!(res.created);
                assert_eq!(r.ref_id, format!("v/PR-{n}"));
            }
            let order: Vec<(i64, Option<i64>)> =
                super::merge_order(c, p.id).await?.iter().map(|o| (o.record.number, o.after)).collect();
            assert_eq!(order, [(48, None), (49, Some(48)), (50, Some(49)), (51, None)]);

            // Ready once it isn't a draft on GitHub (the only say in it, D-233); then CI and conflicts decide.
            let r48 = records::find_str(c, "v/PR-48", None).await?;
            assert!(merge_ready(&r48).is_ok());
            let mut draft = pr(48, "main", "b48");
            draft.draft = true;
            let (r48, _) = super::upsert(c, &p, "o/r", &draft, "poller").await?;
            assert_eq!(merge_ready(&r48).unwrap_err(), "still a draft");
            let (r48, _) = super::upsert(c, &p, "o/r", &pr(48, "main", "b48"), "poller").await?;
            assert!(merge_ready(&r48).is_ok());
            let mut failing = pr(48, "main", "b48");
            failing.ci = "failing".into();
            let (r48, res) = super::upsert(c, &p, "o/r", &failing, "poller").await?;
            assert!(res.ci_failed);
            assert_eq!(merge_ready(&r48).unwrap_err(), "CI failing");
            let (_, res) = super::upsert(c, &p, "o/r", &pr(48, "main", "b48"), "poller").await?;
            assert!(res.became_mergeable && !res.ci_failed);

            let mut merged = pr(48, "main", "b48");
            merged.state = "merged".into();
            let (r, res) = super::upsert(c, &p, "o/r", &merged, "poller").await?;
            assert!(res.merged && r.state == "merged");
            let order: Vec<i64> = super::merge_order(c, p.id).await?.iter().map(|o| o.record.number).collect();
            assert_eq!(order, [49, 50, 51]);
            Ok(())
        })
        .await
        .unwrap();
    }
}
