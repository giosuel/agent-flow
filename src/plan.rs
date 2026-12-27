//! The plan's usage limits (the owner, 2026-11-17, M13: "is there a way to programmatically get
//! the usage in % from claude?"): Claude Code gives its status line the account's 5-hour and weekly
//! windows (`rate_limits`: how much is used, when each resets). `flow statusline` sends them here
//! at most once a minute; the limits are the account's, so any session's sample stands for all.

use crate::q;
use crate::sql::{Conn, Row};
use serde::{Deserialize, Serialize};

/// One window as Claude Code reports it: % used, and when it resets (Unix seconds).
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
pub struct Window {
    pub used_percentage: f64,
    pub resets_at: i64,
}

/// Claude Code's `rate_limits`: either window may be missing (not reported, or already reset).
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq)]
pub struct Limits {
    #[serde(default)]
    pub five_hour: Option<Window>,
    #[serde(default)]
    pub seven_day: Option<Window>,
}

impl Limits {
    fn sane(w: Option<Window>) -> Option<Window> {
        w.filter(|w| {
            (0.0..=1000.0).contains(&w.used_percentage) && w.resets_at > 1_600_000_000 && w.resets_at < 4_000_000_000
        })
    }

    pub fn checked(self) -> Self {
        Self { five_hour: Self::sane(self.five_hour), seven_day: Self::sane(self.seven_day) }
    }

    pub fn is_empty(&self) -> bool {
        self.five_hour.is_none() && self.seven_day.is_none()
    }
}

/// A stored sample: when, and the two windows (resets in milliseconds).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Sample {
    pub at: i64,
    pub five_pct: Option<f64>,
    pub five_reset: Option<i64>,
    pub week_pct: Option<f64>,
    pub week_reset: Option<i64>,
}

/// The window lengths, for where a window started.
pub const FIVE_HOURS: i64 = 5 * 3_600_000;
pub const WEEK: i64 = 7 * 86_400_000;

/// A window that just passed 80% (the owner, 2026-11-17: a push, once per window, D-195).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Crossed {
    pub five: bool,
    pub pct: f64,
    pub reset: i64,
}

/// What [`store`] did: whether it kept the sample, and the windows it saw pass 80%.
#[derive(Debug, Default, PartialEq)]
pub struct Stored {
    pub kept: bool,
    pub crossed: Vec<Crossed>,
}

/// How far the week's % must fall, in points, to be a reset: parallel sessions' replies can be a
/// point or two apart.
const RESET_DROP: f64 = 5.0;

/// Two samples' resets are the same window's: they can come a second apart.
const SAME: i64 = 120_000;

/// A reset used during a week, which leaves the week's end where it was.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reset {
    pub at: i64,
    /// % used just before it.
    pub used: f64,
}

/// The resets used in the week that ends at `reset`, oldest first.
pub async fn resets(conn: &mut Conn, reset: i64) -> anyhow::Result<Vec<Reset>> {
    q!("SELECT at, used FROM plan_resets WHERE abs(week_reset - ?1) < ?2 ORDER BY at", reset, SAME)
        .rows(conn)
        .await?
        .iter()
        .map(|r| Ok(Reset { at: r.get(0)?, used: r.get(1)? }))
        .collect()
}

/// Whether the week's `pct` in a reply at `replied` means a reset was used since the samples before
/// it, and which. Those of a `flow` that doesn't say when its session had its reply could be an
/// idle session's: among them, the reset is where the % was lowest after its highest.
async fn reset_used(conn: &mut Conn, pct: f64, reset: i64, replied: i64, since: i64) -> anyhow::Result<Option<Reset>> {
    let top: Option<(f64, i64)> = q!(
        "SELECT week_pct, at FROM plan_samples
         WHERE at >= ?1 AND week_pct IS NOT NULL AND abs(week_reset - ?2) < ?3
         ORDER BY week_pct DESC, at LIMIT 1",
        since,
        reset,
        SAME
    )
    .opt(conn)
    .await?
    .map(|r| anyhow::Ok((r.get(0)?, r.get(1)?)))
    .transpose()?;
    let Some((used, top_at)) = top.filter(|(top, _)| top - pct >= RESET_DROP) else { return Ok(None) };
    let low: Option<i64> = q!(
        "SELECT at FROM plan_samples
         WHERE at > ?1 AND replied_at IS NULL AND week_pct <= ?2 AND abs(week_reset - ?3) < ?4
         ORDER BY week_pct, at LIMIT 1",
        top_at,
        pct,
        reset,
        SAME
    )
    .opt(conn)
    .await?
    .map(|r| r.get(0))
    .transpose()?;
    Ok(Some(Reset { at: low.unwrap_or(replied).max(top_at + 1), used }))
}

