//! The programs a server hands out for another system than its own (D-328): `flow` and
//! `agentflow-builder` for Macs with Apple silicon, and `flow.exe` for Windows (D-334), which the
//! install scripts and `flow update` fetch from `/download/<platform>/…`. They come to the server,
//! into `<data_dir>/clients/<version>/<platform>/`, in one of two ways:
//!
//! - `agentflow clients add macos-aarch64 <flow> <agentflow-builder>`: programs built elsewhere
//!   (scripts/install.sh builds a Mac's on a Mac builder and Windows' with MinGW for each live
//!   install);
//! - a released version takes them from its GitHub release (`releases_url`), the first time a
//!   machine of that platform asks for them.
//!
//! Only programs of the server's own version are offered: a `flow` older or newer than the server
//! is what `flow status` warns about. Each program carries its version in [`STAMP`], which is read
//! out of the file, since a program for another system can't be started here to ask it; a folder
//! per version makes a server that was updated never hand out the programs of the one before.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

use crate::config::Config;

/// macOS on Apple silicon.
pub const MAC: &str = "macos-aarch64";
/// Windows, on ARM too: it runs x86-64 programs there (D-334).
pub const WINDOWS: &str = "windows-x86_64";

/// The programs each platform gets, `flow` first.
const PLATFORMS: [(&str, &[&str]); 2] = [(MAC, &["flow", "agentflow-builder"]), (WINDOWS, &["flow.exe"])];

/// The programs handed out for `platform`; none for one that isn't known.
pub fn programs(platform: &str) -> &'static [&'static str] {
    PLATFORMS.iter().find(|(p, _)| *p == platform).map_or(&[], |(_, programs)| programs)
}

macro_rules! stamp_prefix {
    () => {
        "\0agentflow-version:"
    };
}

/// The version, framed so it can be found in the program's file: `\0agentflow-version:0.4.1\0`.
pub static STAMP: &str = concat!(stamp_prefix!(), env!("APP_VERSION"), "\0");

/// The number of bytes before the version in [`STAMP`].
const PREFIX_LEN: usize = stamp_prefix!().len();

/// This program's version, `--version`'s. Taken from [`STAMP`], so every program that says its
/// version also carries the stamp, which the linker would otherwise drop as unused.
pub fn version() -> &'static str {
    let s = std::hint::black_box(STAMP);
    &s[PREFIX_LEN..s.len() - 1]
}

