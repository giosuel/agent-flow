//! Files by their content (the owner, 2026-11-13: builders sync whole files over HTTPS, each
//! checked against its SHA-256): a store keyed by hash, and packs, one zstd-compressed tar of
//! blobs named by their hashes. `flow remote` uploads to the server only what it doesn't have; a
//! builder downloads only what it lacks. Every blob is checked against its hash on arrival, so a
//! store never holds a file under the wrong name.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// One file of a working tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub path: String,
    pub sha: String,
    pub exec: bool,
    pub size: u64,
}

/// A symbolic link of a working tree, which git tracks as the link itself: builds use them
/// (`crates/x/README.md -> ../../README.md` for `include_str!`, a shared assets folder).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub path: String,
    pub target: String,
}

/// A working tree at one moment: its files and links, and the commit it's on.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Manifest {
    pub commit: String,
    pub files: Vec<Entry>,
    /// Left out when there are none, so a manifest without links is as before; a builder from
    /// before links ignores them (and leaves them out, as all builders did: T-184).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
}

/// The largest blob taken (a build's working tree holds sources, not builds).
pub const MAX_BLOB: u64 = 512 * 1024 * 1024;
/// The most a pack may unpack to, all blobs together.
pub const MAX_PACK: u64 = 8 * 1024 * 1024 * 1024;

/// The disk would have less free than the floor other projects need: refused, 507 (T-178).
#[derive(Debug)]
pub struct DiskFull;

impl std::fmt::Display for DiskFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server's disk is nearly full; not storing it")
    }
}

impl std::error::Error for DiskFull {}

/// Bytes free on the disk that holds `dir` (0 when that can't be told).
pub fn free_bytes(dir: &Path) -> u64 {
    rustix::fs::statvfs(dir).map(|s| s.f_bavail.saturating_mul(s.f_frsize)).unwrap_or(0)
}

/// Marks a blob used now (gc keeps what's used), unless it was within the hour. False if it isn't
/// there.
fn touch(path: &Path) -> bool {
    let Ok(m) = std::fs::metadata(path) else { return false };
    if !m.is_file() {
        return false;
    }
    let hour = std::time::Duration::from_secs(3600);
    m.modified().is_ok_and(|t| t.elapsed().is_ok_and(|e| e < hour))
        || std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|f| f.set_modified(std::time::SystemTime::now()))
            .is_ok()
}

pub fn check_sha(sha: &str) -> anyhow::Result<()> {
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
        bail!("{sha:?} isn't a SHA-256");
    }
    Ok(())
}

/// A path inside a working tree: relative, plain, without `..`.
pub fn check_path(p: &str) -> anyhow::Result<()> {
    crate::builds::safe_relative(Path::new(p)).map(|_| ())
}