/// Keeps a sample unless one came in the last 50 seconds, or a newer reply's is there already.
/// `replied_at`: when the session that sent it had its last reply, which the numbers are from.
pub async fn store(
    conn: &mut Conn,
    l: &Limits,
    at: i64,
    replied_at: Option<i64>,
    project_id: Option<i64>,
    machine: &str,
) -> anyhow::Result<Stored> {
    let l = l.checked();
    if l.is_empty() {
        return Ok(Stored::default());
    }
    let recent: bool = q!("SELECT EXISTS (SELECT 1 FROM plan_samples WHERE at > ?1)", at - 50_000).one(conn).await?;
    if recent {
        return Ok(Stored::default());
    }
    let replied_at = replied_at.map(|t| t.min(at));
    if let Some(t) = replied_at {
        let newer: bool = q!("SELECT EXISTS (SELECT 1 FROM plan_samples WHERE replied_at > ?1 AND at <= ?2)", t, at)
            .one(conn)
            .await?;
        if newer {
            return Ok(Stored::default());
        }
    }
    // Where the week's count began: its last reset used, if any.
    let mut since = 0;
    if let Some(w) = l.seven_day {
        let ms = w.resets_at * 1000;
        if let Some(r) = resets(conn, ms).await?.last() {
            since = r.at;
        }
        match replied_at {
            Some(t) => {
                if let Some(r) = reset_used(conn, w.used_percentage, ms, t, since).await? {
                    q!("INSERT INTO plan_resets (at, week_reset, used) VALUES (?1, ?2, ?3)", r.at, ms, r.used)
                        .exec(conn)
                        .await?;
                    // What idle sessions sent after it is from before it.
                    q!(
                        "UPDATE plan_samples SET week_pct = NULL
                         WHERE at >= ?1 AND week_pct > ?2 AND abs(week_reset - ?3) < ?4",
                        r.at,
                        w.used_percentage,
                        ms,
                        SAME
                    )
                    .exec(conn)
                    .await?;
                    since = r.at;
                }
            }
            // After a reset, a number without its time could be from before it.
            None if since > 0 => return Ok(Stored::default()),
            None => {}
        }
    }
    // A window at 80% or more that no earlier sample saw there: once per window, and again after a
    // reset.
    let mut crossed = Vec::new();
    for (five, w, pct, reset) in
        [(true, l.five_hour, "five_pct", "five_reset"), (false, l.seven_day, "week_pct", "week_reset")]
    {
        let Some(w) = w.filter(|w| w.used_percentage >= 80.0) else { continue };
        let ms = w.resets_at * 1000;
        let seen: bool = q!(
            format!(
                "SELECT EXISTS (SELECT 1 FROM plan_samples WHERE {pct} >= 80 AND abs({reset} - ?1) < ?2 AND at >= ?3)"
            ),
            ms,
            SAME,
            since
        )
        .one(conn)
        .await?;
        if !seen {
            crossed.push(Crossed { five, pct: w.used_percentage, reset: ms });
        }
    }
    q!(
        "INSERT INTO plan_samples (at, five_pct, five_reset, week_pct, week_reset, project_id, machine, replied_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        at,
        l.five_hour.map(|w| w.used_percentage),
        l.five_hour.map(|w| w.resets_at * 1000),
        l.seven_day.map(|w| w.used_percentage),
        l.seven_day.map(|w| w.resets_at * 1000),
        project_id,
        machine.chars().take(64).collect::<String>(),
        replied_at
    )
    .exec(conn)
    .await?;
    Ok(Stored { kept: true, crossed })
}

fn sample(r: &Row) -> anyhow::Result<Sample> {
    Ok(Sample { at: r.get(0)?, five_pct: r.get(1)?, five_reset: r.get(2)?, week_pct: r.get(3)?, week_reset: r.get(4)? })
}

/// The newest sample.
pub async fn latest(conn: &mut Conn) -> anyhow::Result<Option<Sample>> {
    q!("SELECT at, five_pct, five_reset, week_pct, week_reset FROM plan_samples ORDER BY at DESC LIMIT 1")
        .opt(conn)
        .await
        .and_then(|o| o.map(|r| sample(&r)).transpose())
}

