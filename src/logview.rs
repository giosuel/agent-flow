//! Reading the activity log: a small query language, facet counts, a timeline, pages of entries,
//! and the archive of old reads.
//!
//! The owner, 2026-11-11: reads are kept 90 days, "and then compressed archive, don't delete
//! anything ever completely". Changes, messages and everything else stay in the database for
//! good; reads older than 90 days move to one zstd-compressed JSON-lines file per month, which a
//! search reaches when its time range does.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use crate::q;
use crate::sql::Conn;
use anyhow::Context;
use serde::{Deserialize, Serialize};

pub const READS_KEPT_DAYS: i64 = 90;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LogRow {
    pub seq: i64,
    pub at: i64,
    pub actor_kind: String,
    pub actor: String,
    pub project: Option<String>,
    pub via: String,
    pub action: String,
    pub summary: String,
    pub target: Option<String>,
    pub status: Option<i64>,
    pub duration_ms: Option<i64>,
    pub ip: Option<String>,
    pub detail: Option<String>,
    pub severity: String,
}

const COLUMNS: &str =
    "seq, at, actor_kind, actor, project, via, action, summary, target, status, duration_ms, ip, detail, severity";

fn from_row(r: &crate::sql::Row) -> anyhow::Result<LogRow> {
    Ok(LogRow {
        seq: r.get(0)?,
        at: r.get(1)?,
        actor_kind: r.get(2)?,
        actor: r.get(3)?,
        project: r.get(4)?,
        via: r.get(5)?,
        action: r.get(6)?,
        summary: r.get(7)?,
        target: r.get(8)?,
        status: r.get(9)?,
        duration_ms: r.get(10)?,
        ip: r.get(11)?,
        detail: r.get(12)?,
        severity: r.get(13)?,
    })
}

/// Fields a query can name, and their columns.
const FIELDS: &[(&str, &str)] = &[
    ("severity", "severity"),
    ("project", "project"),
    ("actor", "actor"),
    ("kind", "actor_kind"),
    ("action", "action"),
    ("via", "via"),
    ("target", "target"),
    ("ip", "ip"),
    ("cat", "cat"),
];

/// The categories the Log is filtered by first (the owner, 2026-11-17: "not just by actor but
/// also by category, so like, API itself, builder stuff, agent conversations"): (key, label).
pub const CATEGORIES: &[(&str, &str)] = &[
    ("agents", "Agents"),
    ("api", "API"),
    ("builds", "Builds & jobs"),
    ("conversations", "Conversations"),
    // Agents' calls to services AgentFlow holds the keys of (D-339).
    ("external", "External APIs"),
    // Every person's page actions, not only the viewer's: the key stays "you" for saved filters.
    ("you", "People"),
    ("system", "System"),
];

/// An entry's category, from where it came in: SQL for the database, [`category`] for archives.
const CATEGORY_SQL: &str = "CASE WHEN via = 'mcp' THEN 'agents' WHEN via IN ('api', 'cli') THEN 'api' \
    WHEN via = 'build' THEN 'builds' WHEN via = 'session' THEN 'conversations' \
    WHEN via = 'external' THEN 'external' \
    WHEN via IN ('page', 'button') OR actor_kind = 'owner' THEN 'you' ELSE 'system' END";

pub fn category(via: &str, actor_kind: &str) -> &'static str {
    match via {
        "mcp" => "agents",
        "api" | "cli" => "api",
        "build" => "builds",
        "session" => "conversations",
        "external" => "external",
        "page" | "button" => "you",
        _ if actor_kind == "owner" => "you",
        _ => "system",
    }
}

/// A parsed query: `severity:warn project:vinculum -action:read merge failed`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Filter {
    /// (column, value, negated)
    pub fields: Vec<(String, String, bool)>,
    /// Words that must all appear in the summary, actor or target.
    pub words: Vec<String>,
    pub from: Option<i64>,
    pub to: Option<i64>,
}

