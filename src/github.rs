//! What AgentFlow asks GitHub, through the `gh` CLI (already signed in with the owner's limited
//! token on this machine). Behind a trait so tests can use a fake.

use std::future::Future;
use std::pin::Pin;

use anyhow::{Context, bail};
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrInfo {
    pub number: i64,
    pub title: String,
    pub url: String,
    /// open, merged or closed
    pub state: String,
    pub draft: bool,
    pub base: String,
    pub head: String,
    /// The commit the head branch is at ("" when not known): what a Merge button pins.
    pub head_sha: String,
    /// From another repository (someone's fork): its head branch isn't one of this repository's.
    pub fork: bool,
    /// mergeable, conflicting or unknown
    pub mergeable: String,
    /// passing, failing, pending or none
    pub ci: String,
}

/// A PR or issue on someone else's repository, as the watcher sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemInfo {
    pub title: String,
    pub url: String,
    pub is_pr: bool,
    /// open, closed or merged
    pub state: String,
    /// Comments on the conversation.
    pub comments: i64,
    /// A PR's reviews (approve, request changes, or a review with comments); 0 for an issue.
    pub reviews: i64,
    /// Comments on a PR's lines of code; 0 for an issue.
    pub review_comments: i64,
}

/// A pull request as a list shows it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoPr {
    pub number: i64,
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub additions: i64,
    #[serde(default)]
    pub deletions: i64,
    #[serde(default, deserialize_with = "file_paths")]
    pub files: Vec<String>,
    #[serde(default, deserialize_with = "login")]
    pub author: String,
    /// When it was opened, or merged for a merged one (RFC 3339).
    #[serde(default, alias = "mergedAt")]
    pub created_at: String,
    /// The commit the PR's branch is at: Merge only merges what the owner saw.
    #[serde(default)]
    pub head_ref_oid: String,
}

fn file_paths<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let v: Vec<serde_json::Value> = Deserialize::deserialize(d)?;
    Ok(v.iter().filter_map(|f| f.get("path").and_then(|p| p.as_str()).map(str::to_owned)).collect())
}

fn login<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v: serde_json::Value = Deserialize::deserialize(d)?;
    Ok(v.get("login").and_then(|l| l.as_str()).unwrap_or("").to_owned())
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait GitHub: Send + Sync {
    fn pr<'a>(&'a self, repo: &'a str, number: i64) -> BoxFuture<'a, anyhow::Result<PrInfo>>;
    fn open_prs<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, anyhow::Result<Vec<PrInfo>>>;
    fn item<'a>(&'a self, repo: &'a str, number: i64) -> BoxFuture<'a, anyhow::Result<ItemInfo>>;
    /// Open PRs, or the most recently merged ones.
    fn repo_prs<'a>(&'a self, repo: &'a str, merged: bool) -> BoxFuture<'a, anyhow::Result<Vec<RepoPr>>>;
    /// Merges a PR (the owner's Merge button) and deletes its branch, but only if
    /// its branch is still at `head`: a push after the owner looked makes it fail.
    fn merge<'a>(&'a self, repo: &'a str, number: i64, head: &'a str) -> BoxFuture<'a, anyhow::Result<String>>;
    /// Whether the repository has this tag already (pushed by hand, or by an earlier press).
    fn tag_exists<'a>(&'a self, repo: &'a str, tag: &'a str) -> BoxFuture<'a, anyhow::Result<bool>>;
    /// The repository's newest tags (up to 100), newest first.
    fn tags<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, anyhow::Result<Vec<RepoTag>>>;
}

/// A tag of a repository: its name, when it was made (the tagger's date, or the commit's for a
/// lightweight tag), and the first line of its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoTag {
    pub name: String,
    pub at: i64,
    pub title: String,
}

/// How many of a repository's tags AgentFlow reads: [`TAGS_QUERY`]'s `first`.
pub const TAGS_READ: i64 = 100;

/// The newest tags, by the date of the commit they point at; the dates of annotated tags are
/// their tagger's.
const TAGS_QUERY: &str = "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { \
    refs(refPrefix: \"refs/tags/\", first: 100, orderBy: {field: TAG_COMMIT_DATE, direction: DESC}) { nodes { name \
    target { __typename ... on Tag { message tagger { date } } ... on Commit { committedDate } } } } } }";