/// The samples between two times, oldest first.
pub async fn between(conn: &mut Conn, from: i64, to: i64) -> anyhow::Result<Vec<Sample>> {
    let rows = q!("SELECT at, five_pct, five_reset, week_pct, week_reset FROM plan_samples WHERE at >= ?1 AND at < ?2 ORDER BY at", from, to).rows(conn).await.map(|v| v.into_iter().map(|r| sample(&r)))?;
    rows.collect::<Result<_, _>>()
}

/// A window that's over: when it ran and how much of it was used at most; `limit_at` when it
/// reached 100%. A week with a reset used in it counts what was used before it too, so its peak can
/// be over 100%.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Past {
    pub start: i64,
    pub end: i64,
    pub peak: f64,
    pub limit_at: Option<i64>,
}

/// The last `n` windows that ended before `now`, newest first: the 5-hour ones, or the weeks.
pub async fn past(conn: &mut Conn, five: bool, now: i64, n: usize) -> anyhow::Result<Vec<Past>> {
    let (pct, reset, len) =
        if five { ("five_pct", "five_reset", FIVE_HOURS) } else { ("week_pct", "week_reset", WEEK) };
    // Resets can come a second apart between samples of one window: grouped by the minute.
    let minute = format!("{} * 60000", crate::sql::Dialect::of(conn).idiv(reset, "60000"));
    let rows = q!(
        format!(
            "SELECT {minute} AS r, max({pct}), min(CASE WHEN {pct} >= 100 THEN at END)
         FROM plan_samples WHERE {reset} IS NOT NULL AND {pct} IS NOT NULL AND {minute} <= ?1
         GROUP BY r ORDER BY r DESC LIMIT ?2"
        ),
        now,
        n as i64
    )
    .rows(conn)
    .await
    .map(|v| {
        v.into_iter().map(|r| -> anyhow::Result<_> {
            let r = &r;
            let end: i64 = r.get(0)?;
            Ok(Past { start: end - len, end, peak: r.get(1)?, limit_at: r.get(2)? })
        })
    })?;
    let mut past: Vec<Past> = rows.collect::<Result<_, _>>()?;
    if !five {
        for w in &mut past {
            let used = resets(conn, w.end).await?;
            let Some(last) = used.last() else { continue };
            let after: Option<f64> = q!(
                "SELECT max(week_pct) FROM plan_samples WHERE at >= ?1 AND abs(week_reset - ?2) < ?3",
                last.at,
                w.end,
                SAME
            )
            .one(conn)
            .await?;
            w.peak = used.iter().map(|r| r.used).sum::<f64>() + after.unwrap_or(0.0);
        }
    }
    Ok(past)
}

/// The middle value (the mean of the two middle ones for an even count).
pub fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let m = v.len() / 2;
    Some(if !v.len().is_multiple_of(2) { v[m] } else { (v[m - 1] + v[m]) / 2.0 })
}

pub const DAY: i64 = 86_400_000;

/// The week's pace (the owner, 2026-11-27: "where we are in the weekly token budget compared where
/// we are in the week, if we are ahead or behind, and then also an indication when we will run out
/// of tokens if we continue at the current usage"; drawn as a burn-up chart, D-295).
#[derive(Debug, Clone, PartialEq)]
pub struct Pace {
    /// The week: from its start (its reset less seven days) to its reset.
    pub start: i64,
    pub reset: i64,
    pub now: i64,
    /// Where the count began: the week's start, or the last reset used in it.
    pub since: i64,
    /// % used since then: the highest sample, taken as still true now.
    pub used: f64,
    /// % of the week gone.
    pub gone: f64,
    /// % a day over the last 24 hours (since the count began when that's later), and over the whole
    /// time since it began; none in its first three hours.
    pub day_rate: Option<f64>,
    pub week_rate: Option<f64>,
    /// Whether `day_rate` covers a whole day.
    pub full_day: bool,
    /// The week's % used over time, oldest first: 0% at its start, the samples (thinned to one every
    /// 20 minutes, but always the one that reached 100%), and `used` now.
    pub points: Vec<(i64, f64)>,
}

impl Pace {
    /// How many points of the budget more than an even pace has used (less: behind).
    pub fn ahead(&self) -> f64 {
        self.used - self.even_at(self.now)
    }

    /// Whether a reset was used this week.
    pub fn was_reset(&self) -> bool {
        self.since > self.start
    }