/// Where a link in a working tree points, as a path inside the tree: its target taken from the
/// link's folder. A target that is absolute or climbs out of the tree is refused, so a link the
/// builder makes never leads out of its work folder.
///
/// `..` may only come first ("../../README.md", as git's own links are): after a name it would be
/// counted from the wrong place when that name is itself a link ("a/b/up/../../x" with
/// `a/b/up -> ../..` is two folders above the tree, and reads as `a/x`).
pub fn link_inside(path: &str, target: &str) -> anyhow::Result<PathBuf> {
    use std::path::Component;
    check_path(path)?;
    let mut at: Vec<&std::ffi::OsStr> = Path::new(path).parent().map(|p| p.iter().collect()).unwrap_or_default();
    if target.is_empty() {
        bail!("{path} is a link to nothing");
    }
    let mut named = false;
    for c in Path::new(target).components() {
        let inside = match c {
            Component::Normal(n) => {
                at.push(n);
                named = true;
                true
            }
            Component::CurDir => true,
            Component::ParentDir => !named && at.pop().is_some(),
            Component::RootDir | Component::Prefix(_) => false,
        };
        if !inside {
            bail!("{path} -> {target} points out of the checkout");
        }
    }
    Ok(at.into_iter().collect())
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn path(&self, sha: &str) -> PathBuf {
        self.dir.join(&sha[..2]).join(&sha[2..])
    }

    pub fn has(&self, sha: &str) -> bool {
        check_sha(sha).is_ok() && self.path(sha).is_file()
    }

    /// Keeps `data` if it's the content of `sha`.
    pub fn put(&self, sha: &str, data: &mut impl Read) -> anyhow::Result<()> {
        check_sha(sha)?;
        let dest = self.path(sha);
        // Used again: it stays (see gc). One gc took meanwhile is written anew.
        if touch(&dest) {
            std::io::copy(&mut data.take(MAX_BLOB + 1), &mut std::io::sink())?;
            return Ok(());
        }
        let dir = dest.parent().context("a blob's folder")?;
        std::fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        let mut hasher = Sha256::default();
        let mut buf = vec![0u8; 256 * 1024];
        let mut total = 0u64;
        loop {
            let n = data.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > MAX_BLOB {
                bail!("{sha}: larger than {} MB", MAX_BLOB >> 20);
            }
            hasher.update(&buf[..n]);
            tmp.write_all(&buf[..n])?;
        }
        let got = crate::util::hex(&hasher.finalize());
        if got != sha {
            bail!("a file named {sha} has the content of {got}");
        }
        tmp.persist(&dest).map_err(|e| e.error)?;
        Ok(())
    }

    /// The hashes of `wanted` this store doesn't have. Those it has are used now: a file that
    /// hasn't changed in weeks is in every job's snapshot but never uploaded again, and gc took it
    /// from under the jobs (07-8).
    pub fn missing<'a>(&self, wanted: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let mut v: Vec<String> =
            wanted.into_iter().filter(|s| check_sha(s).is_err() || !touch(&self.path(s))).map(str::to_owned).collect();
        v.sort();
        v.dedup();
        v
    }

    /// Writes a pack of these blobs.
    pub fn pack(&self, shas: &[String], out: impl Write) -> anyhow::Result<()> {
        let enc = zstd::stream::write::Encoder::new(out, 3)?.auto_finish();
        let mut tar = tar::Builder::new(enc);
        for sha in shas {
            check_sha(sha)?;
            let path = self.path(sha);
            touch(&path);
            let mut f = std::fs::File::open(&path).with_context(|| format!("blob {sha} isn't here"))?;
            let mut h = tar::Header::new_gnu();
            h.set_size(f.metadata()?.len());
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, sha, &mut f)?;
        }
        tar.finish()?;
        Ok(())
    }

    /// Takes in a pack, checking every blob against its name. Returns how many arrived.
    pub fn unpack(&self, input: impl Read) -> anyhow::Result<usize> {
        self.unpack_keeping(input, 0)
    }

    /// `unpack`, stopping with DiskFull before a blob would leave less than `keep_free` bytes free.
    pub fn unpack_keeping(&self, input: impl Read, keep_free: u64) -> anyhow::Result<usize> {
        let dec = zstd::stream::read::Decoder::new(input)?;
        let mut tar = tar::Archive::new(dec);
        let mut n = 0;
        let mut total = 0u64;
        for entry in tar.entries()? {
            let mut e = entry?;
            total += e.size();
            if total > MAX_PACK {
                bail!("the pack unpacks to more than {} GB", MAX_PACK >> 30);
            }
            if keep_free > 0 && free_bytes(&self.dir) < keep_free.saturating_add(e.size()) {
                return Err(DiskFull.into());
            }
            let name = e.path()?.to_string_lossy().to_string();
            self.put(&name, &mut e)?;
            n += 1;
        }
        Ok(n)
    }

    /// Deletes blobs nobody used for `age` (a job's snapshot is synced within minutes; the next
    /// one sends again what's gone). Returns the files and bytes freed.
    pub fn gc(&self, age: std::time::Duration) -> (u64, u64) {
        let cutoff = std::time::SystemTime::now() - age;
        let (mut files, mut bytes) = (0, 0);
        let Ok(top) = std::fs::read_dir(&self.dir) else { return (0, 0) };
        for d in top.flatten() {
            let Ok(inner) = std::fs::read_dir(d.path()) else { continue };
            for f in inner.flatten() {
                let Ok(m) = f.metadata() else { continue };
                if m.is_file() && m.modified().is_ok_and(|t| t < cutoff) && std::fs::remove_file(f.path()).is_ok() {
                    files += 1;
                    bytes += m.len();
                }
            }
        }
        (files, bytes)
    }
}

/// The SHA-256 of a file.
pub fn hash_file(path: &Path) -> anyhow::Result<(String, u64)> {
    let f = std::fs::File::open(path)?;
    Ok(crate::builds::sha256_of(f)?)
}

/// Packs files straight from a working tree (flow's upload), named by their hashes.
pub fn pack_files(root: &Path, entries: &[&Entry], out: impl Write) -> anyhow::Result<()> {
    let enc = zstd::stream::write::Encoder::new(out, 3)?.auto_finish();
    let mut tar = tar::Builder::new(enc);
    let mut done = std::collections::HashSet::new();
    for e in entries {
        if !done.insert(e.sha.clone()) {
            continue;
        }
        let mut f = std::fs::File::open(root.join(&e.path))?;
        let mut h = tar::Header::new_gnu();
        h.set_size(f.metadata()?.len());
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, &e.sha, &mut f)?;
    }
    tar.finish()?;
    Ok(())
}

