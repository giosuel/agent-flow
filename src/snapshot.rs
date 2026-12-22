//! `flow remote`'s side of a build on a builder that connects itself: a snapshot of the checkout
//! (every file git would see, by content), uploaded to the server only where the server lacks it,
//! with new commits and tags as a git bundle; and the results brought back.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::json;

use crate::blobs::{Entry, Link, Manifest};
use crate::cli::Client;

fn git(dir: &Path, args: &[&str]) -> anyhow::Result<std::process::Output> {
    Ok(std::process::Command::new("git").arg("-C").arg(dir).args(args).output()?)
}

fn git_text(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let o = git(dir, args)?;
    if !o.status.success() {
        bail!("git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// The checkout's top folder and where in it `dir` is.
pub fn top_of(dir: &Path) -> anyhow::Result<(PathBuf, String)> {
    let dir = std::path::absolute(dir)
        .ok()
        .filter(|d| d.is_dir())
        .with_context(|| format!("{} doesn't exist", dir.display()))?;
    let top = PathBuf::from(git_text(&dir, &["rev-parse", "--show-toplevel"]).context("not in a git checkout")?.trim());
    // From git, not by comparing paths: on Windows it writes them its own way (C:/Users/…).
    let sub = git_text(&dir, &["rev-parse", "--show-prefix"])?.trim_end_matches('\n').trim_end_matches('/').to_owned();
    Ok((top, sub))
}

/// Hashes earlier rounds computed, by path, size and modification time: an unchanged checkout is
/// not read again.
type Cache = HashMap<String, (u64, i128, String)>;

fn cache_path(top: &Path) -> PathBuf {
    crate::util::expand_home("~/.cache/agentflow/hashes")
        .join(format!("{}.json", crate::usage::folder_for(&top.display().to_string())))
}

/// Every file and link git would see here (tracked and new, not ignored, that exists), files by
/// content.
pub fn manifest(top: &Path) -> anyhow::Result<Manifest> {
    manifest_with(top, &cache_path(top))
}

/// The path of a `git ls-files --stage` entry ("100755 <sha> 0\t<path>") that git keeps as
/// executable.
fn staged_executable(entry: &str) -> Option<&str> {
    entry.strip_prefix("100755 ")?.split_once('\t').map(|(_, path)| path)
}

fn manifest_with(top: &Path, cp: &Path) -> anyhow::Result<Manifest> {
    let listed = git_text(top, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"])?;
    // Windows has no executable bit: there it's the one git keeps.
    let staged = if cfg!(unix) { String::new() } else { git_text(top, &["ls-files", "-z", "--stage"])? };
    let git_exec: std::collections::HashSet<&str> = staged.split('\0').filter_map(staged_executable).collect();
    let executable = |md: &std::fs::Metadata, p: &str| match crate::sys::mode(md) {
        Some(mode) => mode & 0o111 != 0,
        None => git_exec.contains(p),
    };
    let mut paths: Vec<&str> = listed.split('\0').filter(|p| !p.is_empty()).collect();
    paths.sort_unstable();
    paths.dedup();
    let mut cache: Cache = std::fs::read(cp).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let mut files = Vec::new();
    let (mut links, mut outside) = (Vec::new(), Vec::new());
    for p in paths {
        let full = top.join(p);
        let Ok(md) = std::fs::symlink_metadata(&full) else { continue };
        // A link travels as itself (T-184): one into the checkout is made there too; one that
        // leads out of it would mean nothing on the builder.
        if md.file_type().is_symlink() {
            let target = std::fs::read_link(&full)?;
            match target.to_str() {
                Some(t) if crate::blobs::link_inside(p, t).is_ok() => {
                    links.push(Link { path: p.to_owned(), target: t.to_owned() })
                }
                _ => outside.push(p),
            }
            continue;
        }
        if !md.file_type().is_file() {
            continue;
        }
        let mtime = crate::sys::mtime_ns(&md);
        let sha = match cache.get(p) {
            Some((size, t, sha)) if *size == md.len() && *t == mtime => sha.clone(),
            _ => {
                let (sha, _) = crate::blobs::hash_file(&full)?;
                cache.insert(p.to_owned(), (md.len(), mtime, sha.clone()));
                sha
            }
        };
        files.push(Entry { path: p.to_owned(), sha, exec: executable(&md, p), size: md.len() });
    }
    if let Some(d) = cp.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(cp, serde_json::to_vec(&cache)?);
    if !outside.is_empty() {
        let n = outside.len();
        let s = if n == 1 { "" } else { "s" };
        eprintln!(
            "{}",
            crate::ui::note(&format!("· left out {n} link{s} that lead out of the checkout: {}", outside.join(", ")))
        );
    }
    let commit = git_text(top, &["rev-parse", "HEAD"]).map(|s| s.trim().to_owned()).unwrap_or_default();
    Ok(Manifest { commit, files, links })
}

/// A temporary file next to the user's cache, not in /tmp: results and packs can be gigabytes,
/// and /tmp is often a small RAM disk that every session shares (08-6).
pub(crate) fn cache_tempfile() -> std::io::Result<tempfile::NamedTempFile> {
    let dir = crate::util::expand_home("~/.cache/agentflow");
    let _ = std::fs::create_dir_all(&dir);
    tempfile::NamedTempFile::new_in(&dir).or_else(|_| tempfile::NamedTempFile::new())
}

/// New commits and tags since `base` (all of them if the builder has none), or None.
fn bundle(top: &Path, base: &str, commit: &str) -> anyhow::Result<Option<Vec<u8>>> {
    if commit.is_empty() || base == commit {
        return Ok(None);
    }
    let tmp = cache_tempfile()?;
    let path = tmp.path().display().to_string();
    let known = !base.is_empty() && git(top, &["cat-file", "-e", &format!("{base}^{{commit}}")])?.status.success();
    let mut args = vec!["bundle", "create", "-q", path.as_str(), "HEAD", "--tags"];
    let not = format!("^{base}");
    if known {
        args.push(&not);
    }
    let o = git(top, &args)?;
    if !o.status.success() {
        return Ok(None); // nothing new (an empty bundle is refused)
    }
    Ok(Some(std::fs::read(tmp.path())?))
}

/// What a job needs from `flow remote`: the snapshot's manifest and bundle, uploaded.
pub struct Uploaded {
    pub manifest: String,
    pub bundle: String,
    pub sent_files: usize,
}

/// Where a job would run: (`kind`, online, the commit it has) of the builder; None when the server
/// doesn't say (an older one). An error when AgentFlow can't be reached at all, which isn't "the
/// server doesn't say": the job would go without a snapshot and be refused for it (08-8).
pub fn target(client: &Client, server: Option<&str>) -> anyhow::Result<Option<(String, bool, String)>> {
    let v = match client.get(&format!("/api/remote/base{}", server.map(|s| format!("?server={s}")).unwrap_or_default()))
    {
        Ok(v) => v,
        Err(e) if unreachable(&e) => return Err(e),
        Err(_) => return Ok(None),
    };
    Ok(Some((
        v["kind"].as_str().unwrap_or("").to_owned(),
        v["online"].as_bool().unwrap_or(false),
        v["commit"].as_str().unwrap_or("").to_owned(),
    )))
}

/// Whether a request failed for want of an answer (no connection, or none in time) rather than
/// with one.
pub fn unreachable(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<reqwest::Error>().is_some_and(|r| r.is_connect() || r.is_timeout()))
}

pub fn upload(client: &Client, top: &Path, base: &str) -> anyhow::Result<Uploaded> {
    let m = manifest(top)?;
    let base = base.to_owned();
    let bundle = bundle(top, &base, &m.commit)?;
    let manifest_bytes = serde_json::to_vec(&m)?;
    let manifest_sha = crate::blobs::sha_of(&manifest_bytes);
    let bundle_sha = bundle.as_ref().map(|b| crate::blobs::sha_of(b)).unwrap_or_default();
    let mut wanted: Vec<String> = m.files.iter().map(|e| e.sha.clone()).collect();
    wanted.push(manifest_sha.clone());
    if !bundle_sha.is_empty() {
        wanted.push(bundle_sha.clone());
    }
    wanted.sort();
    wanted.dedup();
    let missing: Vec<String> = client.post_json("/api/remote/blobs/missing", &json!({"shas": wanted}))?["missing"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    let missing: std::collections::HashSet<String> = missing.into_iter().collect();
    let files: Vec<&Entry> = m.files.iter().filter(|e| missing.contains(&e.sha)).collect();
    let mut extra = Vec::new();
    if missing.contains(&manifest_sha) {
        extra.push((manifest_sha.clone(), manifest_bytes));
    }
    if let Some(b) = bundle
        && missing.contains(&bundle_sha)
    {
        extra.push((bundle_sha.clone(), b));
    }
    if !files.is_empty() || !extra.is_empty() {
        // Files first, then the small ones, in one pack.
        let tmp = cache_tempfile()?;
        {
            let enc = zstd::stream::write::Encoder::new(std::fs::File::create(tmp.path())?, 3)?.auto_finish();
            let mut tar = tar::Builder::new(enc);
            let mut done = std::collections::HashSet::new();
            for e in &files {
                if !done.insert(e.sha.clone()) {
                    continue;
                }
                let mut f = std::fs::File::open(top.join(&e.path))?;
                let mut h = tar::Header::new_gnu();
                h.set_size(f.metadata()?.len());
                h.set_mode(0o644);
                h.set_cksum();
                tar.append_data(&mut h, &e.sha, &mut f)?;
            }
            for (sha, data) in &extra {
                let mut h = tar::Header::new_gnu();
                h.set_size(data.len() as u64);
                h.set_mode(0o644);
                h.set_cksum();
                tar.append_data(&mut h, sha, data.as_slice())?;
            }
            tar.finish()?;
        }
        let up = Client::with_token(&client.base, &client.token).with_timeout(Duration::from_secs(1800));
        up.post_file_as("/api/remote/blobs", std::fs::File::open(tmp.path())?, "application/zstd")?;
    }
    Ok(Uploaded { manifest: manifest_sha, bundle: bundle_sha, sent_files: files.len() })
}

/// Brings back what the job sent: each `--fetch` path into the checkout.
pub fn fetch_results(
    client: &Client,
    id: i64,
    top: &Path,
    fetch: &[String],
    results: &[String],
) -> anyhow::Result<Vec<String>> {
    let mut got = Vec::new();
    for f in fetch {
        let name = crate::web::builders::result_name(f);
        if !results.contains(&name) {
            continue;
        }
        let tmp = cache_tempfile()?;
        client.download(&format!("/api/remote/jobs/{id}/results/{name}"), tmp.path())?;
        let parent = top.join(Path::new(f).parent().unwrap_or(Path::new("")));
        std::fs::create_dir_all(&parent)?;
        let base = Path::new(f).file_name().and_then(|n| n.to_str()).unwrap_or("");
        // What's there now goes, so the result is exactly what came back.
        let target = parent.join(base);
        if target.is_dir() {
            let _ = std::fs::remove_dir_all(&target);
        }
        let dec = zstd::stream::read::Decoder::new(std::fs::File::open(tmp.path())?)?;
        let mut ar = tar::Archive::new(dec);
        ar.set_preserve_permissions(true);
        let mut total = 0u64;
        for entry in ar.entries()? {
            let mut e = entry?;
            let p = e.path()?.to_path_buf();
            crate::builds::safe_relative(&p)?;
            if !p.starts_with(base) {
                bail!("the result holds {}, not {base}", p.display());
            }
            total += e.size();
            if total > crate::blobs::MAX_PACK {
                bail!("the result unpacks to more than {} GB", crate::blobs::MAX_PACK >> 30);
            }
            // Links stay inside the result: relative, without `..`.
            if let Some(target) = e.link_name()? {
                let kind = e.header().entry_type();
                if (kind.is_symlink() || kind.is_hard_link()) && crate::builds::safe_relative(&target).is_err() {
                    bail!("the result has a link out of it: {} -> {}", p.display(), target.display());
                }
            }
            e.unpack_in(&parent)?;
        }
        got.push(f.clone());
    }
    Ok(got)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 08-8: no answer at all is told apart from an answer that refuses.
    #[test]
    fn an_unreachable_server_is_told_apart() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let client = Client::with_token(&url, "af_prj_x");
        assert!(target(&client, None).is_err(), "nobody listens there");
        assert!(!unreachable(&anyhow::anyhow!("404 Not Found: request failed")));
    }

    /// 08-6: packs, bundles and results are written next to the user's cache, not to /tmp.
    #[test]
    fn big_files_stay_out_of_tmp() {
        assert!(cache_tempfile().unwrap().path().starts_with(crate::util::expand_home("~/.cache/agentflow")));
    }

    /// Windows has no executable bit: there git's own is used, so scripts still run on the builder.
    #[test]
    fn windows_too_an_executable_file_stays_one() {
        assert_eq!(staged_executable("100755 ab12 0\tscripts/my run.sh"), Some("scripts/my run.sh"));
        assert_eq!(staged_executable("100644 ab12 0\tREADME.md"), None);
        let d = tempfile::tempdir().unwrap();
        let git = |a: &[&str]| std::process::Command::new("git").arg("-C").arg(d.path()).args(a).output().unwrap();
        git(&["init", "-q"]);
        std::fs::create_dir(d.path().join("sub")).unwrap();
        for f in ["run.sh", "sub/plain"] {
            std::fs::write(d.path().join(f), "x").unwrap();
        }
        crate::sys::set_mode(&d.path().join("run.sh"), 0o755).unwrap();
        git(&["add", "."]);
        git(&["update-index", "--chmod=+x", "run.sh"]);
        let m = manifest_with(d.path(), &d.path().join(".git/hashes.json")).unwrap();
        let got: Vec<(&str, bool)> = m.files.iter().map(|e| (e.path.as_str(), e.exec)).collect();
        assert_eq!(got, [("run.sh", true), ("sub/plain", false)]);
        assert_eq!(top_of(&d.path().join("sub")).unwrap().1, "sub");
        assert_eq!(top_of(d.path()).unwrap().1, "");
    }

    /// T-184: a link git tracks belongs to the snapshot.
    #[cfg(unix)]
    #[test]
    fn tracked_links_are_in_the_snapshot() {
        let d = tempfile::tempdir().unwrap();
        let git = |a: &[&str]| std::process::Command::new("git").arg("-C").arg(d.path()).args(a).output().unwrap();
        git(&["init", "-q"]);
        std::fs::write(d.path().join("README.md"), "hi").unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        std::os::unix::fs::symlink("../README.md", d.path().join("sub/README.md")).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", d.path().join("host")).unwrap();
        git(&["add", "."]);
        let cache = tempfile::tempdir().unwrap();
        let m = manifest_with(d.path(), &cache.path().join("hashes.json")).unwrap();
        let paths: Vec<&str> = m.files.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["README.md"]);
        assert_eq!(
            m.links,
            [Link { path: "sub/README.md".into(), target: "../README.md".into() }],
            "out of it: left out"
        );
        // Without links, a manifest is written as before (older builders read it the same).
        let plain = Manifest { commit: "c".into(), files: Vec::new(), links: Vec::new() };
        assert_eq!(serde_json::to_string(&plain).unwrap(), r#"{"commit":"c","files":[]}"#);
    }
}