/// Reads `gh api graphql`'s answer to [`TAGS_QUERY`].
fn parse_tags(out: &[u8]) -> anyhow::Result<Vec<RepoTag>> {
    let v: serde_json::Value = serde_json::from_slice(out).context("reading gh's answer")?;
    let nodes = v.pointer("/data/repository/refs/nodes").and_then(|n| n.as_array()).context("no tags in the answer")?;
    let time = |s: Option<&str>| {
        s.and_then(|s| time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok())
            .map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64)
            .unwrap_or(0)
    };
    Ok(nodes
        .iter()
        .filter_map(|n| {
            let name = n.get("name")?.as_str()?.to_owned();
            let t = n.get("target")?;
            let at = time(
                t.pointer("/tagger/date").and_then(|d| d.as_str()).or(t.get("committedDate").and_then(|d| d.as_str())),
            );
            let title = t.get("message").and_then(|m| m.as_str()).and_then(|m| m.lines().next()).unwrap_or("");
            Some(RepoTag { name, at, title: title.trim().chars().take(120).collect() })
        })
        .collect())
}

const FIELDS: &str =
    "number,title,url,state,isDraft,baseRefName,headRefName,headRefOid,isCrossRepository,mergeable,statusCheckRollup";
/// The same without CI: a fine-grained token without the "checks" permission on a repository
/// gets "Resource not accessible" for statusCheckRollup, and then nothing else either.
const FIELDS_NO_CI: &str =
    "number,title,url,state,isDraft,baseRefName,headRefName,headRefOid,isCrossRepository,mergeable";

/// Runs a `gh pr` query, and once more without CI status when the token may not read checks.
async fn pr_query(args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let mut with = args.to_vec();
    with.extend(["--json", FIELDS]);
    match GhCli::run(&with).await {
        Err(e) if e.to_string().contains("Resource not accessible") => {
            let mut without = args.to_vec();
            without.extend(["--json", FIELDS_NO_CI]);
            GhCli::run(&without).await
        }
        other => other,
    }
}