/// Packs bytes named by their hash (a manifest, a git bundle).
pub fn pack_bytes(items: &[(String, Vec<u8>)], out: impl Write) -> anyhow::Result<()> {
    let enc = zstd::stream::write::Encoder::new(out, 3)?.auto_finish();
    let mut tar = tar::Builder::new(enc);
    for (sha, data) in items {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, sha, data.as_slice())?;
    }
    tar.finish()?;
    Ok(())
}

pub fn sha_of(data: &[u8]) -> String {
    crate::util::hex(&Sha256::digest(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_carry_only_what_matches_its_name() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let (sa, sb) = (Store::new(a.path()), Store::new(b.path()));
        let data = b"fn main() {}\n".to_vec();
        let sha = sha_of(&data);
        sa.put(&sha, &mut data.as_slice()).unwrap();
        assert!(sa.put(&sha_of(b"other"), &mut data.as_slice()).is_err(), "wrong content refused");
        assert_eq!(sb.missing([sha.as_str()]), vec![sha.clone()]);
        let mut pack = Vec::new();
        sa.pack(std::slice::from_ref(&sha), &mut pack).unwrap();
        assert_eq!(sb.unpack(pack.as_slice()).unwrap(), 1);
        assert!(sb.missing([sha.as_str()]).is_empty());
        // A pack lying about a name doesn't get in.
        let mut bad = Vec::new();
        pack_bytes(&[(sha_of(b"x"), b"y".to_vec())], &mut bad).unwrap();
        assert!(sb.unpack(bad.as_slice()).is_err());
        assert!(check_sha("../../etc/passwd").is_err());
        // T-178: not below the free-space floor.
        let c = tempfile::tempdir().unwrap();
        let err = Store::new(c.path()).unpack_keeping(pack.as_slice(), u64::MAX / 4).unwrap_err();
        assert!(err.downcast_ref::<DiskFull>().is_some(), "{err:#}");
    }

    /// 07-8: a blob jobs use is used, though nobody uploads it again: asking which are missing, or
    /// packing it for a builder, keeps it from gc; one gc took is written again.
    #[test]
    fn blobs_in_use_stay() {
        let d = tempfile::tempdir().unwrap();
        let st = Store::new(d.path());
        let data = b"unchanged for weeks\n".to_vec();
        let sha = sha_of(&data);
        st.put(&sha, &mut data.as_slice()).unwrap();
        let weeks = std::time::Duration::from_secs(14 * 86400);
        let age = || {
            let f = std::fs::File::options().write(true).open(st.path(&sha)).unwrap();
            f.set_modified(std::time::SystemTime::now() - 2 * weeks).unwrap();
        };
        age();
        assert!(st.missing([sha.as_str()]).is_empty());
        assert_eq!(st.gc(weeks).0, 0, "asked for: used");
        age();
        st.pack(std::slice::from_ref(&sha), std::io::sink()).unwrap();
        assert_eq!(st.gc(weeks).0, 0, "sent to a builder: used");
        age();
        assert_eq!(st.gc(weeks).0, 1, "unused for weeks: gone");
        assert_eq!(st.missing([sha.as_str()]), vec![sha.clone()]);
        st.put(&sha, &mut data.as_slice()).unwrap();
        assert!(st.has(&sha), "written again");
    }

    #[test]
    fn links_stay_inside_the_tree() {
        assert_eq!(link_inside("sub/README.md", "../README.md").unwrap(), Path::new("README.md"));
        assert_eq!(link_inside("a/b/assets", "../../shared/./assets").unwrap(), Path::new("shared/assets"));
        assert_eq!(link_inside("sub/top", "..").unwrap(), Path::new(""));
        for (path, target) in
            [("README.md", "../x"), ("sub/x", "../../x"), ("x", "/etc/passwd"), ("../x", "y"), ("x", "")]
        {
            assert!(link_inside(path, target).is_err(), "{path} -> {target}");
        }
        // Review of #194, item 1: out through another link. Each reads as inside; with
        // `a/b/up -> ../..` on disk, `y` is two folders above the tree.
        assert!(link_inside("a/b/up", "../..").is_ok());
        assert!(link_inside("y", "a/b/up/../../secret").is_err());
        assert!(link_inside("sub/y", "x/../y").is_err(), "`..` only comes first");
    }
}
