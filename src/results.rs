//! What jobs send back for `flow remote --fetch`: `remote/results/<job>/<name>.tar.zst` in the
//! data folder. They can be large, so they're kept only as long as flow may still need them: an
//! hour after they were sent in full (time to try again when the unpacking failed), a day when
//! nobody fetched them. They were kept for a week before, which filled viber's disk (2026-12-23).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const KEPT_ONCE_SENT: Duration = Duration::from_secs(3600);
pub const KEPT: Duration = Duration::from_secs(86400);

pub fn dir(data: &Path) -> PathBuf {
    data.join("remote").join("results")
}

/// The empty file beside a result that says when it was last sent in full. Results end in
/// `.tar.zst`, so it's never one of them.
fn mark(result: &Path) -> PathBuf {
    let mut name = result.as_os_str().to_owned();
    name.push(".sent");
    name.into()
}

/// The whole result went out to flow.
pub fn sent(result: &Path) {
    if let Err(e) = std::fs::write(mark(result), b"") {
        tracing::warn!("marking {} as sent: {e}", result.display());
    }
}

/// A builder sent this result (again): nobody has fetched it yet.
pub fn arrived(result: &Path) {
    let _ = std::fs::remove_file(mark(result));
}

/// Deletes the results past their time, with the folders that leaves empty. Returns how many files
/// and bytes went.
pub fn clean(dir: &Path, now: SystemTime) -> (u64, u64) {
    let older = |p: &Path, age: Duration| {
        std::fs::metadata(p).and_then(|m| m.modified()).is_ok_and(|t| now.duration_since(t).is_ok_and(|d| d > age))
    };
    let (mut files, mut bytes) = (0, 0);
    let Ok(jobs) = std::fs::read_dir(dir) else { return (0, 0) };
    for job in jobs.flatten().map(|j| j.path()) {
        let Ok(inside) = std::fs::read_dir(&job) else { continue };
        for f in inside.flatten().map(|f| f.path()) {
            if f.extension().is_some_and(|x| x == "sent") {
                continue;
            }
            let size = std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
            if (older(&mark(&f), KEPT_ONCE_SENT) || older(&f, KEPT)) && std::fs::remove_file(&f).is_ok() {
                let _ = std::fs::remove_file(mark(&f));
                files += 1;
                bytes += size;
            }
        }
        // Only an empty folder goes, and not one a builder has just made for its upload.
        if older(&job, KEPT_ONCE_SENT) {
            let _ = std::fs::remove_dir(&job);
        }
    }
    (files, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_go_an_hour_after_they_were_sent_or_after_a_day() {
        let tmp = tempfile::tempdir().unwrap();
        let file = |job: &str, name: &str| {
            let p = tmp.path().join(job).join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"12345").unwrap();
            p
        };
        let (fetched, waiting, again) = (file("1", "a.tar.zst"), file("1", "b.tar.zst"), file("2", "a.tar.zst"));
        sent(&fetched);
        sent(&again);
        arrived(&again);
        let after = |minutes: u64| clean(tmp.path(), SystemTime::now() + Duration::from_secs(minutes * 60));

        assert_eq!(after(50), (0, 0));
        assert!(fetched.exists(), "flow may try again for an hour");
        assert_eq!(after(70), (1, 5));
        assert!(!fetched.exists() && !mark(&fetched).exists());
        assert!(waiting.exists() && again.exists(), "nobody has these yet");
        assert_eq!(after(23 * 60), (0, 0));
        assert_eq!(after(25 * 60), (2, 10));
        after(25 * 60);
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0, "no empty folders stay");
    }
}