    /// % an even pace has used at `t`: from 0% where the count began to 100% at the week's end.
    pub fn even_at(&self, t: i64) -> f64 {
        let from = if t < self.since { self.start } else { self.since };
        ((t - from) as f64 / (self.reset - from).max(1) as f64 * 100.0).clamp(0.0, 100.0)
    }

    /// When `rate` (% a day) from now reaches 100%, if that's before the reset; when it did, if it
    /// already has.
    pub fn runs_out(&self, rate: f64) -> Option<i64> {
        if self.used >= 100.0 {
            return self.points.iter().find(|(t, p)| *t > self.since && *p >= 100.0).map(|(t, _)| *t);
        }
        if rate <= 0.0 {
            return None;
        }
        // In f64 until it's known to be before the reset: a rate near 0 puts it further away than
        // an i64 of milliseconds reaches (04-3).
        let ms = (100.0 - self.used) / rate * DAY as f64;
        if ms < (self.reset - self.now) as f64 { Some(self.now + ms as i64) } else { None }
    }

    /// Where `rate` (% a day) from now ends at the reset, at most 100%.
    pub fn ends_at(&self, rate: f64) -> f64 {
        (self.used + rate.max(0.0) * (self.reset - self.now) as f64 / DAY as f64).min(100.0)
    }

    /// % used at `t`, between the points (the last one after it).
    pub fn used_at(&self, t: i64) -> f64 {
        let i = self.points.partition_point(|(at, _)| *at <= t);
        match (i.checked_sub(1).map(|k| self.points[k]), self.points.get(i).copied()) {
            (Some((a, pa)), Some((b, pb))) if b > a => pa + (pb - pa) * (t - a) as f64 / (b - a) as f64,
            (Some((_, p)), _) => p,
            (None, Some((_, p))) => p,
            (None, None) => 0.0,
        }
    }
}

