//! The rusqlite versions of machine's database functions, kept word for word for the code that hasn't
//! moved to sqlx yet (M25.2). They go in T-332, once nothing calls them.
#![allow(unused_imports, dead_code)]

use super::*;

/// Each project's checkout, expanded, with its slug.
pub fn checkout_dirs(c: &rusqlite::Connection) -> anyhow::Result<Vec<(std::path::PathBuf, String)>> {
    Ok(crate::projects::sync::list(c)?
        .into_iter()
        .filter(|p| !p.checkout.trim().is_empty())
        .map(|p| (crate::util::expand_home(p.checkout.trim()), p.slug))
        .collect())
}

pub fn store_totals(c: &rusqlite::Connection, t: &Totals) -> anyhow::Result<()> {
    c.execute(
        "INSERT OR REPLACE INTO machine_totals (at, cpu, mem_gb, disk_free_gb, tmp_free_gb, load1) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![t.at, t.cpu, t.mem_gb, t.disk_free_gb, t.tmp_free_gb, t.load1],
    )?;
    c.execute("DELETE FROM machine_totals WHERE at < ?1", [t.at - KEEP_MS])?;
    Ok(())
}

/// The machine's minutes since `from`, oldest first.
pub fn totals_since(c: &rusqlite::Connection, from: i64) -> anyhow::Result<Vec<Totals>> {
    let mut stmt = c.prepare(
        "SELECT at, cpu, mem_gb, disk_free_gb, tmp_free_gb, load1 FROM machine_totals WHERE at >= ?1 ORDER BY at",
    )?;
    let rows = stmt.query_map([from], |r| {
        Ok(Totals {
            at: r.get(0)?,
            cpu: r.get(1)?,
            mem_gb: r.get(2)?,
            disk_free_gb: r.get(3)?,
            tmp_free_gb: r.get(4)?,
            load1: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn store(c: &rusqlite::Connection, at: i64, shares: &[(String, Share)]) -> anyhow::Result<()> {
    for (g, s) in shares {
        c.execute(
            "INSERT INTO machine_samples (at, grp, cores, mem_kb, top) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![at, g, s.cores, s.mem_kb as i64, s.top],
        )?;
    }
    c.execute("DELETE FROM machine_samples WHERE at < ?1", [at - KEEP_MS])?;
    Ok(())
}

/// Average cores and memory per (bucket, group) from `from`, buckets of `step` ms. A group has
/// rows only in minutes it had processes, so the average is over every sample of the bucket:
/// an agent busy for one minute of fifteen counts a fifteenth.
pub fn history(c: &rusqlite::Connection, from: i64, step: i64) -> anyhow::Result<Vec<(i64, String, f64, f64)>> {
    let mut stmt = c.prepare(
        "WITH s AS (SELECT (at - ?1) / ?2 AS b, at, grp, cores, mem_kb FROM machine_samples WHERE at >= ?1),
              n AS (SELECT b, count(DISTINCT at) AS k FROM s GROUP BY b)
         SELECT s.b, s.grp, sum(s.cores) / n.k, sum(s.mem_kb) * 1.0 / n.k FROM s JOIN n USING (b)
         GROUP BY s.b, s.grp ORDER BY s.b",
    )?;
    let rows = stmt.query_map(rusqlite::params![from, step], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Per group since `from`.
pub fn group_summary(c: &rusqlite::Connection, from: i64) -> anyhow::Result<Vec<GroupDay>> {
    let mut stmt = c.prepare(
        "SELECT grp, sum(cores) / 60.0, max(mem_kb),
                (SELECT cores FROM machine_samples s2 WHERE s2.grp = s.grp ORDER BY at DESC LIMIT 1),
                (SELECT top FROM machine_samples s2 WHERE s2.grp = s.grp ORDER BY at DESC LIMIT 1)
         FROM machine_samples s WHERE at >= ?1 GROUP BY grp",
    )?;
    let rows = stmt.query_map([from], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}
