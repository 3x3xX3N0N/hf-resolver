//! Popularity over time: one row per repo per day, plus per-author / per-architecture daily totals
//! and a precomputed "gainers" table.
//!
//! `history.db` is separate from the catalogue (it grows by ~210k rows a day, the catalogue doesn't)
//! and attaches the catalogue as `cat` for authors, architectures and creation dates.
//!
//! Writers:
//! - `record_day` (src 0, ours): after every nightly sweep, from the catalogue's live columns.
//! - `backfill/hubstats_backfill.py` (src 1): past days from cfahlgren1/hub-stats snapshots. It never
//!   overwrites a day we recorded ourselves.
//!
//! Days are integers: days since 1970-01-01 (UTC). Rows where every number is zero are not stored;
//! `hday` lists the days that have a snapshot, so "covered day, no row" means zero.
//!
//! `point` and `agg` are clustered by DAY first: every snapshot touches nearly every repo, so a
//! repo-first key made each snapshot rewrite every page of the table (quadratic backfill). Day-first,
//! a snapshot is one contiguous block; per-repo reads walk `hday` and seek (day, rid) per day.
use crate::store::Store;
use anyhow::Context;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

pub const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS hrepo (
  rid   INTEGER PRIMARY KEY,
  id_lc TEXT NOT NULL UNIQUE,
  id    TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS point (
  day    INTEGER NOT NULL,
  rid    INTEGER NOT NULL,
  dl30   INTEGER NOT NULL,          -- Hub downloads: rolling 30 days
  dl_all INTEGER,                   -- Hub downloadsAllTime (hub-stats has it from 2025-02-27)
  dl_day INTEGER,                   -- (dl_all - previous dl_all) / days between, never negative
  likes  INTEGER NOT NULL,
  trend  REAL,                      -- Hub trendingScore (hub-stats has it from 2024-09-30)
  src    INTEGER NOT NULL,          -- 0 ours, 1 cfahlgren1/hub-stats
  PRIMARY KEY (day, rid)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS hday (
  day   INTEGER PRIMARY KEY,
  src   INTEGER NOT NULL,
  ref   TEXT,                       -- hub-stats commit, or NULL for ours
  repos INTEGER NOT NULL,           -- GGUF repos that existed that day (zeros included)
  at    TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS agg (
  day    INTEGER NOT NULL,
  kind   TEXT NOT NULL,             -- 'author' | 'arch' | 'all'
  key    TEXT NOT NULL,             -- author_lc | arch | '*'
  dl30   INTEGER NOT NULL,
  dl_day INTEGER,
  likes  INTEGER NOT NULL,
  repos  INTEGER NOT NULL,
  PRIMARY KEY (day, kind, key)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS gainer (
  metric  TEXT NOT NULL,            -- 'downloads' | 'likes'
  win     INTEGER NOT NULL,         -- days: 1 | 7 | 30
  rank    INTEGER NOT NULL,
  rid     INTEGER NOT NULL,
  delta   INTEGER NOT NULL,
  base    INTEGER,
  day     INTEGER NOT NULL,
  ref_day INTEGER NOT NULL,
  PRIMARY KEY (metric, win, rank)
) WITHOUT ROWID;
";

pub const WINDOWS: [i64; 3] = [1, 7, 30];
pub const METRICS: [&str; 2] = ["downloads", "likes"];
const GAINERS_KEEP: i64 = 500;

/// Open history.db with the catalogue attached as `cat`.
pub fn open(path: &str, catalogue: &str) -> anyhow::Result<Store> {
    let c = Connection::open(path).with_context(|| format!("open {path}"))?;
    c.busy_timeout(std::time::Duration::from_secs(60))?;
    migrate_day_first(&c)?;
    c.execute_batch(SCHEMA)?;
    c.execute("ATTACH DATABASE ?1 AS cat", [catalogue]).with_context(|| format!("attach {catalogue}"))?;
    Ok(Store::from_conn(c))
}

/// Tables created with the first (repo-first) layout are rebuilt day-first, once, in place.
fn migrate_day_first(c: &Connection) -> anyhow::Result<()> {
    for (table, cols, key) in [
        ("point", "day, rid, dl30, dl_all, dl_day, likes, trend, src", "PRIMARY KEY (day, rid)"),
        ("agg", "day, kind, key, dl30, dl_day, likes, repos", "PRIMARY KEY (day, kind, key)"),
    ] {
        let sql: Option<String> =
            c.query_row("SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?1", [table], |r| r.get(0)).optional()?;
        let Some(sql) = sql else { continue };
        if sql.contains(key) {
            continue;
        }
        let t0 = std::time::Instant::now();
        let ddl = SCHEMA
            .split(';')
            .find(|stmt| stmt.contains(&format!("CREATE TABLE IF NOT EXISTS {table} (")))
            .context("schema for table")?
            .replace(&format!("CREATE TABLE IF NOT EXISTS {table} ("), &format!("CREATE TABLE {table}_new ("));
        c.execute_batch(&format!(
            "BEGIN IMMEDIATE;
             {ddl};
             INSERT INTO {table}_new ({cols}) SELECT {cols} FROM {table} ORDER BY {order};
             DROP TABLE {table};
             ALTER TABLE {table}_new RENAME TO {table};
             COMMIT;",
            order = if table == "point" { "day, rid" } else { "day, kind, key" }
        ))?;
        crate::log("history_migrated", json!({"table": table, "layout": key, "elapsed_s": t0.elapsed().as_secs()}));
    }
    Ok(())
}

pub fn today(c: &Connection) -> anyhow::Result<i64> {
    Ok(c.query_row("SELECT CAST(julianday(date('now')) - 2440587.5 AS INTEGER)", [], |r| r.get(0))?)
}

/// Write today's (or `day`'s) point for every live repo from the catalogue's live columns, the
/// per-author / per-arch / overall totals, and rebuild the gainers. Re-running a day replaces it.
pub fn record_day(c: &mut Connection, day: Option<i64>) -> anyhow::Result<Value> {
    let d = match day {
        Some(d) => d,
        None => today(c)?,
    };
    let tx = c.transaction()?;
    tx.execute("INSERT OR IGNORE INTO hrepo(id_lc, id) SELECT id_lc, id FROM cat.repo WHERE deleted_at IS NULL", [])?;
    // daily downloads against the previous covered day (a repo with no row then had no downloads yet)
    let prev: Option<i64> = tx.query_row("SELECT max(day) FROM hday WHERE day < ?1", [d], |r| r.get(0))?;
    let points = tx.execute(
        "INSERT OR REPLACE INTO point (day, rid, dl30, dl_all, dl_day, likes, trend, src)
         SELECT ?1, h.rid, r.downloads_live, r.downloads_all_live,
                CASE WHEN r.downloads_all_live IS NOT NULL AND p.dl_all IS NOT NULL
                     THEN MAX(0, (r.downloads_all_live - p.dl_all) / (?1 - p.day)) END,
                r.likes_live, NULLIF(r.trending_live, 0), 0
           FROM cat.repo r JOIN hrepo h ON h.id_lc = r.id_lc
           LEFT JOIN point p ON p.day = ?2 AND p.rid = h.rid
          WHERE r.deleted_at IS NULL
            AND (r.downloads_live > 0 OR r.likes_live > 0 OR COALESCE(r.downloads_all_live, 0) > 0)",
        params![d, prev.unwrap_or(-1)],
    )?;
    let repos: i64 = tx.query_row("SELECT count(*) FROM cat.repo WHERE deleted_at IS NULL", [], |r| r.get(0))?;
    tx.execute(
        "INSERT OR REPLACE INTO hday (day, src, ref, repos, at) VALUES (?1, 0, NULL, ?2, strftime('%Y-%m-%dT%H:%M:%SZ','now'))",
        params![d, repos],
    )?;
    tx.execute("DELETE FROM agg WHERE day = ?1", [d])?;
    for (kind, key) in [("author", "r.author_lc"), ("arch", "lower(COALESCE(r.arch, 'unknown'))"), ("all", "'*'")] {
        tx.execute(
            &format!(
                "INSERT INTO agg (kind, key, day, dl30, dl_day, likes, repos)
                 SELECT '{kind}', {key}, ?1, COALESCE(sum(p.dl30), 0), sum(p.dl_day), COALESCE(sum(p.likes), 0), count(*)
                   FROM cat.repo r JOIN hrepo h ON h.id_lc = r.id_lc
                   LEFT JOIN point p ON p.day = ?1 AND p.rid = h.rid
                  WHERE r.deleted_at IS NULL
                  GROUP BY {key}"
            ),
            [d],
        )?;
    }
    tx.commit()?;
    let g = rebuild_gainers(c)?;
    Ok(json!({"day": d, "points": points, "repos": repos, "gainers": g}))
}

/// Top movers between the newest covered day and the newest covered day at least `win` days before
/// it. Downloads use downloadsAllTime (real downloads in the window); a repo created inside the
/// window counts from zero. Likes: a missing earlier row means zero likes then.
pub fn rebuild_gainers(c: &mut Connection) -> anyhow::Result<usize> {
    let tx = c.transaction()?;
    tx.execute("DELETE FROM gainer", [])?;
    let Some(d): Option<i64> = tx.query_row("SELECT max(day) FROM hday", [], |r| r.get(0))? else {
        tx.commit()?;
        return Ok(0);
    };
    let mut n = 0;
    for win in WINDOWS {
        let Some(rf): Option<i64> = tx.query_row("SELECT max(day) FROM hday WHERE day <= ?1", [d - win], |r| r.get(0))? else {
            continue;
        };
        for metric in METRICS {
            let (delta, base, cond) = match metric {
                "downloads" => (
                    "a.dl_all - COALESCE(b.dl_all, CASE WHEN r.created_at >= date(?2 * 86400, 'unixepoch') THEN 0 END)",
                    "b.dl_all",
                    "a.dl_all IS NOT NULL",
                ),
                _ => ("a.likes - COALESCE(b.likes, 0)", "b.likes", "1 = 1"),
            };
            n += tx.execute(
                &format!(
                    "INSERT INTO gainer (metric, win, rank, rid, delta, base, day, ref_day)
                     SELECT ?3, ?4, row_number() OVER (ORDER BY delta DESC, rid), rid, delta, base, ?1, ?2 FROM (
                       SELECT a.rid, {delta} AS delta, {base} AS base
                         FROM point a
                         JOIN hrepo h ON h.rid = a.rid
                         LEFT JOIN point b ON b.day = ?2 AND b.rid = a.rid
                         LEFT JOIN cat.repo r ON r.id_lc = h.id_lc
                        WHERE a.day = ?1 AND {cond} AND ({delta}) > 0
                        ORDER BY delta DESC, a.rid LIMIT {GAINERS_KEEP})"
                ),
                params![d, rf, metric, win],
            )?;
        }
    }
    tx.commit()?;
    Ok(n)
}

// ---------------------------------------------------------------- reads

fn date_of(day: i64) -> String {
    // 1970-01-01 + day, proleptic Gregorian (Howard Hinnant's civil_from_days)
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let dd = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{dd:02}")
}

pub fn coverage(c: &Connection) -> anyhow::Result<Value> {
    let (n, first, last, ours, theirs): (i64, Option<i64>, Option<i64>, i64, i64) = c.query_row(
        "SELECT count(*), min(day), max(day), count(*) FILTER (WHERE src = 0), count(*) FILTER (WHERE src = 1) FROM hday",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    Ok(json!({"days": n, "first": first.map(date_of), "last": last.map(date_of), "days_ours": ours, "days_hub_stats": theirs}))
}

/// "YYYY-MM-DD" -> days since 1970-01-01 (inverse of `date_of`; Hinnant's days_from_civil).
pub fn day_of(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let (y, m, d): (i64, i64, i64) = (s[0..4].parse().ok()?, s[5..7].parse().ok()?, s[8..10].parse().ok()?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Every covered day, oldest first, for date pickers and sliders.
pub fn days(c: &Connection) -> anyhow::Result<Value> {
    let mut st = c.prepare_cached("SELECT day, src, repos FROM hday ORDER BY day")?;
    let rows = st
        .query_map([], |r| {
            Ok(json!({"date": date_of(r.get(0)?), "source": if r.get::<_, i64>(1)? == 0 { "ours" } else { "hub-stats" }, "repos": r.get::<_, i64>(2)?}))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"object": "list", "data": rows}))
}

pub const TOP_METRICS: [&str; 5] = ["trending", "downloads_day", "downloads_30d", "likes", "rising"];

pub struct TopQuery {
    pub date: Option<String>,
    pub metric: String,
    pub author: Option<String>,
    pub arch: Option<String>,
    pub q: Option<String>,
    pub limit: i64,
}

fn like_escape(s: &str) -> String {
    s.to_lowercase().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// The ranking as it stood on a past day: every repo's numbers from that day's snapshot. A date
/// without a snapshot snaps to the nearest covered day before it (or the first one).
/// `rising` = downloads gained in the 7 days up to that day (needs downloadsAllTime on both days).
pub fn top_on(c: &Connection, tq: &TopQuery) -> anyhow::Result<Value> {
    let latest: Option<i64> = c.query_row("SELECT max(day) FROM hday", [], |r| r.get(0))?;
    let Some(latest) = latest else {
        return Ok(json!({"object": "list", "data": [], "date": null, "metric": tq.metric}));
    };
    let want = tq.date.as_deref().and_then(day_of).unwrap_or(latest);
    let day: i64 = c.query_row(
        "SELECT COALESCE((SELECT max(day) FROM hday WHERE day <= ?1), (SELECT min(day) FROM hday))",
        [want],
        |r| r.get(0),
    )?;
    let prev: Option<i64> = c.query_row("SELECT max(day) FROM hday WHERE day < ?1", [day], |r| r.get(0))?;
    let next: Option<i64> = c.query_row("SELECT min(day) FROM hday WHERE day > ?1", [day], |r| r.get(0))?;
    let ref_day: Option<i64> = c.query_row("SELECT max(day) FROM hday WHERE day <= ?1", [day - 7], |r| r.get(0))?;

    let val = match tq.metric.as_str() {
        "trending" => "p.trend",
        "downloads_day" => "p.dl_day",
        "downloads_30d" => "p.dl30",
        "likes" => "p.likes",
        _ => "(p.dl_all - b.dl_all)",
    };
    let mut args: Vec<rusqlite::types::Value> = vec![day.into(), ref_day.unwrap_or(-1).into()];
    let mut filt = String::new();
    if let Some(a) = tq.author.as_deref().filter(|a| !a.is_empty()) {
        args.push(format!("{}/%", like_escape(a)).into());
        filt.push_str(&format!(" AND h.id_lc LIKE ?{} ESCAPE '\\'", args.len()));
    }
    if let Some(q) = tq.q.as_deref().filter(|q| !q.is_empty()) {
        args.push(format!("%{}%", like_escape(q)).into());
        filt.push_str(&format!(" AND h.id_lc LIKE ?{} ESCAPE '\\'", args.len()));
    }
    if let Some(a) = tq.arch.as_deref().filter(|a| !a.is_empty()) {
        args.push(a.to_lowercase().into());
        filt.push_str(&format!(" AND lower(r.arch) = ?{}", args.len()));
    }
    args.push(tq.limit.clamp(1, 500).into());
    let sql = format!(
        "SELECT h.id, {val} AS v, p.dl30, p.dl_day, p.likes, p.trend, r.author, r.arch, r.params, r.ctx_trained, r.licence,
                r.gated, r.pipeline_tag, r.created_at, r.last_modified, r.id IS NULL, r.deleted_at
           FROM point p
           JOIN hrepo h ON h.rid = p.rid
           LEFT JOIN point b ON b.day = ?2 AND b.rid = p.rid
           LEFT JOIN cat.repo r ON r.id_lc = h.id_lc
          WHERE p.day = ?1 AND {val} IS NOT NULL AND {val} > 0{filt}
          ORDER BY v DESC, h.id_lc
          LIMIT ?{}",
        args.len()
    );
    let mut st = c.prepare(&sql)?;
    let mut rank = 0;
    let rows = st
        .query_map(rusqlite::params_from_iter(args.iter()), |r| {
            let id: String = r.get(0)?;
            rank += 1;
            let author = r.get::<_, Option<String>>(6)?.unwrap_or_else(|| id.split('/').next().unwrap_or("").to_string());
            Ok(json!({
                "rank": rank, "id": id, "author": author, "value": r.get::<_, f64>(1)?,
                "downloads_30d": r.get::<_, i64>(2)?, "downloads_day": r.get::<_, Option<i64>>(3)?, "likes": r.get::<_, i64>(4)?,
                "trending": r.get::<_, Option<f64>>(5)?, "arch": r.get::<_, Option<String>>(7)?, "params": r.get::<_, Option<i64>>(8)?,
                "context_trained": r.get::<_, Option<i64>>(9)?, "licence": r.get::<_, Option<String>>(10)?,
                "gated": r.get::<_, Option<String>>(11)?.is_some_and(|g| !g.is_empty()), "pipeline_tag": r.get::<_, Option<String>>(12)?,
                "created_at": r.get::<_, Option<String>>(13)?, "last_modified": r.get::<_, Option<String>>(14)?,
                "deleted": r.get::<_, bool>(15)? || r.get::<_, Option<String>>(16)?.is_some(),
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({
        "object": "list", "metric": tq.metric, "date": date_of(day), "requested": tq.date,
        "prev": prev.map(date_of), "next": next.map(date_of),
        "rising_from": if tq.metric == "rising" { ref_day.map(date_of) } else { None },
        "data": rows,
    }))
}

/// Every stored point of one repo, oldest first, plus the coverage it sits in.
pub fn repo_history(c: &Connection, id: &str) -> anyhow::Result<Option<Value>> {
    let Some((rid, canon)): Option<(i64, String)> =
        c.query_row("SELECT rid, id FROM hrepo WHERE id_lc = lower(?1)", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?
    else {
        return Ok(None);
    };
    let mut st = c.prepare_cached(
        "SELECT p.day, p.dl30, p.dl_all, p.dl_day, p.likes, p.trend, p.src
           FROM hday d CROSS JOIN point p ON p.day = d.day AND p.rid = ?1 ORDER BY d.day",
    )?;
    let pts = st
        .query_map([rid], |r| {
            Ok(json!({"date": date_of(r.get(0)?), "downloads_30d": r.get::<_, i64>(1)?, "downloads_all": r.get::<_, Option<i64>>(2)?,
                      "downloads_day": r.get::<_, Option<i64>>(3)?, "likes": r.get::<_, i64>(4)?, "trending": r.get::<_, Option<f64>>(5)?,
                      "source": if r.get::<_, i64>(6)? == 0 { "ours" } else { "hub-stats" }}))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some(json!({"id": canon, "points": pts, "coverage": coverage(c)?})))
}

/// Daily totals for an author (key = author, case-insensitive), an architecture, or everything.
pub fn agg_history(c: &Connection, kind: &str, key: &str) -> anyhow::Result<Value> {
    let key = if kind == "all" { "*".to_string() } else { key.to_lowercase() };
    let mut st = c.prepare_cached(
        "SELECT a.day, a.dl30, a.dl_day, a.likes, a.repos
           FROM hday d CROSS JOIN agg a ON a.day = d.day AND a.kind = ?1 AND a.key = ?2 ORDER BY d.day",
    )?;
    let pts = st
        .query_map(params![kind, key], |r| {
            Ok(json!({"date": date_of(r.get(0)?), "downloads_30d": r.get::<_, i64>(1)?, "downloads_day": r.get::<_, Option<i64>>(2)?,
                      "likes": r.get::<_, i64>(3)?, "repos": r.get::<_, i64>(4)?}))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"kind": kind, "key": key, "points": pts, "coverage": coverage(c)?}))
}

pub fn gainers(c: &Connection, metric: &str, win: i64, limit: i64) -> anyhow::Result<Value> {
    let mut st = c.prepare_cached(
        "SELECT g.rank, h.id, g.delta, g.base, g.day, g.ref_day, r.author, r.arch, r.params, r.ctx_trained,
                r.licence, r.gated, r.pipeline_tag, r.downloads_live, r.likes_live, r.last_modified, r.created_at
           FROM gainer g JOIN hrepo h ON h.rid = g.rid LEFT JOIN cat.repo r ON r.id_lc = h.id_lc
          WHERE g.metric = ?1 AND g.win = ?2 ORDER BY g.rank LIMIT ?3",
    )?;
    let mut day = None;
    let mut ref_day = None;
    let rows = st
        .query_map(params![metric, win, limit.clamp(1, GAINERS_KEEP)], |r| {
            Ok((r.get::<_, i64>(4)?, r.get::<_, i64>(5)?, json!({
                "rank": r.get::<_, i64>(0)?, "id": r.get::<_, String>(1)?, "delta": r.get::<_, i64>(2)?, "base": r.get::<_, Option<i64>>(3)?,
                "author": r.get::<_, Option<String>>(6)?, "arch": r.get::<_, Option<String>>(7)?, "params": r.get::<_, Option<i64>>(8)?,
                "context_trained": r.get::<_, Option<i64>>(9)?, "licence": r.get::<_, Option<String>>(10)?,
                "gated": r.get::<_, Option<String>>(11)?.is_some_and(|g| !g.is_empty()), "pipeline_tag": r.get::<_, Option<String>>(12)?,
                "downloads_30d": r.get::<_, Option<i64>>(13)?, "likes": r.get::<_, Option<i64>>(14)?,
                "last_modified": r.get::<_, Option<String>>(15)?, "created_at": r.get::<_, Option<String>>(16)?,
            })))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let data: Vec<Value> = rows
        .into_iter()
        .map(|(d, rf, v)| {
            day = Some(d);
            ref_day = Some(rf);
            v
        })
        .collect();
    Ok(json!({"object": "list", "metric": metric, "window_days": win, "from": ref_day.map(date_of), "to": day.map(date_of), "data": data}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hf::ListRow;
    use crate::store;

    struct Tmp(std::path::PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn tmp() -> Tmp {
        let p = std::env::temp_dir().join(format!("hfr-hist-{}-{}", std::process::id(), rand_suffix()));
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
    fn rand_suffix() -> u128 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    }

    fn row(id: &str, dl: i64, all: Option<i64>, likes: i64, created: &str) -> ListRow {
        serde_json::from_value(json!({"id": id, "downloads": dl, "downloadsAllTime": all, "likes": likes, "trendingScore": 0,
                                      "createdAt": created, "lastModified": created, "gated": false, "tags": [],
                                      "gguf": {"architecture": "qwen35"}})).unwrap()
    }

    #[test]
    fn date_math() {
        assert_eq!(date_of(0), "1970-01-01");
        assert_eq!(date_of(20_370), "2025-10-09");
        assert_eq!(date_of(19_752), "2024-01-30");
        assert_eq!(date_of(19_782), "2024-02-29");
        assert_eq!(date_of(19_783), "2024-03-01");
    }

    #[test]
    fn migrates_repo_first_layout_in_place() {
        let t = tmp();
        let cat_path = t.0.join("cat.db").to_string_lossy().to_string();
        store::Store::open(&cat_path).unwrap();
        let hp = t.0.join("hist.db").to_string_lossy().to_string();
        {
            let c = Connection::open(&hp).unwrap();
            c.execute_batch(
                "CREATE TABLE point (rid INTEGER NOT NULL, day INTEGER NOT NULL, dl30 INTEGER NOT NULL, dl_all INTEGER, dl_day INTEGER,
                                     likes INTEGER NOT NULL, trend REAL, src INTEGER NOT NULL, PRIMARY KEY (rid, day)) WITHOUT ROWID;
                 CREATE TABLE agg (kind TEXT NOT NULL, key TEXT NOT NULL, day INTEGER NOT NULL, dl30 INTEGER NOT NULL, dl_day INTEGER,
                                   likes INTEGER NOT NULL, repos INTEGER NOT NULL, PRIMARY KEY (kind, key, day)) WITHOUT ROWID;
                 CREATE TABLE hrepo (rid INTEGER PRIMARY KEY, id_lc TEXT NOT NULL UNIQUE, id TEXT NOT NULL);
                 CREATE TABLE hday (day INTEGER PRIMARY KEY, src INTEGER NOT NULL, ref TEXT, repos INTEGER NOT NULL, at TEXT NOT NULL);
                 INSERT INTO hrepo VALUES (1, 'a/x', 'A/x'), (2, 'b/y', 'B/y');
                 INSERT INTO hday VALUES (10, 1, 'c1', 2, 'now'), (11, 1, 'c2', 2, 'now');
                 INSERT INTO point VALUES (1, 10, 5, 100, NULL, 1, NULL, 1), (1, 11, 6, 110, 10, 2, 3.0, 1), (2, 11, 9, 50, NULL, 0, NULL, 1);
                 INSERT INTO agg VALUES ('author', 'a', 10, 5, NULL, 1, 1), ('author', 'a', 11, 6, 10, 2, 1);",
            )
            .unwrap();
        }
        let h = open(&hp, &cat_path).unwrap();
        h.with(|c| {
            let sql: String = c.query_row("SELECT sql FROM sqlite_schema WHERE name = 'point'", [], |r| r.get(0))?;
            assert!(sql.contains("PRIMARY KEY (day, rid)"), "{sql}");
            let sql: String = c.query_row("SELECT sql FROM sqlite_schema WHERE name = 'agg'", [], |r| r.get(0))?;
            assert!(sql.contains("PRIMARY KEY (day, kind, key)"), "{sql}");
            let p = repo_history(c, "a/x")?.unwrap();
            let pts = p["points"].as_array().unwrap();
            assert_eq!(pts.len(), 2);
            assert_eq!((pts[1]["downloads_day"].as_i64(), pts[1]["trending"].as_f64()), (Some(10), Some(3.0)));
            assert_eq!(repo_history(c, "b/y")?.unwrap()["points"].as_array().unwrap().len(), 1);
            assert_eq!(agg_history(c, "author", "a")?["points"][1]["downloads_day"], 10);
            Ok(())
        })
        .unwrap();
        // opening again is a no-op
        drop(h);
        open(&hp, &cat_path).unwrap();
    }

    #[test]
    fn record_days_daily_downloads_aggregates_and_gainers() {
        let t = tmp();
        let cat_path = t.0.join("cat.db").to_string_lossy().to_string();
        let cat = store::Store::open(&cat_path).unwrap();
        let hist = open(&t.0.join("hist.db").to_string_lossy(), &cat_path).unwrap();

        // day 100: two repos; day 107: one grew, one new repo (created after day 100), one zero repo
        cat.with(|c| {
            store::upsert(c, &[row("A/one", 10, Some(1000), 5, "1970-01-02T00:00:00Z"), row("B/two", 3, Some(300), 0, "1970-01-02T00:00:00Z"),
                               row("B/zero", 0, Some(0), 0, "1970-01-02T00:00:00Z")], None)?;
            Ok(())
        })
        .unwrap();
        let r = hist.with(|c| record_day(c, Some(100))).unwrap();
        assert_eq!(r["points"], 2, "all-zero repos are not stored");
        assert_eq!(r["repos"], 3);
        cat.with(|c| {
            store::upsert(c, &[row("A/one", 50, Some(1700), 9, "1970-01-02T00:00:00Z"), row("B/two", 3, Some(314), 1, "1970-01-02T00:00:00Z"),
                               row("C/new", 99, Some(400), 2, "1970-04-15T00:00:00Z")], None)?;
            Ok(())
        })
        .unwrap();
        hist.with(|c| record_day(c, Some(107))).unwrap();

        hist.with(|c| {
            let h = repo_history(c, "a/ONE")?.unwrap();
            assert_eq!(h["id"], "A/one");
            let p = h["points"].as_array().unwrap();
            assert_eq!(p.len(), 2);
            assert_eq!(p[0]["downloads_day"], Value::Null, "no earlier point");
            assert_eq!(p[1]["downloads_day"], 100, "(1700-1000)/7");
            assert_eq!(p[1]["date"], date_of(107));

            let a = agg_history(c, "author", "b")?;
            let ap = a["points"].as_array().unwrap();
            assert_eq!(ap.len(), 2);
            assert_eq!((ap[0]["repos"].as_i64(), ap[1]["repos"].as_i64()), (Some(2), Some(2)));
            assert_eq!(ap[1]["downloads_day"], 2, "(314-300)/7");
            assert_eq!(agg_history(c, "all", "")?["points"][1]["likes"], 12);
            assert_eq!(agg_history(c, "arch", "QWEN35")?["points"][1]["repos"], 4);

            // gainers: 7-day window from day 100 to day 107
            let g = gainers(c, "downloads", 7, 10)?;
            let ids: Vec<_> = g["data"].as_array().unwrap().iter().map(|x| (x["id"].as_str().unwrap().to_string(), x["delta"].as_i64().unwrap())).collect();
            assert_eq!(ids, [("A/one".to_string(), 700), ("C/new".to_string(), 400), ("B/two".to_string(), 14)], "new repo counts from 0");
            assert_eq!((g["from"].as_str(), g["to"].as_str()), (Some(date_of(100).as_str()), Some(date_of(107).as_str())));
            let l = gainers(c, "likes", 7, 10)?;
            assert_eq!(l["data"][0]["id"], "A/one");
            assert_eq!(l["data"][0]["delta"], 4);
            // a 30-day window has no reference day yet
            assert_eq!(gainers(c, "downloads", 30, 10)?["data"].as_array().unwrap().len(), 0);
            assert_eq!(coverage(c)?["days_ours"], 2);
            Ok(())
        })
        .unwrap();

        // re-recording a day replaces it, doesn't duplicate
        hist.with(|c| record_day(c, Some(107))).unwrap();
        hist.with(|c| {
            assert_eq!(repo_history(c, "A/one")?.unwrap()["points"].as_array().unwrap().len(), 2);
            assert_eq!(agg_history(c, "author", "a")?["points"].as_array().unwrap().len(), 2);
            Ok(())
        })
        .unwrap();

        // top on a past date
        hist.with(|c| {
            let q = |date: Option<&str>, metric: &str, author: Option<&str>| TopQuery {
                date: date.map(str::to_string), metric: metric.into(), author: author.map(str::to_string), arch: None, q: None, limit: 10,
            };
            let ids = |v: &Value| v["data"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
            // no date = latest day; 30-day downloads on day 107
            let t = top_on(c, &q(None, "downloads_30d", None))?;
            assert_eq!(t["date"], date_of(107));
            assert_eq!(ids(&t), ["C/new", "A/one", "B/two"]);
            assert_eq!((t["prev"].as_str(), t["next"].as_str()), (Some(date_of(100).as_str()), None));
            assert_eq!(t["data"][0]["rank"], 1);
            // a date between snapshots snaps back to day 100, where C/new didn't exist yet
            let t = top_on(c, &q(Some(&date_of(104)), "likes", None))?;
            assert_eq!(t["date"], date_of(100));
            assert_eq!(ids(&t), ["A/one"], "zero likes are not ranked");
            // a date before the first snapshot gives the first one
            assert_eq!(top_on(c, &q(Some("1970-01-05"), "downloads_30d", None))?["date"], date_of(100));
            // rising: downloads gained in the 7 days up to day 107 (needs both days)
            let t = top_on(c, &q(Some(&date_of(107)), "rising", None))?;
            assert_eq!(ids(&t), ["A/one", "B/two"]);
            assert_eq!(t["data"][0]["value"], 700.0);
            assert_eq!(t["rising_from"], date_of(100));
            // daily downloads and an author filter
            assert_eq!(ids(&top_on(c, &q(None, "downloads_day", None))?), ["A/one", "B/two"]);
            assert_eq!(ids(&top_on(c, &q(None, "downloads_30d", Some("B")))?), ["B/two"]);
            assert_eq!(days(c)?["data"].as_array().unwrap().len(), 2);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn day_of_inverts_date_of() {
        for d in [0, 1, 59, 60, 365, 10_957, 19_782, 19_783, 20_370, 20_735, 40_000] {
            assert_eq!(day_of(&date_of(d)), Some(d), "{}", date_of(d));
        }
        assert_eq!(day_of("2026-13-01"), None);
        assert_eq!(day_of("nonsense"), None);
    }
}
