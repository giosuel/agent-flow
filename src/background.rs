//! The server's background loops (the GitHub poller, the transcript reader, the build
//! scheduler, …), kept running. Each runs as a task of its own under a supervisor: a panic ends
//! only that task, is written to the Log, and the loop starts again after a pause. Before, one
//! panic stopped a loop until the next restart, and nothing showed it (the review's A-7). Each
//! loop also notes when it last finished a round, so one that hangs shows in `/api/status` and
//! `flow status` (A-15).
//!
//! [`detached`] is for requests: work that must finish once it has begun (A-8).

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;

use crate::activity::{self, Action, Entry, Via};
use crate::auth::Actor;
use crate::db::Db;
use crate::util::now_ms;

/// How long a loop rests after a panic before it starts again: long enough not to fill the Log
/// when every round panics, short enough that a one-off costs little.
const PAUSE: Duration = Duration::from_secs(60);

/// The loops' health. One per server (in `AppState`), so tests' servers don't mix.
#[derive(Clone, Default)]
pub struct Loops(Arc<Mutex<BTreeMap<&'static str, Health>>>);

#[derive(Debug, Clone, Default)]
struct Health {
    every: Option<Duration>,
    started_at: i64,
    /// 0: no round finished yet.
    last_round: i64,
    panics: u32,
    stopped: bool,
}

/// One loop as `/api/status` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoopStatus {
    pub name: &'static str,
    /// How often it comes round, in seconds; None: it waits for work (the admin socket).
    pub every_s: Option<u64>,
    /// When it last finished a round, with or without an error it logged (ms); None: not yet.
    pub last_round: Option<i64>,
    /// Seconds since then, or since it started.
    pub quiet_s: i64,
    /// No round for more than twice its period and 5 minutes: most likely it hangs.
    pub late: bool,
    /// Panics caught, each followed by a fresh start.
    pub panics: u32,
    /// Ended for good: it couldn't start (the log says why).
    pub stopped: bool,
}

impl Loops {
    /// Every loop, by name.
    pub fn status(&self, now: i64) -> Vec<LoopStatus> {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.iter()
            .map(|(name, h)| {
                let quiet_s = (now - h.last_round.max(h.started_at)).max(0) / 1000;
                let late = !h.stopped
                    && h.every.is_some_and(|every| quiet_s as u64 > every.as_secs() * 2 + LATE_SLACK.as_secs());
                LoopStatus {
                    name,
                    every_s: h.every.map(|e| e.as_secs()),
                    last_round: (h.last_round > 0).then_some(h.last_round),
                    quiet_s,
                    late,
                    panics: h.panics,
                    stopped: h.stopped,
                }
            })
            .collect()
    }

    fn with(&self, name: &'static str, f: impl FnOnce(&mut Health)) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        f(map.entry(name).or_default());
    }
}

/// A round may take this much longer than the loop's period before it counts as late (a poll of
/// every project, a first read of the transcripts).
const LATE_SLACK: Duration = Duration::from_secs(300);

/// A loop's own line in [`Loops`].
#[derive(Clone)]
pub struct Beat {
    loops: Loops,
    name: &'static str,
}

impl Beat {
    /// A round finished (with or without an error the loop logged itself): it isn't stuck.
    pub fn round(&self) {
        self.loops.with(self.name, |h| h.last_round = now_ms());
    }
}

/// Runs a loop under a supervisor. `run` makes the loop afresh: at the start, and again a minute
/// after it panicked. A loop that returns has ended for good, and shows as stopped. `every` is how
/// often it should finish a round; None for one that waits for work.
pub fn supervise<F, Fut>(state: crate::web::AppState, name: &'static str, every: Option<Duration>, run: F)
where
    F: Fn(crate::web::AppState, Beat) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (loops, db) = (state.loops.clone(), state.db.clone());
    spawn(loops, db, state, name, every, PAUSE, run);
}

fn spawn<C, F, Fut>(
    loops: Loops,
    db: Db,
    ctx: C,
    name: &'static str,
    every: Option<Duration>,
    pause: Duration,
    run: F,
) -> tokio::task::JoinHandle<()>
where
    C: Clone + Send + 'static,
    F: Fn(C, Beat) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    loops.with(name, |h| *h = Health { every, started_at: now_ms(), ..Health::default() });
    let beat = Beat { loops: loops.clone(), name };
    tokio::spawn(async move {
        loop {
            match tokio::spawn(run(ctx.clone(), beat.clone())).await {
                Ok(()) => {
                    loops.with(name, |h| h.stopped = true);
                    return;
                }
                Err(e) if e.is_panic() => {
                    let why = panic_text(e.into_panic());
                    loops.with(name, |h| h.panics += 1);
                    tracing::error!("{name} panicked: {why}; it starts again in {} s", pause.as_secs());
                    let what = format!("{name} stopped on a panic ({why}); it starts again in {} s", pause.as_secs());
                    let e = Entry::new(&Actor::System(name), Via::System, Action::System, what).severity("error");
                    activity::write(&db, e).await;
                    tokio::time::sleep(pause).await;
                }
                // Cancelled: the server is stopping.
                Err(_) => return,
            }
        }
    })
}

fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    match payload.downcast::<String>() {
        Ok(s) => *s,
        Err(p) => p.downcast_ref::<&str>().map_or_else(|| "no message".to_owned(), |s| (*s).to_owned()),
    }
}

/// Runs `work` as a task of its own and waits for it. A request's handler is dropped at its next
/// await when the client goes away (a phone losing its signal, a closed tab, a proxy's timeout);
/// work that changes things outside the database, or writes in several steps, must not stop
/// halfway. The task runs to its end either way; only the answer is lost when nobody waits.
pub async fn detached<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> anyhow::Result<T> {
    tokio::spawn(work).await.map_err(|e| anyhow::anyhow!("the work stopped halfway: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::q;
    use std::sync::atomic::{AtomicU32, Ordering};

    async fn until(what: &str, mut ok: impl FnMut() -> bool) {
        for _ in 0..200 {
            if ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting until {what}");
    }

    /// Unexpected data from GitHub panics a round: the loop is logged, starts again after its
    /// pause, and goes on. Before, the task ended and the loop was gone until a restart.
    #[tokio::test]
    async fn a_loop_that_panics_starts_again_and_goes_on() {
        let (loops, db) = (Loops::default(), Db::open_memory());
        let starts = Arc::new(AtomicU32::new(0));
        let rounds = Arc::new(AtomicU32::new(0));
        spawn(
            loops.clone(),
            db.clone(),
            (starts.clone(), rounds.clone()),
            "GitHub poller",
            Some(Duration::from_secs(180)),
            Duration::from_millis(20),
            |(starts, rounds), beat| async move {
                if starts.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("no head branch in the PR");
                }
                loop {
                    rounds.fetch_add(1, Ordering::SeqCst);
                    beat.round();
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            },
        );
        until("the loop runs again", || rounds.load(Ordering::SeqCst) >= 2).await;
        assert_eq!(starts.load(Ordering::SeqCst), 2, "started once more after the panic");
        let st = loops.status(now_ms());
        assert_eq!(st.len(), 1);
        assert_eq!((st[0].name, st[0].panics, st[0].late, st[0].stopped), ("GitHub poller", 1, false, false));
        assert!(st[0].last_round.is_some());
        let log: Vec<(String, String)> = db
            .run(async |c| {
                let rows = q!("SELECT summary, severity FROM log ORDER BY seq").rows(c).await.map(|v| {
                    v.into_iter().map(|r| -> anyhow::Result<_> {
                        let r = &r;
                        Ok((r.get(0)?, r.get(1)?))
                    })
                })?;
                rows.collect::<Result<Vec<_>, _>>()
            })
            .await
            .unwrap();
        assert!(
            log.iter().any(|(s, sev)| s.starts_with("GitHub poller stopped on a panic (no head branch in the PR)")
                && sev == "error"),
            "{log:?}"
        );
    }

    /// A round that never ends shows: the loop is late once it's quiet for twice its period and
    /// the slack. One that ended for good shows as stopped, not late.
    #[test]
    fn a_hung_loop_is_late_and_an_ended_one_stopped() {
        let loops = Loops::default();
        let now = now_ms();
        loops.with("usage", |h| {
            *h =
                Health { every: Some(Duration::from_secs(3600)), started_at: now - 9 * 3_600_000, ..Health::default() };
            h.last_round = now - 3 * 3_600_000;
        });
        loops.with("transcript reader", |h| {
            *h = Health { every: Some(Duration::from_secs(300)), started_at: now - 3_600_000, ..Health::default() };
            h.last_round = now - 60_000;
        });
        loops.with("admin socket", |h| {
            *h = Health { every: None, started_at: now - 3_600_000, stopped: true, ..Health::default() };
        });
        let st = loops.status(now);
        let by = |n: &str| st.iter().find(|s| s.name == n).unwrap().clone();
        assert!(by("usage").late, "no usage round for 3 hours");
        assert_eq!(by("usage").quiet_s, 3 * 3600);
        assert!(!by("transcript reader").late);
        assert_eq!((by("admin socket").late, by("admin socket").stopped), (false, true));
        assert_eq!(by("admin socket").last_round, None);
    }

    /// A request that goes away doesn't stop the work it started.
    #[tokio::test]
    async fn detached_work_finishes_when_nobody_waits() {
        let (gate, done) = (Arc::new(tokio::sync::Notify::new()), Arc::new(AtomicU32::new(0)));
        let (g, d) = (gate.clone(), done.clone());
        let request = tokio::spawn(detached(async move {
            g.notified().await;
            d.fetch_add(1, Ordering::SeqCst);
        }));
        tokio::time::sleep(Duration::from_millis(20)).await;
        request.abort();
        gate.notify_one();
        until("the work finished", || done.load(Ordering::SeqCst) == 1).await;
    }
}