/// The current week's pace, from its samples; none without a sample of a week still running.
pub async fn week_pace(conn: &mut Conn, now: i64) -> anyhow::Result<Option<Pace>> {
    let Some(last) = latest(conn).await? else { return Ok(None) };
    let (Some(used), Some(reset)) = (last.week_pct, last.week_reset) else { return Ok(None) };
    if reset <= now {
        return Ok(None);
    }
    let start = reset - WEEK;
    let resets = resets(conn, reset).await?;
    let mut next = resets.iter().peekable();
    // This week's samples (a reset can come a second apart between samples), going down
    // only where a reset was used.
    let mut points = vec![(start, 0.0)];
    let mut top = 0.0_f64;
    for s in between(conn, start, now + 1).await? {
        // A reset used: straight down to 0% from what was used before it.
        while let Some(r) = next.next_if(|r| r.at <= s.at) {
            points.extend([(r.at, r.used), (r.at, 0.0)]);
            top = 0.0;
        }
        let (Some(p), Some(r)) = (s.week_pct, s.week_reset) else { continue };
        if (r - reset).abs() >= SAME {
            continue;
        }
        // The sample that reached 100% stays whatever the thinning says: "used up" is its time, not
        // the next kept point's or now's (04-1).
        let reached = top < 100.0 && p >= 100.0;
        top = top.max(p);
        if reached || s.at - points[points.len() - 1].0 >= 20 * 60_000 {
            points.push((s.at, top));
        }
    }
    let used = used.max(top);
    let since = resets.last().map_or(start, |r| r.at);
    match points.last_mut() {
        Some(last) if last.0 >= now => last.1 = used,
        _ => points.push((now, used)),
    }
    let mut pace = Pace {
        start,
        reset,
        now,
        since,
        used,
        gone: ((now - start) as f64 / WEEK as f64 * 100.0).clamp(0.0, 100.0),
        day_rate: None,
        week_rate: None,
        full_day: now - since >= DAY,
        points,
    };
    if now - since >= 3 * 3_600_000 {
        let from = (now - DAY).max(since);
        pace.day_rate = Some((used - pace.used_at(from)).max(0.0) / (now - from) as f64 * DAY as f64);
        pace.week_rate = Some(used / (now - since) as f64 * DAY as f64);
    }
    Ok(Some(pace))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[tokio::test]
    async fn the_weeks_pace_compares_used_with_the_week_gone_and_says_when_it_runs_out() {
        let db = Db::open_memory();
        db.run(async |c| {
            let h = 3_600_000_i64;
            let reset = 1_764_600_000_000_i64; // a reset on the minute, in ms
            let start = reset - WEEK;
            let sample = async |c: &mut crate::sql::Conn, at: i64, pct: f64, r: i64| {
                let l =
                    Limits { five_hour: None, seven_day: Some(Window { used_percentage: pct, resets_at: r / 1000 }) };
                super::store(c, &l, at, None, None, "").await
            };
            assert_eq!(super::week_pace(c, start + h).await?, None, "no samples");
            // Last week's sample doesn't count; this week: 30% by day 3, then 20 points in the
            // last day (one sample every 10 minutes, kept one every 20).
            sample(c, start - h, 90.0, start).await?;
            sample(c, start + 2 * DAY, 30.0, reset + 1000).await?;
            let now = start + 3 * DAY + 12 * h;
            for k in 0..=24 * 6 {
                let at = now - DAY + k * 600_000;
                sample(c, at, 30.0 + 20.0 * (k as f64 / 144.0), reset).await?;
            }
            let p = super::week_pace(c, now).await?.unwrap();
            assert_eq!((p.start, p.reset), (start, reset));
            assert!((p.used - 50.0).abs() < 1e-9, "{}", p.used);
            assert!((p.gone - 50.0).abs() < 1e-9, "3.5 of 7 days: {}", p.gone);
            assert!(p.ahead().abs() < 1e-9);
            assert_eq!(p.points[0], (start, 0.0));
            assert!(p.points.windows(2).all(|w| w[1].0 - w[0].0 >= 20 * 60_000 || w[1].0 == now), "thinned");
            assert!(p.points.len() < 80, "{}", p.points.len());
            let day = p.day_rate.unwrap();
            assert!((day - 20.0).abs() < 0.2, "20 points in the last day: {day}");
            let week = p.week_rate.unwrap();
            assert!((week - 50.0 / 3.5).abs() < 1e-6, "{week}");
            assert!(p.full_day);
            // At 20% a day the other 50% take 2.5 days, before the reset in 3.5.
            let out = p.runs_out(day).unwrap();
            assert!((out - (now + 5 * DAY / 2)).abs() < 2 * h, "{}", (out - now) as f64 / DAY as f64);
            assert_eq!(p.ends_at(day), 100.0);
            // At 10% a day it lasts, and ends at 85%; at none it never runs out.
            assert_eq!(p.runs_out(10.0), None);
            assert!((p.ends_at(10.0) - 85.0).abs() < 1e-9);
            assert_eq!(p.runs_out(0.0), None);
            // Between two kept points, and after the last.
            assert!((p.used_at(start + DAY) - 15.0).abs() < 1e-9, "0% at the start, 30% two days in");
            assert_eq!(p.used_at(now + h), 50.0);
            // Used up: when it reached 100%.
            sample(c, now + h, 100.0, reset).await?;
            let p = super::week_pace(c, now + 2 * h).await?.unwrap();
            assert_eq!(p.runs_out(5.0), Some(now + h));
            assert_eq!(p.points.iter().filter(|(t, _)| *t >= now).count(), 3, "now, the 100% sample, and now again");
            Ok(())
        })
        .await
        .unwrap();
        // A young week has no rate yet; a week that's over has no pace.
        let young = Db::open_memory();
        young
            .run(async |c| {
                let reset = 1_764_600_000_000_i64;
                let start = reset - WEEK;
                let l = Limits {
                    five_hour: None,
                    seven_day: Some(Window { used_percentage: 4.0, resets_at: reset / 1000 }),
                };
                super::store(c, &l, start + 3_600_000, None, None, "").await?;
                let p = super::week_pace(c, start + 7_200_000).await?.unwrap();
                assert_eq!((p.day_rate, p.week_rate, p.full_day), (None, None, false));
                assert_eq!((p.used, p.points.len()), (4.0, 3));
                assert_eq!(super::week_pace(c, reset + 1).await?, None);
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn used_up_is_when_a_sample_said_100_not_now() {
        let db = Db::open_memory();
        db.run(async |c| {
            let reset = 1_764_600_000_000_i64;
            let start = reset - WEEK;
            let sample = async |c: &mut crate::sql::Conn, at: i64, pct: f64| {
                let l = Limits {
                    five_hour: None,
                    seven_day: Some(Window { used_percentage: pct, resets_at: reset / 1000 }),
                };
                super::store(c, &l, at, None, None, "").await
            };
            let t0 = start + 3 * DAY;
            sample(c, t0, 95.0).await?;
            // Under 20 minutes later, so thinning alone would drop it; then nothing (the limit is hit).
            sample(c, t0 + 10 * 60_000, 100.0).await?;
            // The page opened 5 and 6 hours later says the same time.
            for later in [5, 6] {
                let p = super::week_pace(c, t0 + later * 3_600_000).await?.unwrap();
                assert_eq!(p.runs_out(0.0), Some(t0 + 10 * 60_000), "{later} h later");
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_reset_used_in_the_week_starts_the_count_again() {
        let db = Db::open_memory();
        db.run(async |c| {
            let h = 3_600_000_i64;
            let reset = 1_764_600_000_000_i64;
            let start = reset - WEEK;
            // `replied`: how long before the sample its session had its last reply; None: not said.
            let sample = async |c: &mut crate::sql::Conn, at: i64, pct: f64, replied: Option<i64>| {
                let l = Limits {
                    five_hour: None,
                    seven_day: Some(Window { used_percentage: pct, resets_at: reset / 1000 }),
                };
                super::store(c, &l, at, replied.map(|r| at - r), None, "").await
            };
            sample(c, start + 2 * DAY, 60.0, Some(0)).await?;
            assert_eq!(sample(c, start + 3 * DAY, 94.0, Some(0)).await?.crossed.len(), 1);
            // Lower, but from an older reply, or by a point or two: an idle or a parallel session.
            assert!(!sample(c, start + 3 * DAY + h, 40.0, Some(DAY)).await?.kept);
            assert!(sample(c, start + 3 * DAY + h, 92.0, Some(0)).await?.kept);
            assert_eq!(super::resets(c, reset).await?, vec![]);
            assert_eq!(super::week_pace(c, start + 3 * DAY + h).await?.unwrap().used, 94.0);
            // Lower from a newer reply: a reset. An idle session's 94% afterwards doesn't count.
            let at = start + 3 * DAY + 12 * h;
            assert!(sample(c, at, 1.0, Some(0)).await?.kept);
            assert!(!sample(c, at + h, 94.0, Some(6 * h)).await?.kept);
            assert!(!sample(c, at + h, 94.0, None).await?.kept, "one that doesn't say when could be older");
            assert_eq!(super::resets(c, reset).await?, vec![Reset { at, used: 94.0 }]);
            let p = super::week_pace(c, at + h).await?.unwrap();
            assert_eq!((p.used, p.since, p.day_rate, p.was_reset()), (1.0, at, None, true));
            // Half the time left after it: 50% is an even pace, and the rates count from it.
            sample(c, at + 2 * h, 20.0, Some(0)).await?;
            let now = at + (reset - at) / 2;
            sample(c, now, 50.0, Some(0)).await?;
            let p = super::week_pace(c, now).await?.unwrap();
            assert!(p.ahead().abs() < 1e-9 && p.gone > 70.0, "{} {}", p.ahead(), p.gone);
            assert!((p.week_rate.unwrap() - 50.0 / ((now - at) as f64 / DAY as f64)).abs() < 1e-9);
            assert_eq!((p.used_at(at - 1).round(), p.used_at(at)), (94.0, 0.0), "straight down");
            // 80% is told once more, and used up is the time after the reset.
            assert_eq!(sample(c, now + h, 85.0, Some(0)).await?.crossed.len(), 1);
            sample(c, now + 2 * h, 100.0, Some(0)).await?;
            let p = super::week_pace(c, now + 3 * h).await?.unwrap();
            assert_eq!(p.runs_out(0.0), Some(now + 2 * h));
            // Once over, the week counts both parts: what it cost was for 194%.
            assert_eq!(super::past(c, false, reset + 1, 5).await?[0].peak, 194.0);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_reset_from_before_replies_had_a_time_is_found_where_it_was() {
        let db = Db::open_memory();
        db.run(async |c| {
            let h = 3_600_000_i64;
            let reset = 1_764_600_000_000_i64;
            let start = reset - WEEK;
            let sample = async |c: &mut crate::sql::Conn, at: i64, pct: f64, replied: Option<i64>| {
                let l = Limits {
                    five_hour: None,
                    seven_day: Some(Window { used_percentage: pct, resets_at: reset / 1000 }),
                };
                super::store(c, &l, at, replied, None, "").await
            };
            let top = start + 2 * DAY;
            // 94%, an idle session's 30%, then the reset at 5 h, with idle 94%s in between.
            for (k, pct) in [94.0, 30.0, 94.0, 94.0, 94.0, 1.0, 94.0, 8.0, 15.0, 94.0].iter().enumerate() {
                assert!(sample(c, top + k as i64 * h, *pct, None).await?.kept);
            }
            let now = top + 10 * h;
            assert_eq!(super::week_pace(c, now).await?.unwrap().used, 94.0, "not to be told apart yet");
            sample(c, now, 35.0, Some(now)).await?;
            assert_eq!(super::resets(c, reset).await?, vec![Reset { at: top + 5 * h, used: 94.0 }]);
            let p = super::week_pace(c, now).await?.unwrap();
            assert_eq!((p.used, p.since), (35.0, top + 5 * h));
            assert_eq!(p.used_at(top + 8 * h), 15.0, "the idle 94%s after it are gone");
            assert_eq!(p.used_at(top + 5 * h - 1).round(), 94.0);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[test]
    fn a_rate_near_zero_never_runs_out() {
        let now = 1_764_000_000_000_i64;
        let p = Pace {
            start: now - DAY,
            reset: now + DAY,
            now,
            since: now - DAY,
            used: 40.0,
            gone: 100.0 / 7.0,
            day_rate: Some(1e-12),
            week_rate: Some(1e-12),
            full_day: true,
            points: vec![(now - DAY, 0.0), (now, 40.0)],
        };
        assert_eq!(p.runs_out(1e-12), None);
        assert_eq!(p.runs_out(f64::MIN_POSITIVE), None);
        assert_eq!(p.runs_out(f64::NAN), None);
        assert_eq!(p.runs_out(120.0), Some(now + DAY / 2));
    }

    #[tokio::test]
    async fn samples_come_at_most_once_a_minute_and_nonsense_is_dropped() {
        let db = Db::open_memory();
        db.run(async |c| {
            let l: Limits = serde_json::from_str(
                r#"{"five_hour":{"used_percentage":42,"resets_at":1763419800},"seven_day":{"used_percentage":71.5,"resets_at":1763420400}}"#,
            )?;
            let first = super::store(c, &l, 1_000_000, None, None, "viber").await?;
            assert!(first.kept);
            assert_eq!(first.crossed, vec![], "71% isn't past 80%");
            assert!(!super::store(c, &l, 1_030_000, None, None, "viber").await?.kept, "within the minute");
            let odd = Limits { five_hour: Some(Window { used_percentage: -3.0, resets_at: 1763419800 }), seven_day: None };
            assert!(!super::store(c, &odd, 1_200_000, None, None, "viber").await?.kept);
            assert!(super::store(c, &l, 1_100_000, None, None, "viber").await?.kept);
            let s = super::latest(c).await?.unwrap();
            assert_eq!((s.at, s.five_pct, s.five_reset, s.week_pct), (1_100_000, Some(42.0), Some(1_763_419_800_000), Some(71.5)));
            assert_eq!(super::between(c, 0, 2_000_000).await?.len(), 2);
            // Windows that are over, newest first, with their peak.
            let w = |pct: f64, reset: i64| Limits { five_hour: Some(Window { used_percentage: pct, resets_at: reset }), seven_day: None };
            let (r1, r2) = (1_763_400_000_i64, 1_763_418_000_i64);
            for (k, (pct, reset)) in [(30.0, r1), (96.0, r1), (40.0, r2), (100.0, r2), (5.0, r2 + 18_000)].iter().enumerate() {
                let s = super::store(c, &w(*pct, *reset), 2_000_000 + k as i64 * 60_000, None, None, "").await?;
                assert!(s.kept);
                // 96% crosses in the first window, 100% in the second; never twice in one.
                assert_eq!(!s.crossed.is_empty(), k == 1 || k == 3, "{k}: {s:?}");
            }
            let p = super::past(c, true, r2 * 1000 + 1, 10).await?;
            assert_eq!(p.len(), 2, "the one still running isn't over");
            assert_eq!((p[0].end, p[0].peak, p[0].start), (r2 * 1000, 100.0, r2 * 1000 - FIVE_HOURS));
            assert!(p[0].limit_at.is_some() && p[1].limit_at.is_none());
            assert_eq!(median(vec![3.0, 1.0, 2.0, 10.0]), Some(2.5));
            Ok(())
        }).await
        .unwrap();
    }
}