/// Every PR of a repository, any state, newest first (for `flow import-prs`), without CI (history
/// doesn't need it). Run like the poller's: by the server with its own token, or as the agents'
/// user with their `gh` login, which the server's user doesn't have on an install of its own
/// (06-11). Up to 5 minutes: a thousand PRs are ten pages.
pub async fn all_prs(repo: &str, limit: u32) -> anyhow::Result<Vec<PrInfo>> {
    check_repo(repo)?;
    let limit = limit.to_string();
    let args = ["pr", "list", "-R", repo, "--state", "all", "--limit", &limit, "--json", FIELDS_NO_CI];
    let out = GhCli::run_for(&args, 300).await?;
    let prs: Vec<GhPr> = serde_json::from_slice(&out).context("reading gh's answer")?;
    Ok(prs.into_iter().map(PrInfo::from).collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPr {
    number: i64,
    title: String,
    url: String,
    state: String,
    #[serde(default)]
    is_draft: bool,
    base_ref_name: String,
    head_ref_name: String,
    #[serde(default)]
    head_ref_oid: String,
    #[serde(default)]
    is_cross_repository: bool,
    #[serde(default)]
    mergeable: String,
    #[serde(default)]
    status_check_rollup: Vec<serde_json::Value>,
}

impl From<GhPr> for PrInfo {
    fn from(p: GhPr) -> Self {
        PrInfo {
            number: p.number,
            title: p.title,
            url: p.url,
            state: p.state.to_lowercase(),
            draft: p.is_draft,
            base: p.base_ref_name,
            head: p.head_ref_name,
            head_sha: p.head_ref_oid,
            fork: p.is_cross_repository,
            mergeable: p.mergeable.to_lowercase(),
            ci: ci_state(&p.status_check_rollup),
        }
    }
}

/// Folds GitHub's checks into one word. Check runs have a conclusion; commit statuses a state.
fn ci_state(checks: &[serde_json::Value]) -> String {
    if checks.is_empty() {
        return "none".into();
    }
    let mut pending = false;
    for c in checks {
        let s = |k: &str| c.get(k).and_then(|v| v.as_str()).unwrap_or("").to_uppercase();
        let verdict = if c.get("conclusion").is_some() || c.get("status").is_some() {
            if s("status") != "COMPLETED" && !s("status").is_empty() { "PENDING".to_owned() } else { s("conclusion") }
        } else {
            s("state")
        };
        match verdict.as_str() {
            "SUCCESS" | "NEUTRAL" | "SKIPPED" => {}
            "PENDING" | "EXPECTED" | "QUEUED" | "IN_PROGRESS" | "" => pending = true,
            _ => return "failing".into(),
        }
    }
    if pending { "pending".into() } else { "passing".into() }
}

/// The real thing: runs `gh`.
pub struct GhCli;

impl GhCli {
    /// As the agents' user, with its `gh` login (see [`crate::hands`]).
    async fn run(args: &[&str]) -> anyhow::Result<Vec<u8>> {
        Self::run_for(args, 60).await
    }

    /// The same, with a time limit of `secs`.
    async fn run_for(args: &[&str], secs: u64) -> anyhow::Result<Vec<u8>> {
        let late =
            || format!("gh took longer than {}", if secs == 60 { "a minute".into() } else { format!("{secs} s") });
        // With the server's own token, gh runs here: the token never reaches the agents' user.
        let env = crate::secrets::gh_env();
        if !env.is_empty() {
            let out = tokio::time::timeout(
                std::time::Duration::from_secs(secs),
                tokio::process::Command::new("gh")
                    .args(args)
                    .envs(env)
                    .env("GH_PROMPT_DISABLED", "1")
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .with_context(late)?
            .context("running gh (is it installed for the server's user?)")?;
            if !out.status.success() {
                bail!("gh {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim());
            }
            return Ok(out.stdout);
        }
        let argv = std::iter::once("gh").chain(args.iter().copied()).map(String::from).collect();
        let out: crate::hands::ExecOut =
            crate::hands::run_async(crate::hands::Job::Exec { argv, cwd: None, timeout_s: secs }).await?;
        if out.timed_out {
            bail!(late());
        }
        if !out.success() {
            bail!("gh {}: {}", args.first().unwrap_or(&""), out.stderr.trim());
        }
        Ok(out.stdout.into_bytes())
    }
}

pub fn check_repo(repo: &str) -> anyhow::Result<()> {
    let ok = repo.split('/').count() == 2
        && repo.split('/').all(|p| {
            !p.is_empty()
                && p != "."
                && p != ".."
                && !p.starts_with('-')
                && p.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        });
    if !ok {
        bail!("{repo:?} isn't a GitHub repository like owner/name");
    }
    Ok(())
}

fn check_number(number: i64) -> anyhow::Result<()> {
    if number <= 0 {
        bail!("#{number} isn't a pull request or issue number");
    }
    Ok(())
}

#[derive(Deserialize)]
struct GhIssue {
    title: String,
    html_url: String,
    state: String,
    comments: i64,
    pull_request: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct GhPull {
    merged: bool,
    review_comments: i64,
}

impl GitHub for GhCli {
    fn repo_prs<'a>(&'a self, repo: &'a str, merged: bool) -> BoxFuture<'a, anyhow::Result<Vec<RepoPr>>> {
        Box::pin(async move {
            check_repo(repo)?;
            let (state, fields, limit) = if merged {
                ("merged", "number,title,url,additions,deletions,files,author,mergedAt,headRefOid", "5")
            } else {
                ("open", "number,title,url,additions,deletions,files,author,createdAt,headRefOid", "50")
            };
            let out =
                Self::run(&["pr", "list", "-R", repo, "--state", state, "--limit", limit, "--json", fields]).await?;
            serde_json::from_slice(&out).context("reading gh's answer")
        })
    }

    fn merge<'a>(&'a self, repo: &'a str, number: i64, head: &'a str) -> BoxFuture<'a, anyhow::Result<String>> {
        Box::pin(async move {
            check_repo(repo)?;
            check_number(number)?;
            if head.len() != 40 || !head.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!("the pull request's commit isn't known; reload the page");
            }
            let n = number.to_string();
            let out =
                Self::run(&["pr", "merge", &n, "-R", repo, "--merge", "--delete-branch", "--match-head-commit", head])
                    .await?;
            Ok(String::from_utf8_lossy(&out).trim().to_owned())
        })
    }

    fn item<'a>(&'a self, repo: &'a str, number: i64) -> BoxFuture<'a, anyhow::Result<ItemInfo>> {
        Box::pin(async move {
            check_repo(repo)?;
            check_number(number)?;
            // The issues endpoint answers for PRs too; only a PR's own endpoints know "merged", the
            // comments on lines of code and the reviews (which aren't comments to GitHub).
            let out = Self::run(&["api", &format!("repos/{repo}/issues/{number}")]).await?;
            let i: GhIssue = serde_json::from_slice(&out).context("reading gh's answer")?;
            let is_pr = i.pull_request.is_some();
            let mut info = ItemInfo {
                title: i.title,
                url: i.html_url,
                is_pr,
                state: i.state.to_lowercase(),
                comments: i.comments,
                ..Default::default()
            };
            if is_pr {
                let out = Self::run(&["api", &format!("repos/{repo}/pulls/{number}")]).await?;
                let p: GhPull = serde_json::from_slice(&out).context("reading gh's answer")?;
                if p.merged {
                    info.state = "merged".into();
                }
                info.review_comments = p.review_comments;
                // One length per page of 30.
                let out = Self::run(&[
                    "api",
                    "--paginate",
                    &format!("repos/{repo}/pulls/{number}/reviews"),
                    "--jq",
                    "length",
                ])
                .await?;
                info.reviews = String::from_utf8_lossy(&out).lines().filter_map(|l| l.trim().parse::<i64>().ok()).sum();
            }
            Ok(info)
        })
    }

    fn pr<'a>(&'a self, repo: &'a str, number: i64) -> BoxFuture<'a, anyhow::Result<PrInfo>> {
        Box::pin(async move {
            check_repo(repo)?;
            check_number(number)?;
            let n = number.to_string();
            let out = pr_query(&["pr", "view", &n, "-R", repo]).await?;
            Ok(serde_json::from_slice::<GhPr>(&out).context("reading gh's answer")?.into())
        })
    }

    fn open_prs<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, anyhow::Result<Vec<PrInfo>>> {
        Box::pin(async move {
            check_repo(repo)?;
            let out = pr_query(&["pr", "list", "-R", repo, "--state", "open", "--limit", "100"]).await?;
            let prs: Vec<GhPr> = serde_json::from_slice(&out).context("reading gh's answer")?;
            Ok(prs.into_iter().map(Into::into).collect())
        })
    }

    fn tags<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, anyhow::Result<Vec<RepoTag>>> {
        Box::pin(async move {
            check_repo(repo)?;
            let (owner, name) = repo.split_once('/').context("a repository is owner/name")?;
            let out = Self::run(&[
                "api",
                "graphql",
                "-f",
                &format!("query={TAGS_QUERY}"),
                "-f",
                &format!("owner={owner}"),
                "-f",
                &format!("name={name}"),
            ])
            .await?;
            parse_tags(&out)
        })
    }

    fn tag_exists<'a>(&'a self, repo: &'a str, tag: &'a str) -> BoxFuture<'a, anyhow::Result<bool>> {
        Box::pin(async move {
            check_repo(repo)?;
            if tag.is_empty() || !tag.chars().all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c)) {
                bail!("{tag:?} isn't a tag name");
            }
            // matching-refs answers an empty list rather than 404, but matches by prefix
            // ("v0.0.1" finds "v0.0.10"), so the exact ref is looked for in it.
            let out =
                Self::run(&["api", &format!("repos/{repo}/git/matching-refs/tags/{tag}"), "--jq", ".[].ref"]).await?;
            let want = format!("refs/tags/{tag}");
            Ok(String::from_utf8_lossy(&out).lines().any(|l| l.trim() == want))
        })
    }
}