/// A query's tokens: split at whitespace, except inside double quotes, so `actor:"build servers"`
/// (as the page writes a value with a space) is one.
pub fn tokens(q: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut quoted) = (None, false);
    for (i, ch) in q.char_indices() {
        if ch == '"' {
            quoted = !quoted;
        }
        if ch.is_whitespace() && !quoted {
            if let Some(s) = start.take() {
                out.push(&q[s..i]);
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start {
        out.push(&q[s..]);
    }
    out
}

impl Filter {
    pub fn parse(q: &str) -> Filter {
        let mut f = Filter::default();
        for token in tokens(q) {
            let (neg, t) = match token.strip_prefix('-') {
                Some(rest) if rest.contains(':') => (true, rest),
                _ => (false, token),
            };
            match t.split_once(':') {
                Some((k, v)) if !v.is_empty() && FIELDS.iter().any(|(name, _)| name.eq_ignore_ascii_case(k)) => {
                    let col =
                        FIELDS.iter().find(|(name, _)| name.eq_ignore_ascii_case(k)).map(|(_, c)| *c).unwrap_or("");
                    let v = v.trim_matches('"').to_owned();
                    // "warning" and "warn" mean the same.
                    let v = if col == "severity" && v.eq_ignore_ascii_case("warning") { "warn".into() } else { v };
                    f.fields.push((col.to_owned(), v.to_lowercase(), neg));
                }
                // A quoted phrase is searched as it stands.
                _ => {
                    let w = token.trim_matches('"');
                    if !w.is_empty() {
                        f.words.push(w.to_lowercase());
                    }
                }
            }
        }
        f
    }

    fn sql(&self) -> (String, Vec<crate::sql::Arg>) {
        use crate::sql::Arg as V;
        let mut sql = String::from(" WHERE 1 = 1");
        let mut args: Vec<V> = Vec::new();
        for (col, v, neg) in &self.fields {
            args.push(V::Text(v.clone()));
            // Columns come from FIELDS only, never from the query text.
            let expr = if col == "cat" { format!("({CATEGORY_SQL})") } else { format!("lower(coalesce({col}, ''))") };
            sql.push_str(&format!(" AND {expr} {} ?{}", if *neg { "!=" } else { "=" }, args.len()));
        }
        for w in &self.words {
            // The escape character first, or `C:\Users` would lose its backslash (R1 04-10).
            let w = w.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            args.push(V::Text(format!("%{w}%")));
            let n = args.len();
            sql.push_str(&format!(
                " AND (lower(summary) LIKE ?{n} ESCAPE '\\' OR lower(actor) LIKE ?{n} ESCAPE '\\' OR lower(coalesce(target, '')) LIKE ?{n} ESCAPE '\\')"
            ));
        }
        if let Some(from) = self.from {
            args.push(V::Int(from));
            sql.push_str(&format!(" AND at >= ?{}", args.len()));
        }
        if let Some(to) = self.to {
            args.push(V::Int(to));
            sql.push_str(&format!(" AND at < ?{}", args.len()));
        }
        (sql, args)
    }

    /// The same test in Rust, for archived rows.
    pub fn matches(&self, r: &LogRow) -> bool {
        let value = |col: &str| -> String {
            match col {
                "severity" => r.severity.clone(),
                "project" => r.project.clone().unwrap_or_default(),
                "actor" => r.actor.clone(),
                "actor_kind" => r.actor_kind.clone(),
                "action" => r.action.clone(),
                "via" => r.via.clone(),
                "target" => r.target.clone().unwrap_or_default(),
                "ip" => r.ip.clone().unwrap_or_default(),
                "cat" => category(&r.via, &r.actor_kind).to_owned(),
                _ => String::new(),
            }
            .to_lowercase()
        };
        self.fields.iter().all(|(c, v, neg)| (value(c) == *v) != *neg)
            && self.words.iter().all(|w| {
                r.summary.to_lowercase().contains(w)
                    || r.actor.to_lowercase().contains(w)
                    || r.target.as_deref().unwrap_or("").to_lowercase().contains(w)
            })
            && self.from.is_none_or(|f| r.at >= f)
            && self.to.is_none_or(|t| r.at < t)
    }
}

/// A page of entries, newest first, older than `before` (a seq) when given.
/// The last calls to an external API, newest first.
pub async fn last_external(conn: &mut Conn, api: &str, limit: i64) -> anyhow::Result<Vec<LogRow>> {
    let sql = format!("SELECT {COLUMNS} FROM log WHERE target = ?1 AND via = 'external' ORDER BY seq DESC LIMIT ?2");
    q!(sql, api, limit).rows(conn).await?.iter().map(from_row).collect()
}

pub async fn page(conn: &mut Conn, f: &Filter, before: Option<i64>, limit: i64) -> anyhow::Result<Vec<LogRow>> {
    let (mut sql, mut args) = f.sql();
    if let Some(b) = before {
        args.push(crate::sql::Arg::Int(b));
        sql.push_str(&format!(" AND seq < ?{}", args.len()));
    }
    let rows = q!(format!("SELECT {COLUMNS} FROM log{sql} ORDER BY seq DESC LIMIT {}", limit.clamp(1, 500)))
        .bind_all(args)
        .rows(conn)
        .await
        .map(|v| v.into_iter().map(|r| from_row(&r)))?;
    rows.collect::<Result<_, _>>()
}

/// Entries after `after` (a seq), oldest first: the live stream.
pub async fn newer(conn: &mut Conn, f: &Filter, after: i64) -> anyhow::Result<Vec<LogRow>> {
    let (mut sql, mut args) = f.sql();
    args.push(crate::sql::Arg::Int(after));
    sql.push_str(&format!(" AND seq > ?{}", args.len()));
    let rows = q!(format!("SELECT {COLUMNS} FROM log{sql} ORDER BY seq LIMIT 200"))
        .bind_all(args)
        .rows(conn)
        .await
        .map(|v| v.into_iter().map(|r| from_row(&r)))?;
    rows.collect::<Result<_, _>>()
}

pub async fn latest_seq(conn: &mut Conn) -> anyhow::Result<i64> {
    q!("SELECT coalesce(max(seq), 0) FROM log").one(conn).await
}

/// How many matching entries each category has, the category itself left out of the filter (the
/// tabs).
pub async fn category_counts(conn: &mut Conn, f: &Filter) -> anyhow::Result<Vec<(String, i64)>> {
    let mut f = f.clone();
    f.fields.retain(|(c, _, _)| c != "cat");
    let (sql, args) = f.sql();
    let rows = q!(format!("SELECT {CATEGORY_SQL} AS c, count(*) FROM log{sql} GROUP BY c"))
        .bind_all(args)
        .rows(conn)
        .await
        .map(|v| {
            v.into_iter().map(|r| -> anyhow::Result<_> {
                let r = &r;
                Ok((r.get(0)?, r.get(1)?))
            })
        })?;
    rows.collect::<Result<_, _>>()
}

/// How many matching entries have each value of `column` (the sidebar).
pub async fn facet(conn: &mut Conn, f: &Filter, column: &str) -> anyhow::Result<Vec<(String, i64)>> {
    let col = FIELDS.iter().find(|(_, c)| *c == column).map(|(_, c)| *c).context("unknown field")?;
    let (sql, args) = f.sql();
    let rows = q!(format!("SELECT coalesce({col}, ''), count(*) FROM log{sql} GROUP BY 1 ORDER BY 2 DESC LIMIT 12"))
        .bind_all(args)
        .rows(conn)
        .await
        .map(|v| {
            v.into_iter().map(|r| -> anyhow::Result<_> {
                let r = &r;
                Ok((r.get(0)?, r.get(1)?))
            })
        })?;
    rows.collect::<Result<_, _>>()
}

/// Counts in `buckets` equal slices of [from, to) (the timeline).
pub async fn histogram(conn: &mut Conn, f: &Filter, from: i64, to: i64, buckets: i64) -> anyhow::Result<Vec<i64>> {
    let width = ((to - from) / buckets).max(1);
    let mut f = f.clone();
    f.from = Some(from);
    f.to = Some(to);
    let (sql, mut args) = f.sql();
    args.push(crate::sql::Arg::Int(from));
    args.push(crate::sql::Arg::Int(width));
    let n = args.len();
    let mut out = vec![0; buckets as usize];
    let bucket = crate::sql::Dialect::of(conn).idiv(&format!("at - ?{}", n - 1), &format!("?{n}"));
    let rows =
        q!(format!("SELECT {bucket}, count(*) FROM log{sql} GROUP BY 1")).bind_all(args).rows(conn).await.map(|v| {
            v.into_iter().map(|r| -> anyhow::Result<_> {
                let r = &r;
                Ok((r.get::<i64>(0)?, r.get::<i64>(1)?))
            })
        })?;
    for row in rows {
        let (i, c) = row?;
        // The width is rounded down, so the range's last moments fall one past the end; they
        // belong to the last bucket (the query already stops at `to`).
        if let Some(slot) = out.get_mut((i.max(0) as usize).min(buckets as usize - 1)) {
            *slot += c;
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// The archive

pub fn archive_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("log-archive")
}

fn archive_file(data_dir: &Path, month: &str) -> PathBuf {
    archive_dir(data_dir).join(format!("{month}-reads.jsonl.zst"))
}

/// Beside each month's file, how many reads it holds and the lowest seq among them: the page's
/// footer shows the count on every view, and paging back skips the months whose reads are all
/// newer than the page (04-7); both would otherwise mean decompressing the whole month.
fn count_file(data_dir: &Path, month: &str) -> PathBuf {
    archive_dir(data_dir).join(format!("{month}-reads.count"))
}

/// The archive's months, newest first.
fn months(data_dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(archive_dir(data_dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_string_lossy().strip_suffix("-reads.jsonl.zst").map(str::to_owned))
        .collect();
    out.sort();
    out.reverse();
    out
}

/// A month's count file: "reads lowest-seq", or only "reads" when written before the seq was kept
/// (or for a month without reads).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Tally {
    reads: u64,
    first: Option<i64>,
}

fn stored_count(data_dir: &Path, month: &str) -> Option<Tally> {
    let text = std::fs::read_to_string(count_file(data_dir, month)).ok()?;
    let mut parts = text.split_whitespace();
    let reads = parts.next()?.parse().ok()?;
    Some(Tally { reads, first: parts.next().and_then(|v| v.parse().ok()) })
}

fn store_count(data_dir: &Path, month: &str, t: Tally) {
    let path = count_file(data_dir, month);
    let tmp = path.with_extension("count.tmp");
    let text = match t.first {
        Some(first) => format!("{} {first}", t.reads),
        None => t.reads.to_string(),
    };
    if std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &path)).is_err() {
        // A stale count is worse than none: without one, the month is counted again.
        let _ = std::fs::remove_file(&path);
    }
}

/// The lines of an archive file and their lowest seq, without parsing them: each line starts
/// with its seq, as `append_frame` writes it. No seq when a line has none to read.
fn count_lines(path: &Path) -> Tally {
    let mut t = Tally { reads: 0, first: None };
    let Ok(file) = std::fs::File::open(path) else { return t };
    let Ok(dec) = zstd::Decoder::new(file) else { return t };
    let mut reader = std::io::BufReader::new(dec);
    let (mut buf, mut unknown) = (Vec::new(), false);
    while reader.read_until(b'\n', &mut buf).is_ok_and(|len| len > 0) {
        t.reads += 1;
        let seq = buf.strip_prefix(b"{\"seq\":").and_then(|rest| {
            let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
            std::str::from_utf8(&rest[..digits]).ok()?.parse::<i64>().ok()
        });
        match seq {
            Some(seq) => t.first = Some(t.first.map_or(seq, |f| f.min(seq))),
            None => unknown = true,
        }
        buf.clear();
    }
    if unknown {
        t.first = None;
    }
    t
}

fn month_count(data_dir: &Path, month: &str) -> Tally {
    stored_count(data_dir, month).unwrap_or_else(|| count_lines(&archive_file(data_dir, month)))
}

/// `2026-08` for a time.
fn month_of(ms: i64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp_nanos(ms as i128 * 1_000_000)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!("{:04}-{:02}", t.year(), t.month() as u8)
}

/// Moves reads older than 90 days into the month's archive file, then removes them from the
/// database. Each run appends one zstd frame; readers handle any number of frames. Returns how
/// many rows moved.
pub async fn archive_old_reads(conn: &mut Conn, data_dir: &Path, now: i64) -> anyhow::Result<usize> {
    // Months archived before their counts (or their lowest seq) were kept get them, once.
    for month in months(data_dir) {
        if stored_count(data_dir, &month).is_none_or(|t| t.reads > 0 && t.first.is_none()) {
            store_count(data_dir, &month, count_lines(&archive_file(data_dir, &month)));
        }
    }
    let cutoff = now - READS_KEPT_DAYS * 86_400_000;
    let rows: Vec<LogRow> = {
        let rows =
            q!(format!("SELECT {COLUMNS} FROM log WHERE action = 'read' AND at < ?1 ORDER BY seq LIMIT 50000"), cutoff)
                .rows(conn)
                .await
                .map(|v| v.into_iter().map(|r| from_row(&r)))?;
        rows.collect::<Result<_, _>>()?
    };
    if rows.is_empty() {
        return Ok(0);
    }
    let dir = archive_dir(data_dir);
    std::fs::create_dir_all(&dir)?;
    let mut by_month: std::collections::BTreeMap<String, Vec<&LogRow>> = Default::default();
    for r in &rows {
        by_month.entry(month_of(r.at)).or_default().push(r);
    }
    for (month, list) in &by_month {
        let path = archive_file(data_dir, month);
        let had = month_count(data_dir, month);
        // No count while the month grows: if this stops halfway, the month is counted again
        // rather than keeping a count these rows aren't in (T-191).
        let _ = std::fs::remove_file(count_file(data_dir, month));
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
        let len = file.metadata()?.len();
        if let Err(e) = append_frame(file, list) {
            // A frame cut short (a full disk) would hide every frame after it from readers: cut
            // it off, and the rows, still in the database, go in whole next time (07-9).
            if std::fs::OpenOptions::new().write(true).open(&path).and_then(|f| f.set_len(len)).is_ok() {
                store_count(data_dir, month, had);
            }
            return Err(e);
        }
        // The lowest seq stays unknown when the month's earlier reads had none.
        let lowest = list.iter().map(|r| r.seq).min();
        let first = match (had.reads, had.first) {
            (0, _) => lowest,
            (_, Some(f)) => Some(lowest.map_or(f, |l| l.min(f))),
            (_, None) => None,
        };
        store_count(data_dir, month, Tally { reads: had.reads + list.len() as u64, first });
    }
    let mut tx = crate::sql::tx(conn).await?;
    let last = rows.last().map(|r| r.seq).unwrap_or(0);
    q!("DELETE FROM log WHERE action = 'read' AND at < ?1 AND seq <= ?2", cutoff, last).exec(&mut tx).await?;
    tx.commit().await?;
    Ok(rows.len())
}

/// Appends the rows to a month's file as one zstd frame, on disk before it returns.
fn append_frame(file: std::fs::File, rows: &[&LogRow]) -> anyhow::Result<()> {
    let mut enc = zstd::Encoder::new(file, 9)?;
    for r in rows {
        serde_json::to_writer(&mut enc, r)?;
        enc.write_all(b"\n")?;
    }
    let file = enc.finish()?;
    // On disk before the rows leave the database.
    file.sync_all()?;
    Ok(())
}

/// The archive's months, newest first, with how many reads each holds (for the page's footer).
pub fn archive_months(data_dir: &Path) -> Vec<(String, u64)> {
    months(data_dir)
        .into_iter()
        .map(|m| {
            let n = month_count(data_dir, &m).reads;
            (m, n)
        })
        .collect()
}

/// Matching rows from one archive file, older than `before` (a seq) when given, newest first, at
/// most `limit`.
pub fn read_archive(path: &Path, f: &Filter, before: Option<i64>, limit: usize) -> anyhow::Result<Vec<LogRow>> {
    let file = std::fs::File::open(path)?;
    let reader = std::io::BufReader::new(zstd::Decoder::new(file)?);
    let newest = |out: &mut Vec<LogRow>| {
        out.sort_by_key(|r| std::cmp::Reverse(r.seq));
        out.truncate(limit);
    };
    let mut out = Vec::new();
    for line in reader.lines() {
        let line = line?;
        if let Ok(r) = serde_json::from_str::<LogRow>(&line)
            && before.is_none_or(|b| r.seq < b)
            && f.matches(&r)
        {
            out.push(r);
            // Only the newest `limit` are kept as it goes, so a month never sits in memory whole.
            if out.len() >= limit.saturating_mul(2).max(1024) {
                newest(&mut out);
            }
        }
    }
    newest(&mut out);
    Ok(out)
}

/// Archived rows matching the filter, for months the time range reaches, newest first.
pub fn search_archive(data_dir: &Path, f: &Filter, before: Option<i64>, limit: usize) -> anyhow::Result<Vec<LogRow>> {
    let mut out = Vec::new();
    for month in months(data_dir) {
        // Skip months entirely outside the range.
        let starts =
            time::Date::parse(&format!("{month}-01"), time::macros::format_description!("[year]-[month]-[day]"))
                .map(|d| d.midnight().assume_utc().unix_timestamp() * 1000)
                .unwrap_or(0);
        if f.to.is_some_and(|to| starts >= to) || f.from.is_some_and(|from| starts + 32 * 86_400_000 < from) {
            continue;
        }
        // Paging back: a month whose reads all come after the page has none of the next (04-7).
        if let Some(b) = before
            && stored_count(data_dir, &month).and_then(|t| t.first).is_some_and(|first| first >= b)
        {
            continue;
        }
        out.extend(read_archive(&archive_file(data_dir, &month), f, before, limit)?);
        if out.len() >= limit {
            break;
        }
    }
    out.sort_by_key(|r| std::cmp::Reverse(r.seq));
    out.truncate(limit);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::write_conn;
    use crate::activity::{Action, Entry, Via};
    use crate::auth::Actor;
    use crate::db::Db;

    #[test]
    fn queries_parse() {
        let f = Filter::parse("severity:warning -action:read Project:vinculum merge failed");
        assert_eq!(
            f.fields,
            vec![
                ("severity".into(), "warn".into(), false),
                ("action".into(), "read".into(), true),
                ("project".into(), "vinculum".into(), false)
            ]
        );
        assert_eq!(f.words, vec!["merge", "failed"]);
        // Unknown fields are words, so nothing reaches SQL as a column.
        let f = Filter::parse("seq:1;drop");
        assert!(f.fields.is_empty() && f.words == vec!["seq:1;drop"]);
    }

    #[tokio::test]
    async fn a_backslash_is_searched_as_itself() {
        let db = Db::open_memory();
        db.run(async |c| {
            let owner = Actor::Owner {
                session_id: 1,
                method: "passkey".into(),
                person: 1,
                admin: true,
                ready: true,
                name: "giosuel".into(),
            };
            let (path, plain) = (r"copied C:\Users\x", "copied C:Users");
            write_conn(c, &Entry::new(&owner, Via::Page, Action::Write, path)).await?;
            write_conn(c, &Entry::new(&owner, Via::Page, Action::Write, plain)).await?;
            for (q, found) in
                [(r"c:\users", vec![path]), (r"users\", vec![path]), ("c:users", vec![plain]), ("100%", vec![])]
            {
                let f = Filter::parse(q);
                let rows = super::page(c, &f, None, 10).await?;
                assert_eq!(rows.iter().map(|r| r.summary.as_str()).collect::<Vec<_>>(), found, "{q}");
                // The archive's test agrees.
                let all = super::page(c, &Filter::default(), None, 10).await?;
                let archived: Vec<&str> = all.iter().filter(|r| f.matches(r)).map(|r| r.summary.as_str()).collect();
                assert_eq!(archived, found, "{q} in the archive");
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pages_facets_and_the_archive() {
        let db = Db::open_memory();
        let dir = tempfile::tempdir().unwrap();
        db.run(async |c| {
            let owner = Actor::Owner {
                session_id: 1,
                method: "passkey".into(),
                person: 1,
                admin: true,
                ready: true,
                name: "giosuel".into(),
            };
            for i in 0..30 {
                let e = Entry::new(
                    &owner,
                    Via::Page,
                    if i % 3 == 0 { Action::Write } else { Action::Read },
                    format!("GET /p/{i}"),
                );
                write_conn(c, &e).await?;
            }
            let f = Filter::parse("-action:read");
            assert_eq!(super::page(c, &f, None, 100).await?.len(), 10);
            let facets = super::facet(c, &Filter::default(), "action").await?;
            assert_eq!(facets[0], ("read".into(), 20));
            let first = super::page(c, &Filter::default(), None, 5).await?;
            let older = super::page(c, &Filter::default(), Some(first.last().unwrap().seq), 5).await?;
            assert!(older[0].seq < first[4].seq);
            let now = crate::util::now_ms();
            let h = super::histogram(c, &Filter::default(), now - 3_600_000, now + 1, 12).await?;
            assert_eq!(h.iter().sum::<i64>(), 30);
            // Entries in the very last moment of the range count too.
            let h = super::histogram(c, &Filter::default(), now - 3_600_000, now + 1, 7).await?;
            assert_eq!(h.iter().sum::<i64>(), 30);

            // Pretend the reads are old: they move to the archive, nothing else does, and a
            // search still finds them.
            q!("UPDATE log SET at = at - 8640000000 WHERE action = 'read'").exec(c).await?;
            let moved = super::archive_old_reads(c, dir.path(), now).await?;
            assert_eq!(moved, 20);
            assert_eq!(super::page(c, &Filter::default(), None, 100).await?.len(), 10, "writes stay");
            assert_eq!(super::archive_old_reads(c, dir.path(), now).await?, 0);
            let found = search_archive(dir.path(), &Filter::parse("/p/4"), None, 50)?;
            assert_eq!(found.len(), 1);
            assert_eq!(archive_months(dir.path()).iter().map(|(_, n)| n).sum::<u64>(), 20);
            // A second run appends another frame; both are read.
            write_conn(c, &Entry::new(&owner, Via::Page, Action::Read, "GET /late")).await?;
            q!("UPDATE log SET at = at - 8640000000 WHERE summary = 'GET /late'").exec(c).await?;
            super::archive_old_reads(c, dir.path(), now).await?;
            assert_eq!(search_archive(dir.path(), &Filter::default(), None, 100)?.len(), 21);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn paging_back_skips_the_archive_months_after_the_page() {
        let db = Db::open_memory();
        let dir = tempfile::tempdir().unwrap();
        let now = crate::util::now_ms();
        db.run(async |c| {
            let owner = Actor::Owner {
                session_id: 1,
                method: "passkey".into(),
                person: 1,
                admin: true,
                ready: true,
                name: "giosuel".into(),
            };
            // Three reads in each of three months, oldest first.
            for (days, summary) in [(200, "GET /a"), (160, "GET /b"), (120, "GET /c")] {
                for _ in 0..3 {
                    write_conn(c, &Entry::new(&owner, Via::Page, Action::Read, summary)).await?;
                }
                q!("UPDATE log SET at = ?1 WHERE summary = ?2", now - days * 86_400_000, summary).exec(c).await?;
            }
            assert_eq!(super::archive_old_reads(c, dir.path(), now).await?, 9);
            Ok(())
        })
        .await
        .unwrap();
        let months = archive_months(dir.path());
        assert_eq!(months.iter().map(|(_, n)| *n).collect::<Vec<_>>(), vec![3, 3, 3]);
        // Counts written before the lowest seq was kept get it at the next run.
        for (m, n) in &months {
            std::fs::write(count_file(dir.path(), m), n.to_string()).unwrap();
        }
        db.run(async |c| super::archive_old_reads(c, dir.path(), now).await).await.unwrap();
        let first =
            stored_count(dir.path(), &months[1].0).and_then(|t| t.first).expect("the middle month's lowest seq");
        // A page older than the middle month's first read: the two newer months can't hold any of
        // it, so they aren't opened (unreadable here, they would fail the search).
        for (m, _) in &months[..2] {
            std::fs::write(archive_file(dir.path(), m), b"not zstd").unwrap();
        }
        let rows = search_archive(dir.path(), &Filter::default(), Some(first), 100).unwrap();
        assert_eq!(rows.iter().map(|r| r.summary.as_str()).collect::<Vec<_>>(), vec!["GET /a"; 3]);
    }

    #[tokio::test]
    async fn the_footer_counts_without_reading_the_archive() {
        let db = Db::open_memory();
        let dir = tempfile::tempdir().unwrap();
        db.run(async |c| {
            let owner = Actor::Owner {
                session_id: 1,
                method: "passkey".into(),
                person: 1,
                admin: true,
                ready: true,
                name: "giosuel".into(),
            };
            for i in 0..5 {
                write_conn(c, &Entry::new(&owner, Via::Page, Action::Read, format!("GET /p/{i}"))).await?;
            }
            q!("UPDATE log SET at = at - 8640000000").exec(c).await?;
            assert_eq!(super::archive_old_reads(c, dir.path(), crate::util::now_ms()).await?, 5);
            Ok(())
        })
        .await
        .unwrap();
        // Every view shows the counts; they come from beside the files, not from decompressing
        // every month.
        for e in std::fs::read_dir(archive_dir(dir.path())).unwrap().flatten() {
            if e.file_name().to_string_lossy().ends_with(".zst") {
                std::fs::write(e.path(), b"").unwrap();
            }
        }
        assert_eq!(archive_months(dir.path()).iter().map(|(_, n)| n).sum::<u64>(), 5);
    }
}