/// The version stamped into a program's file; None if it has none, or stamps that disagree.
pub fn stamped_version(bytes: &[u8]) -> Option<String> {
    // The prefix from the stamp itself: as a literal of its own it would be in the file too,
    // followed by whatever comes next.
    let prefix = &STAMP.as_bytes()[..PREFIX_LEN];
    let allowed = |b: &u8| b.is_ascii_alphanumeric() || b".+-_".contains(b);
    let mut found: Option<&[u8]> = None;
    let mut at = 0;
    while let Some(i) = find(&bytes[at..], prefix) {
        let rest = &bytes[at + i + PREFIX_LEN..];
        let len = rest.iter().take(101).take_while(|b| allowed(b)).count();
        if (1..=100).contains(&len) && rest.get(len) == Some(&0) {
            match found {
                Some(v) if v != &rest[..len] => return None,
                _ => found = Some(&rest[..len]),
            }
        }
        at += i + 1;
    }
    found.map(|v| String::from_utf8_lossy(v).into_owned())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let first = needle[0];
    let mut from = 0;
    while let Some(i) = haystack[from..].iter().position(|b| *b == first) {
        let at = from + i;
        if haystack[at..].starts_with(needle) {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

/// Whether `bytes` are a program for `platform`: for macOS on Apple silicon a 64-bit Mach-O
/// file for arm64 (what cargo builds there; no universal ones), for Windows an x86-64 .exe.
fn is_program_for(platform: &str, bytes: &[u8]) -> bool {
    match platform {
        MAC => bytes.starts_with(&[0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01]),
        // MZ, and where the header at 0x3c points: "PE", then the machine, x86-64.
        WINDOWS => {
            let pe = bytes.get(0x3c..0x40).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
            bytes.starts_with(b"MZ")
                && pe.and_then(|at| bytes.get(at..at.checked_add(6)?)) == Some(b"PE\0\0\x64\x86".as_slice())
        }
        _ => false,
    }
}

/// Checks a program built for `platform` before it's handed out: its name, its kind, and that
/// it's of `version`.
fn check(platform: &str, name: &str, bytes: &[u8], version: &str) -> anyhow::Result<()> {
    if !programs(platform).contains(&name) {
        bail!("{name}: the programs handed out are {}", programs(platform).join(" and "));
    }
    if !is_program_for(platform, bytes) {
        bail!("{name} isn't a program for {platform}");
    }
    match stamped_version(bytes) {
        Some(v) if v == version => Ok(()),
        Some(v) => {
            bail!("{name} is version {v}, this server {version}: only programs of its own version are handed out")
        }
        None => bail!("{name} doesn't say its version (built from before {platform} programs were handed out?)"),
    }
}

fn platform_known(platform: &str) -> anyhow::Result<()> {
    if programs(platform).is_empty() {
        bail!("unknown platform {platform:?}; there are {}", PLATFORMS.map(|(p, _)| p).join(" and "));
    }
    Ok(())
}

fn root(config: &Config) -> PathBuf {
    config.data_dir().join("clients")
}

/// Where a version's programs for `platform` are kept.
fn dir(config: &Config, version: &str, platform: &str) -> PathBuf {
    root(config).join(version).join(platform)
}

/// The program `name` for `platform` this server has of its own version, if it has it.
pub fn local(config: &Config, platform: &str, name: &str) -> Option<PathBuf> {
    local_of(config, version(), platform, name)
}

fn local_of(config: &Config, version: &str, platform: &str, name: &str) -> Option<PathBuf> {
    if !programs(platform).contains(&name) {
        return None;
    }
    Some(dir(config, version, platform).join(name)).filter(|p| p.is_file())
}

/// Whether the server offers `flow` for `platform`: it has it, or will fetch it from its release.
pub fn offered(config: &Config, platform: &str) -> bool {
    programs(platform).first().is_some_and(|flow| local(config, platform, flow).is_some())
        || release_url(config, version(), platform).is_some()
}

/// Puts the programs (files named `flow` and `agentflow-builder`) of `platform` where the server
/// hands them out, after checking them; programs of other versions are removed. With `check_only`
/// it only checks them.
pub fn add(config: &Config, platform: &str, files: &[PathBuf], check_only: bool) -> anyhow::Result<Vec<String>> {
    add_of(config, version(), platform, files, check_only)
}

fn add_of(
    config: &Config,
    version: &str,
    platform: &str,
    files: &[PathBuf],
    check_only: bool,
) -> anyhow::Result<Vec<String>> {
    platform_known(platform)?;
    let mut checked = Vec::new();
    for f in files {
        let name = f.file_name().and_then(|n| n.to_str()).context("a program's file name")?.to_owned();
        let bytes = std::fs::read(f).with_context(|| format!("reading {}", f.display()))?;
        check(platform, &name, &bytes, version)?;
        checked.push((name, bytes));
    }
    if checked.is_empty() {
        bail!("no programs given");
    }
    let names = checked.iter().map(|(n, _)| n.clone()).collect();
    if !check_only {
        let to = dir(config, version, platform);
        for (name, bytes) in checked {
            put(&to, &name, &bytes)?;
        }
        prune(config, version);
    }
    Ok(names)
}

/// Writes a program next to its place, then renames it there: a download under way keeps the
/// file it opened.
fn put(dir: &Path, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    crate::sys::set_mode(tmp.path(), 0o755)?;
    tmp.persist(dir.join(name))?;
    Ok(())
}

/// Removes the programs of every other version: nothing hands them out any more.
fn prune(config: &Config, keep: &str) {
    let Ok(entries) = std::fs::read_dir(root(config)) else { return };
    for e in entries.flatten() {
        if e.file_name() != keep && e.path().is_dir() {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Whether a version has a release of its own: one built from a tag (`0.4.0`, `0.5.0-rc.1`), not
/// between tags (`0.4.1-dev.5+gde73aff`) or without git (`0.0.0-dev`).
fn is_release(version: &str) -> bool {
    !version.contains('+') && !version.starts_with("0.0.0-dev") && !version.is_empty()
}

/// The release's folder of downloads for a version, if it has one and the server takes programs
/// from releases.
fn release_url(config: &Config, version: &str, platform: &str) -> Option<String> {
    let base = config.releases_url.trim_end_matches('/');
    (is_release(version) && !base.is_empty() && !programs(platform).is_empty()).then(|| format!("{base}/v{version}"))
}

/// The program `name` for `platform` of this server's version: its own, or else fetched from its
/// release (once at a time, and after a failure not again for ten minutes).
pub async fn program(config: &Config, platform: &str, name: &str) -> Option<PathBuf> {
    program_of(config, version(), platform, name).await
}

async fn program_of(config: &Config, version: &str, platform: &str, name: &str) -> Option<PathBuf> {
    if let Some(p) = local_of(config, version, platform, name) {
        return Some(p);
    }
    if !programs(platform).contains(&name) {
        return None;
    }
    let url = release_url(config, version, platform)?;
    type Failed = std::collections::BTreeMap<String, Instant>;
    static FAILED: tokio::sync::Mutex<Failed> = tokio::sync::Mutex::const_new(Failed::new());
    let mut failed = FAILED.lock().await;
    // Another request may have fetched them while this one waited.
    if let Some(p) = local_of(config, version, platform, name) {
        return Some(p);
    }
    if failed.get(platform).is_some_and(|t| t.elapsed() < Duration::from_secs(600)) {
        return None;
    }
    match fetch_release(config, &url, version, platform).await {
        Ok(()) => {
            tracing::info!("took the {platform} programs of {version} from {url}");
            failed.remove(platform);
        }
        Err(e) => {
            tracing::warn!("couldn't take the {platform} programs of {version} from {url}: {e:#}");
            failed.insert(platform.to_owned(), Instant::now());
        }
    }
    local_of(config, version, platform, name)
}

/// Fetches a release's tarball for `platform`, checks it against the release's SHA256SUMS, and
/// puts its programs where they're handed out.
async fn fetch_release(config: &Config, url: &str, version: &str, platform: &str) -> anyhow::Result<()> {
    let tarball = format!("agentflow-{version}-{platform}.tar.gz");
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .user_agent(concat!("agentflow/", env!("APP_VERSION")))
        .build()?;
    let sums = http.get(format!("{url}/SHA256SUMS")).send().await?.error_for_status()?.text().await?;
    let want = sums
        .lines()
        .filter_map(|l| l.split_once(char::is_whitespace))
        .find(|(_, file)| file.trim().trim_start_matches('*') == tarball)
        .map(|(sum, _)| sum.to_owned())
        .with_context(|| format!("SHA256SUMS has no {tarball}"))?;
    let mut res = http.get(format!("{url}/{tarball}")).send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > 512 << 20 {
            bail!("{tarball} is larger than 512 MB");
        }
    }
    let (config, version, platform) = (config.clone(), version.to_owned(), platform.to_owned());
    tokio::task::spawn_blocking(move || {
        let have = crate::builds::sha256_of(&bytes[..])?.0;
        if have != want {
            bail!("{tarball} doesn't match its checksum");
        }
        let folder = tarball.trim_end_matches(".tar.gz");
        let mut programs = Vec::new();
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = entry.path()?.into_owned();
            let name = match path.strip_prefix(folder).ok().and_then(|p| p.to_str()) {
                Some(n) if self::programs(&platform).contains(&n) => n.to_owned(),
                _ => continue,
            };
            let mut b = Vec::new();
            entry.read_to_end(&mut b)?;
            check(&platform, &name, &b, &version)?;
            programs.push((name, b));
        }
        let flow = self::programs(&platform)[0];
        if !programs.iter().any(|(n, _)| n == flow) {
            bail!("{tarball} has no {folder}/{flow}");
        }
        let to = dir(&config, &version, &platform);
        for (name, b) in programs {
            put(&to, &name, &b)?;
        }
        prune(&config, &version);
        Ok(())
    })
    .await?
}

/// The stamp's prefix and then `rest`, for tests. The prefix comes from [`STAMP`]: as a literal
/// in a test, the test program would carry something like a stamp of its own.
#[cfg(test)]
fn stamp_then(rest: &[u8]) -> Vec<u8> {
    [&STAMP.as_bytes()[..PREFIX_LEN], rest].concat()
}

/// A file that passes for a Mac program of `version`, for tests.
#[cfg(test)]
pub(crate) fn mac_program(version: &str) -> Vec<u8> {
    let mut b = vec![0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01];
    b.extend_from_slice(b"...code...");
    b.extend(stamp_then(version.as_bytes()));
    b.extend_from_slice(b"\0...more...");
    b
}

/// A file that passes for a Windows program of `version`, for tests.
#[cfg(test)]
pub(crate) fn windows_program(version: &str) -> Vec<u8> {
    let mut b = b"MZ".to_vec();
    b.resize(0x3c, 0);
    b.extend_from_slice(&0x80u32.to_le_bytes());
    b.resize(0x80, 0);
    b.extend_from_slice(b"PE\0\0\x64\x86...code...");
    b.extend(stamp_then(version.as_bytes()));
    b.extend_from_slice(b"\0...more...");
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(dir: &Path) -> Config {
        Config { data_dir: dir.display().to_string(), releases_url: String::new(), ..Config::default() }
    }

    #[test]
    fn macs_programs_say_their_version_in_a_stamp() {
        assert_eq!(version(), env!("APP_VERSION"));
        assert_eq!(stamped_version(&mac_program("0.4.1-dev.5+gde73aff")).as_deref(), Some("0.4.1-dev.5+gde73aff"));
        // This test program carries its own stamp, and nothing else that looks like one.
        let me = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(stamped_version(&me).as_deref(), Some(env!("APP_VERSION")));
        assert_eq!(stamped_version(b"no stamp"), None);
        assert_eq!(stamped_version(&stamp_then(b"\0")), None, "empty");
        assert_eq!(stamped_version(&stamp_then(b"1.0 \0")), None, "not a version");
        assert_eq!(stamped_version(&stamp_then(b"1.0")), None, "cut short");
        let two = [mac_program("1.0"), mac_program("1.1")].concat();
        assert_eq!(stamped_version(&two), None, "two versions");
        let same = [mac_program("1.0"), mac_program("1.0")].concat();
        assert_eq!(stamped_version(&same).as_deref(), Some("1.0"));
    }

    #[test]
    fn macs_programs_are_added_only_of_the_servers_version() {
        let data = tempfile::tempdir().unwrap();
        let c = config(data.path());
        let src = tempfile::tempdir().unwrap();
        let file = |name: &str, bytes: &[u8]| {
            let p = src.path().join(name);
            std::fs::write(&p, bytes).unwrap();
            p
        };
        let flow = file("flow", &mac_program("1.0"));
        let builder = file("agentflow-builder", &mac_program("1.0"));
        // An older version's, left from before: removed once 1.0's are there.
        std::fs::create_dir_all(dir(&c, "0.9", MAC)).unwrap();
        std::fs::write(dir(&c, "0.9", MAC).join("flow"), mac_program("0.9")).unwrap();

        let err = |files: &[PathBuf]| add_of(&c, "1.0", MAC, files, false).unwrap_err().to_string();
        assert!(err(&[file("flow", &mac_program("1.1"))]).contains("is version 1.1"));
        assert!(
            err(&[file("flow", &[b"\x7fELF".as_slice(), &stamp_then(b"1.0\0")].concat())])
                .contains("isn't a program for")
        );
        assert!(err(&[file("flow", &mac_program("1.0")[..8])]).contains("doesn't say its version"));
        assert!(err(&[file("agentflow", &mac_program("1.0"))]).contains("programs handed out are"));
        assert!(add_of(&c, "1.0", "linux-arm64", std::slice::from_ref(&flow), false).is_err());
        let flow = file("flow", &mac_program("1.0"));
        assert!(add_of(&c, "1.0", MAC, std::slice::from_ref(&flow), true).is_ok());
        assert!(local_of(&c, "1.0", MAC, "flow").is_none(), "only checked");

        assert_eq!(add_of(&c, "1.0", MAC, &[flow, builder], false).unwrap(), ["flow", "agentflow-builder"]);
        let got = local_of(&c, "1.0", MAC, "flow").unwrap();
        assert_eq!(std::fs::read(&got).unwrap(), mac_program("1.0"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&got).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(local_of(&c, "1.0", MAC, "agentflow-builder").is_some());
        assert!(local_of(&c, "1.1", MAC, "flow").is_none(), "another version has none");
        assert!(local_of(&c, "1.0", MAC, "agentflow").is_none());
        assert!(!dir(&c, "0.9", MAC).exists(), "the old version's are gone");
    }

    /// D-334: Windows gets flow.exe only, and only a program for x86-64 Windows.
    #[test]
    fn windows_gets_its_flow_exe() {
        let data = tempfile::tempdir().unwrap();
        let c = config(data.path());
        let p = data.path().join("flow.exe");
        let add = |bytes: &[u8]| {
            std::fs::write(&p, bytes).unwrap();
            add_of(&c, "1.0", WINDOWS, std::slice::from_ref(&p), false)
        };
        assert!(add(&mac_program("1.0")).unwrap_err().to_string().contains("isn't a program for"));
        let mut arm = windows_program("1.0");
        arm[0x84..0x86].copy_from_slice(&[0x64, 0xaa]);
        assert!(add(&arm).unwrap_err().to_string().contains("isn't a program for"));
        assert!(add(b"MZ").is_err(), "cut short");
        assert!(add(&windows_program("1.1")).unwrap_err().to_string().contains("is version 1.1"));
        assert_eq!(add(&windows_program("1.0")).unwrap(), ["flow.exe"]);
        assert!(local_of(&c, "1.0", WINDOWS, "flow.exe").is_some());
        assert!(local_of(&c, "1.0", WINDOWS, "flow").is_none() && local_of(&c, "1.0", MAC, "flow.exe").is_none());
    }

    #[test]
    fn macs_programs_come_from_releases_only_for_releases() {
        let c = Config { releases_url: "https://example.org/r/".into(), ..config(Path::new("/nowhere")) };
        assert_eq!(release_url(&c, "0.4.0", MAC).as_deref(), Some("https://example.org/r/v0.4.0"));
        assert_eq!(release_url(&c, "0.5.0-rc.1", MAC).as_deref(), Some("https://example.org/r/v0.5.0-rc.1"));
        assert_eq!(release_url(&c, "0.4.1-dev.5+gde73aff", MAC), None);
        assert_eq!(release_url(&c, "0.5.0-rc.1.2+gde73aff", MAC), None);
        assert_eq!(release_url(&c, "0.0.0-dev", MAC), None);
        assert_eq!(release_url(&c, "0.4.0", "linux-arm64"), None);
        assert_eq!(release_url(&config(Path::new("/nowhere")), "0.4.0", MAC), None, "turned off");
    }

    /// A release served over HTTP, as GitHub would: its tarball and SHA256SUMS.
    async fn serve_release(files: Vec<(String, Vec<u8>)>) -> String {
        use axum::extract::Path as P;
        let files = std::sync::Arc::new(files);
        let app = axum::Router::new().route(
            "/r/{tag}/{file}",
            axum::routing::get(move |P((_tag, file)): P<(String, String)>| {
                let files = files.clone();
                async move {
                    match files.iter().find(|(n, _)| *n == file) {
                        Some((_, b)) => (axum::http::StatusCode::OK, b.clone()),
                        None => (axum::http::StatusCode::NOT_FOUND, Vec::new()),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/r")
    }

    fn tarball(folder: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut out, flate2::Compression::fast());
            let mut t = tar::Builder::new(gz);
            for (name, bytes) in files {
                let mut h = tar::Header::new_gnu();
                h.set_size(bytes.len() as u64);
                h.set_mode(0o755);
                h.set_cksum();
                t.append_data(&mut h, format!("{folder}/{name}"), *bytes).unwrap();
            }
            t.into_inner().unwrap().finish().unwrap();
        }
        out
    }

    #[tokio::test]
    async fn macs_programs_are_taken_from_the_release_of_the_servers_version() {
        let v = "7.1.0";
        let name = format!("agentflow-{v}-{MAC}");
        let tgz = tarball(
            &name,
            &[
                ("flow", &mac_program(v)),
                ("agentflow-builder", &mac_program(v)),
                ("agentflow", b"the server"),
                ("README.md", b"readme"),
            ],
        );
        let sum = crate::builds::sha256_of(&tgz[..]).unwrap().0;
        let sums = format!("0000  agentflow-{v}-linux-x86_64.tar.gz\n{sum}  {name}.tar.gz\n");
        let url = serve_release(vec![(format!("{name}.tar.gz"), tgz), ("SHA256SUMS".into(), sums.into_bytes())]).await;
        let data = tempfile::tempdir().unwrap();
        let c = Config { releases_url: url, ..config(data.path()) };

        let flow = program_of(&c, v, MAC, "flow").await.expect("fetched");
        assert_eq!(std::fs::read(flow).unwrap(), mac_program(v));
        assert!(local_of(&c, v, MAC, "agentflow-builder").is_some());
        assert!(!dir(&c, v, MAC).join("agentflow").exists(), "only what's handed out");
        assert!(program_of(&c, v, MAC, "README.md").await.is_none());
    }

    #[tokio::test]
    async fn macs_programs_from_a_release_must_match_its_checksum_and_version() {
        let data = tempfile::tempdir().unwrap();
        for (v, stamped, sum_ok) in [("7.2.0", "7.2.0", false), ("7.3.0", "7.2.0", true)] {
            let name = format!("agentflow-{v}-{MAC}");
            let tgz = tarball(&name, &[("flow", &mac_program(stamped))]);
            let sum = if sum_ok { crate::builds::sha256_of(&tgz[..]).unwrap().0 } else { "0".repeat(64) };
            let sums = format!("{sum}  {name}.tar.gz\n");
            let url =
                serve_release(vec![(format!("{name}.tar.gz"), tgz), ("SHA256SUMS".into(), sums.into_bytes())]).await;
            let c = Config { releases_url: url, ..config(data.path()) };
            let c2 = c.clone();
            let err = fetch_release(&c, &release_url(&c2, v, MAC).unwrap(), v, MAC).await.unwrap_err();
            let want = if sum_ok { "is version 7.2.0" } else { "doesn't match its checksum" };
            assert!(format!("{err:#}").contains(want), "{v}: {err:#}");
            assert!(local_of(&c, v, MAC, "flow").is_none());
        }
    }
}