#[cfg(test)]
pub mod fake {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    /// A GitHub that answers from a map tests can change.
    #[derive(Default)]
    pub struct FakeGitHub {
        pub items: Mutex<HashMap<(String, i64), ItemInfo>>,
        pub repo_open: Mutex<Vec<RepoPr>>,
        pub merged: Mutex<Vec<i64>>,
        pub prs: Mutex<HashMap<(String, i64), PrInfo>>,
        /// PRs reported merged the next time they're fetched one by one (as after a merge button).
        pub merge_on_fetch: Mutex<std::collections::HashSet<i64>>,
        /// Tags on GitHub, as (repo, tag).
        pub tags: Mutex<std::collections::HashSet<(String, String)>>,
        /// Each repository's tags as the Pull requests tab lists them, newest first.
        pub tag_list: Mutex<HashMap<String, Vec<RepoTag>>>,
    }

    impl FakeGitHub {
        pub fn set(&self, repo: &str, pr: PrInfo) {
            self.prs.lock().unwrap().insert((repo.into(), pr.number), pr);
        }
    }

    impl GitHub for FakeGitHub {
        fn pr<'a>(&'a self, repo: &'a str, number: i64) -> BoxFuture<'a, anyhow::Result<PrInfo>> {
            let merge = self.merge_on_fetch.lock().unwrap().contains(&number);
            let r =
                self.prs.lock().unwrap().get(&(repo.to_owned(), number)).cloned().context("no such PR").map(|mut p| {
                    if merge {
                        p.state = "merged".into();
                    }
                    p
                });
            Box::pin(async move { r })
        }

        fn repo_prs<'a>(&'a self, _repo: &'a str, merged: bool) -> BoxFuture<'a, anyhow::Result<Vec<RepoPr>>> {
            let done = self.merged.lock().unwrap().clone();
            let list: Vec<RepoPr> =
                self.repo_open.lock().unwrap().iter().filter(|p| done.contains(&p.number) == merged).cloned().collect();
            Box::pin(async move { Ok(list) })
        }

        fn merge<'a>(&'a self, _repo: &'a str, number: i64, head: &'a str) -> BoxFuture<'a, anyhow::Result<String>> {
            let current =
                self.repo_open.lock().unwrap().iter().find(|p| p.number == number).map(|p| p.head_ref_oid.clone());
            if current.as_deref() != Some(head) {
                return Box::pin(async move { Err(anyhow::anyhow!("Head branch was modified")) });
            }
            self.merged.lock().unwrap().push(number);
            Box::pin(async move { Ok(format!("merged #{number}")) })
        }

        fn item<'a>(&'a self, repo: &'a str, number: i64) -> BoxFuture<'a, anyhow::Result<ItemInfo>> {
            let r = self.items.lock().unwrap().get(&(repo.to_owned(), number)).cloned().context("no such item");
            Box::pin(async move { r })
        }

        fn open_prs<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, anyhow::Result<Vec<PrInfo>>> {
            let mut v: Vec<PrInfo> = self
                .prs
                .lock()
                .unwrap()
                .iter()
                .filter(|((r, _), p)| r == repo && p.state == "open")
                .map(|(_, p)| p.clone())
                .collect();
            v.sort_by_key(|p| p.number);
            Box::pin(async move { Ok(v) })
        }

        fn tag_exists<'a>(&'a self, repo: &'a str, tag: &'a str) -> BoxFuture<'a, anyhow::Result<bool>> {
            let has = self.tags.lock().unwrap().contains(&(repo.to_owned(), tag.to_owned()));
            Box::pin(async move { Ok(has) })
        }

        fn tags<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, anyhow::Result<Vec<RepoTag>>> {
            let list = self.tag_list.lock().unwrap().get(repo).cloned().unwrap_or_default();
            Box::pin(async move { Ok(list) })
        }
    }

    pub fn pr(number: i64, base: &str, head: &str) -> PrInfo {
        PrInfo {
            number,
            title: format!("PR {number}"),
            url: format!("https://github.com/o/r/pull/{number}"),
            state: "open".into(),
            draft: false,
            base: base.into(),
            head: head.into(),
            head_sha: String::new(),
            fork: false,
            mergeable: "mergeable".into(),
            ci: "passing".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tags_come_with_their_dates_and_titles() {
        let answer = json!({"data": {"repository": {"refs": {"nodes": [
            {"name": "v0.1.0", "target": {"__typename": "Tag", "message": "AgentFlow 0.1.0\n\nThe first release.",
                "tagger": {"date": "2026-11-26T12:30:00Z"}}},
            {"name": "m14", "target": {"__typename": "Commit", "committedDate": "2026-11-20T08:00:00+01:00"}}
        ]}}}});
        let tags = parse_tags(answer.to_string().as_bytes()).unwrap();
        assert_eq!(tags[0], RepoTag { name: "v0.1.0".into(), at: 1_795_696_200_000, title: "AgentFlow 0.1.0".into() });
        assert_eq!(tags[1], RepoTag { name: "m14".into(), at: 1_795_158_000_000, title: String::new() });
        assert!(parse_tags(br#"{"data": {"repository": null}}"#).is_err());
    }

    #[test]
    fn ci_folds_checks() {
        assert_eq!(ci_state(&[]), "none");
        let ok = json!({"status": "COMPLETED", "conclusion": "SUCCESS"});
        let running = json!({"status": "IN_PROGRESS", "conclusion": ""});
        let failed = json!({"status": "COMPLETED", "conclusion": "FAILURE"});
        let status_ok = json!({"state": "SUCCESS"});
        assert_eq!(ci_state(&[ok.clone(), status_ok]), "passing");
        assert_eq!(ci_state(&[ok.clone(), running]), "pending");
        assert_eq!(ci_state(&[ok, failed]), "failing");
    }

    #[test]
    fn repos_are_checked() {
        assert!(check_repo("giosuel/agent-flow").is_ok());
        for bad in ["giosuel", "a/b/c", "a/--x;rm", "/x", "a b/c", "../x", "a/..", "-R/x"] {
            assert!(check_repo(bad).is_err(), "{bad}");
        }
    }
}
