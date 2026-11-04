//! SQLite catalogue: one row per GGUF repo on the Hub, kept current by `sync`.
//!
//! Popularity has two copies. `*_live` columns are written by every poll; the sort columns
//! (`downloads`, `likes`, `trending`, `author_dl`) only change in `snapshot()`, which also bumps the
//! snapshot number. A page cursor carries the snapshot it was cut from, so rows never jump across a
//! cursor mid-walk (no duplicates, no gaps). New repos are inserted with their live numbers: an
//! insert can't duplicate a row on a later page.
use crate::hf::ListRow;
use anyhow::Context;
use rusqlite::{Connection, OptionalExtension, params, types::Value as Sql};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct Store(Arc<Mutex<Connection>>);

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS repo (
  id            TEXT PRIMARY KEY,           -- author/name as the Hub spells it
  id_lc         TEXT NOT NULL,
  author        TEXT NOT NULL,
  author_lc     TEXT NOT NULL,
  name_lc       TEXT NOT NULL,
  last_modified TEXT,                       -- RFC 3339 from the Hub
  created_at    TEXT,
  gated         TEXT NOT NULL DEFAULT '',   -- '' open, 'auto' / 'manual' gated
  licence       TEXT,
  pipeline_tag  TEXT,
  arch          TEXT,
  params        INTEGER,
  ctx_trained   INTEGER,
  gguf_bytes    INTEGER,                    -- Hub gguf.totalFileSize: NOT the repo total (unverified meaning)
  downloads     INTEGER NOT NULL DEFAULT 0, -- sort copy (snapshot)
  likes         INTEGER NOT NULL DEFAULT 0,
  trending      REAL    NOT NULL DEFAULT 0,
  author_dl     INTEGER NOT NULL DEFAULT 0,
  downloads_live INTEGER NOT NULL DEFAULT 0,
  likes_live    INTEGER NOT NULL DEFAULT 0,
  trending_live REAL    NOT NULL DEFAULT 0,
  downloads_all_live INTEGER,               -- Hub downloadsAllTime (cumulative)
  seen_sweep    INTEGER NOT NULL DEFAULT 0,
  deleted_at    TEXT,
  synced_at     TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS repo_author  ON repo(author_lc);
CREATE INDEX IF NOT EXISTS repo_id_lc   ON repo(id_lc);
CREATE INDEX IF NOT EXISTS repo_s_author  ON repo(author_dl DESC, author_lc, downloads DESC, likes DESC, name_lc, id);
CREATE INDEX IF NOT EXISTS repo_s_popular ON repo(downloads DESC, likes DESC, author_lc, name_lc, id);
CREATE INDEX IF NOT EXISTS repo_s_loved   ON repo(likes DESC, downloads DESC, author_lc, name_lc, id);
CREATE INDEX IF NOT EXISTS repo_s_trend   ON repo(trending DESC, downloads DESC, author_lc, name_lc, id);
CREATE INDEX IF NOT EXISTS repo_s_name    ON repo(author_lc, name_lc, id);
CREATE INDEX IF NOT EXISTS repo_s_recent  ON repo(last_modified DESC, id);
CREATE TABLE IF NOT EXISTS author (
  author_lc TEXT PRIMARY KEY, author TEXT NOT NULL,
  models INTEGER NOT NULL, downloads INTEGER NOT NULL, likes INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS author_s_popular ON author(downloads DESC, author_lc);
CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
";

impl Store {
    pub fn open(path: &str) -> anyhow::Result<Store> {
        let c = Connection::open(path).with_context(|| format!("open {path}"))?;
        c.busy_timeout(std::time::Duration::from_secs(30))?;
        c.execute_batch(SCHEMA)?;
        migrate(&c)?;
        Ok(Store(Arc::new(Mutex::new(c))))
    }

    /// A store over an already-configured connection (history.rs opens its own schema).
    pub fn from_conn(c: Connection) -> Store {
        Store(Arc::new(Mutex::new(c)))
    }

    /// Run blocking SQLite work off the async runtime.
    pub async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let s = self.clone();
        tokio::task::spawn_blocking(move || f(&mut s.0.lock().unwrap())).await?
    }

    #[cfg(test)]
    pub fn with<T>(&self, f: impl FnOnce(&mut Connection) -> anyhow::Result<T>) -> anyhow::Result<T> {
        f(&mut self.0.lock().unwrap())
    }
}

/// Columns added after the first deploy: add them to an existing database in place.
fn migrate(c: &Connection) -> anyhow::Result<()> {
    let has: bool = c.query_row("SELECT count(*) FROM pragma_table_info('repo') WHERE name = 'downloads_all_live'", [], |r| r.get::<_, i64>(0))? > 0;
    if !has {
        c.execute_batch("ALTER TABLE repo ADD COLUMN downloads_all_live INTEGER")?;
    }
    Ok(())
}

// ---------------------------------------------------------------- meta

pub fn meta_get(c: &Connection, k: &str) -> anyhow::Result<Option<String>> {
    Ok(c.query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| r.get(0)).optional()?)
}

pub fn meta_set(c: &Connection, k: &str, v: &str) -> anyhow::Result<()> {
    c.execute("INSERT INTO meta(k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v", [k, v])?;
    Ok(())
}

pub fn snapshot_no(c: &Connection) -> anyhow::Result<i64> {
    Ok(meta_get(c, "snapshot")?.and_then(|v| v.parse().ok()).unwrap_or(0))
}

// ---------------------------------------------------------------- writes

/// Upsert one listing page in one transaction. `sweep` marks the rows as seen by that sweep.
/// Rows without the gguf block keep the gguf columns they already have (the sweep omits it).
pub fn upsert(c: &mut Connection, rows: &[ListRow], sweep: Option<i64>) -> anyhow::Result<usize> {
    let tx = c.transaction()?;
    {
        let mut st = tx.prepare_cached(
            "INSERT INTO repo (id, id_lc, author, author_lc, name_lc, last_modified, created_at, gated, licence,
                               pipeline_tag, arch, params, ctx_trained, gguf_bytes,
                               downloads, likes, trending, author_dl,
                               downloads_live, likes_live, trending_live, downloads_all_live, seen_sweep, deleted_at, synced_at)
             VALUES (?1, lower(?1), ?2, lower(?2), lower(?3), ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                     ?13, ?14, ?15, COALESCE((SELECT downloads FROM author WHERE author_lc = lower(?2)), 0),
                     ?13, ?14, ?15, ?17, ?16, NULL, strftime('%Y-%m-%dT%H:%M:%SZ','now'))
             ON CONFLICT(id) DO UPDATE SET
               last_modified = excluded.last_modified,
               created_at    = COALESCE(excluded.created_at, repo.created_at),
               gated         = excluded.gated,
               licence       = excluded.licence,
               pipeline_tag  = COALESCE(excluded.pipeline_tag, repo.pipeline_tag),
               arch          = COALESCE(excluded.arch, repo.arch),
               params        = COALESCE(excluded.params, repo.params),
               ctx_trained   = COALESCE(excluded.ctx_trained, repo.ctx_trained),
               gguf_bytes    = COALESCE(excluded.gguf_bytes, repo.gguf_bytes),
               downloads_live = excluded.downloads_live,
               likes_live    = excluded.likes_live,
               trending_live = excluded.trending_live,
               downloads_all_live = COALESCE(excluded.downloads_all_live, repo.downloads_all_live),
               seen_sweep    = MAX(repo.seen_sweep, excluded.seen_sweep),
               deleted_at    = NULL,
               synced_at     = excluded.synced_at",
        )?;
        for r in rows {
            let g = r.gguf.as_ref();
            st.execute(params![
                r.id,
                r.author(),
                r.name(),
                r.last_modified,
                r.created_at,
                r.gated(),
                r.licence(),
                r.pipeline_tag,
                g.and_then(|g| g.architecture.clone()),
                g.and_then(|g| g.total),
                g.and_then(|g| g.context_length),
                g.and_then(|g| g.total_file_size),
                r.downloads.unwrap_or(0),
                r.likes.unwrap_or(0),
                r.trending.unwrap_or(0.0),
                sweep.unwrap_or(0),
                r.downloads_all,
            ])?;
        }
    }
    tx.commit()?;
    Ok(rows.len())
}

/// After a complete sweep: a repo the sweep didn't see, last modified before the sweep began, is gone.
/// Refuses (and changes nothing) if the sweep saw far fewer repos than are live: a truncated listing
/// must not delete half the catalogue.
pub fn finish_sweep(c: &mut Connection, sweep: i64, started: &str, seen: usize) -> anyhow::Result<usize> {
    let live: i64 = c.query_row("SELECT count(*) FROM repo WHERE deleted_at IS NULL", [], |r| r.get(0))?;
    anyhow::ensure!(
        live == 0 || seen as i64 >= live * 9 / 10,
        "sweep saw {seen} repos but {live} are live: refusing to mark deletions"
    );
    let n = c.execute(
        "UPDATE repo SET deleted_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')
          WHERE deleted_at IS NULL AND seen_sweep < ?1 AND (last_modified IS NULL OR last_modified < ?2)",
        params![sweep, started],
    )?;
    Ok(n)
}

/// Copy live popularity into the sort columns, recompute author totals, bump the snapshot.
pub fn snapshot(c: &mut Connection) -> anyhow::Result<i64> {
    let tx = c.transaction()?;
    tx.execute_batch(
        "UPDATE repo SET downloads = downloads_live, likes = likes_live, trending = trending_live;
         DELETE FROM author;
         INSERT INTO author (author_lc, author, models, downloads, likes)
           SELECT author_lc, min(author), count(*), sum(downloads), sum(likes)
             FROM repo WHERE deleted_at IS NULL GROUP BY author_lc;
         UPDATE repo SET author_dl = COALESCE((SELECT downloads FROM author a WHERE a.author_lc = repo.author_lc), 0);",
    )?;
    let n = snapshot_no(&tx)? + 1;
    meta_set(&tx, "snapshot", &n.to_string())?;
    meta_set(&tx, "snapshot_at", &tx.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%SZ','now')", [], |r| r.get::<_, String>(0))?)?;
    tx.commit()?;
    Ok(n)
}

// ---------------------------------------------------------------- reads: paged catalogue

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sort {
    Author,
    Popular,
    Loved,
    Trending,
    Name,
    Recent,
}

impl Sort {
    pub fn parse(s: &str) -> Option<Sort> {
        Some(match s {
            "author" => Sort::Author,
            "popular" => Sort::Popular,
            "loved" => Sort::Loved,
            "trending" => Sort::Trending,
            "name" => Sort::Name,
            "recent" => Sort::Recent,
            _ => return None,
        })
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Sort::Author => "author",
            Sort::Popular => "popular",
            Sort::Loved => "loved",
            Sort::Trending => "trending",
            Sort::Name => "name",
            Sort::Recent => "recent",
        }
    }
    /// (column, descending). Every order ends in `id`, which is unique, so pages never shuffle.
    fn keys(self) -> &'static [(&'static str, bool)] {
        match self {
            Sort::Author => &[("author_dl", true), ("author_lc", false), ("downloads", true), ("likes", true), ("name_lc", false), ("id", false)],
            Sort::Popular => &[("downloads", true), ("likes", true), ("author_lc", false), ("name_lc", false), ("id", false)],
            Sort::Loved => &[("likes", true), ("downloads", true), ("author_lc", false), ("name_lc", false), ("id", false)],
            Sort::Trending => &[("trending", true), ("downloads", true), ("author_lc", false), ("name_lc", false), ("id", false)],
            Sort::Name => &[("author_lc", false), ("name_lc", false), ("id", false)],
            Sort::Recent => &[("last_modified", true), ("id", false)],
        }
    }
}

#[derive(Default, Clone, Debug)]
pub struct Filter {
    pub author: Option<String>,
    pub q: Option<String>,
    pub arch: Option<String>,
    pub licence: Option<String>,
    pub open_only: bool,
}

impl Filter {
    fn fingerprint(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.author.as_deref().unwrap_or("").to_lowercase(),
            self.q.as_deref().unwrap_or("").to_lowercase(),
            self.arch.as_deref().unwrap_or("").to_lowercase(),
            self.licence.as_deref().unwrap_or("").to_lowercase(),
            self.open_only
        )
    }
}

#[derive(Debug, PartialEq)]
pub enum PageErr {
    BadCursor,
    StaleCursor,
}

const COLS: &str = "id, author, last_modified, created_at, gated, licence, pipeline_tag, arch, params, ctx_trained,
                    gguf_bytes, downloads, likes, trending, author_dl, author_lc, name_lc";

fn row_json(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, String>(0)?, "author": r.get::<_, String>(1)?,
        "last_modified": r.get::<_, Option<String>>(2)?, "created_at": r.get::<_, Option<String>>(3)?,
        "gated": r.get::<_, String>(4)? != "", "licence": r.get::<_, Option<String>>(5)?,
        "pipeline_tag": r.get::<_, Option<String>>(6)?, "arch": r.get::<_, Option<String>>(7)?,
        "params": r.get::<_, Option<i64>>(8)?, "context_trained": r.get::<_, Option<i64>>(9)?,
        "hub_total_file_size": r.get::<_, Option<i64>>(10)?, "downloads_30d": r.get::<_, i64>(11)?,
        "likes": r.get::<_, i64>(12)?, "trending": r.get::<_, f64>(13)?,
    }))
}

fn col_index(name: &str) -> usize {
    match name {
        "id" => 0,
        "last_modified" => 2,
        "downloads" => 11,
        "likes" => 12,
        "trending" => 13,
        "author_dl" => 14,
        "author_lc" => 15,
        "name_lc" => 16,
        _ => unreachable!("sort key {name}"),
    }
}

fn to_json(v: &Sql) -> Value {
    match v {
        Sql::Null => Value::Null,
        Sql::Integer(i) => json!(i),
        Sql::Real(f) => json!(f),
        Sql::Text(s) => json!(s),
        Sql::Blob(_) => Value::Null,
    }
}

fn from_json(v: &Value) -> Option<Sql> {
    Some(match v {
        Value::Null => Sql::Null,
        Value::String(s) => Sql::Text(s.clone()),
        Value::Number(n) if n.is_i64() => Sql::Integer(n.as_i64()?),
        Value::Number(n) => Sql::Real(n.as_f64()?),
        _ => return None,
    })
}

fn encode_cursor(sort: Sort, f: &Filter, snap: i64, keys: &[Sql]) -> String {
    use base64::Engine;
    let doc = json!({"s": sort.as_str(), "f": f.fingerprint(), "n": snap, "k": keys.iter().map(to_json).collect::<Vec<_>>()});
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(doc.to_string())
}

fn decode_cursor(cur: &str, sort: Sort, f: &Filter, snap: i64) -> Result<Vec<Sql>, PageErr> {
    use base64::Engine;
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(cur).map_err(|_| PageErr::BadCursor)?;
    let doc: Value = serde_json::from_slice(&raw).map_err(|_| PageErr::BadCursor)?;
    let keys: Vec<Sql> = doc["k"].as_array().ok_or(PageErr::BadCursor)?.iter().map(from_json).collect::<Option<_>>().ok_or(PageErr::BadCursor)?;
    if doc["s"] != sort.as_str() || keys.len() != sort.keys().len() {
        return Err(PageErr::BadCursor);
    }
    if doc["f"] != f.fingerprint().as_str() || doc["n"].as_i64() != Some(snap) {
        return Err(PageErr::StaleCursor);
    }
    Ok(keys)
}

/// `(k1 > v1) OR (k1 = v1 AND k2 > v2) OR ...` with `<` for descending keys. NULLs (only
/// `last_modified` can be NULL) are mapped to '' so the comparison stays total.
fn after_clause(keys: &[(&str, bool)], vals: &[Sql], args: &mut Vec<Sql>) -> String {
    let mut ors = Vec::new();
    for i in 0..keys.len() {
        let mut ands = Vec::new();
        for (j, (col, desc)) in keys.iter().enumerate().take(i + 1) {
            let expr = if *col == "last_modified" { "COALESCE(last_modified, '')".to_string() } else { col.to_string() };
            let v = match &vals[j] {
                Sql::Null => Sql::Text(String::new()),
                v => v.clone(),
            };
            args.push(v);
            let op = if j < i { "=" } else if *desc { "<" } else { ">" };
            ands.push(format!("{expr} {op} ?{}", args.len()));
        }
        ors.push(format!("({})", ands.join(" AND ")));
    }
    format!("({})", ors.join(" OR "))
}

fn where_filters(f: &Filter, args: &mut Vec<Sql>) -> Vec<String> {
    let mut w = vec!["deleted_at IS NULL".to_string()];
    if let Some(a) = f.author.as_deref().filter(|a| !a.is_empty()) {
        args.push(Sql::Text(a.to_lowercase()));
        w.push(format!("author_lc = ?{}", args.len()));
    }
    if let Some(q) = f.q.as_deref().filter(|q| !q.is_empty()) {
        let esc = q.to_lowercase().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        args.push(Sql::Text(format!("%{esc}%")));
        w.push(format!("id_lc LIKE ?{} ESCAPE '\\'", args.len()));
    }
    if let Some(a) = f.arch.as_deref().filter(|a| !a.is_empty()) {
        args.push(Sql::Text(a.to_lowercase()));
        w.push(format!("lower(arch) = ?{}", args.len()));
    }
    if let Some(l) = f.licence.as_deref().filter(|l| !l.is_empty()) {
        args.push(Sql::Text(l.to_lowercase()));
        w.push(format!("lower(licence) = ?{}", args.len()));
    }
    if f.open_only {
        w.push("gated = ''".into());
    }
    w
}

/// One page of repos. Answer: `{object, data, next_cursor, snapshot}`.
pub fn page(c: &Connection, sort: Sort, f: &Filter, limit: u32, cursor: Option<&str>) -> anyhow::Result<Result<Value, PageErr>> {
    let snap = snapshot_no(c)?;
    let mut args: Vec<Sql> = Vec::new();
    let mut w = where_filters(f, &mut args);
    if let Some(cur) = cursor.filter(|c| !c.is_empty()) {
        match decode_cursor(cur, sort, f, snap) {
            Ok(vals) => w.push(after_clause(sort.keys(), &vals, &mut args)),
            Err(e) => return Ok(Err(e)),
        }
    }
    let order: Vec<String> = sort
        .keys()
        .iter()
        .map(|(col, desc)| {
            let e = if *col == "last_modified" { "COALESCE(last_modified, '')" } else { col };
            format!("{e}{}", if *desc { " DESC" } else { "" })
        })
        .collect();
    let limit = limit.clamp(1, 200);
    let sql = format!("SELECT {COLS} FROM repo WHERE {} ORDER BY {} LIMIT {}", w.join(" AND "), order.join(", "), limit + 1);
    let mut st = c.prepare(&sql)?;
    let mut rows = st.query(rusqlite::params_from_iter(args.iter()))?;
    let mut data = Vec::new();
    let mut last_keys: Option<Vec<Sql>> = None;
    let mut more = false;
    while let Some(r) = rows.next()? {
        if data.len() as u32 == limit {
            more = true;
            break;
        }
        data.push(row_json(r)?);
        last_keys = Some(sort.keys().iter().map(|(k, _)| r.get::<_, Sql>(col_index(k))).collect::<rusqlite::Result<_>>()?);
    }
    let next = if more { last_keys.map(|k| encode_cursor(sort, f, snap, &k)) } else { None };
    Ok(Ok(json!({"object": "list", "data": data, "next_cursor": next, "snapshot": snap})))
}

/// One page of authors: `sort` = popular (downloads desc) or name.
pub fn authors(c: &Connection, by_name: bool, q: Option<&str>, limit: u32, cursor: Option<&str>) -> anyhow::Result<Result<Value, PageErr>> {
    use base64::Engine;
    let snap = snapshot_no(c)?;
    let fp = format!("authors|{by_name}|{}", q.unwrap_or("").to_lowercase());
    let keys: &[(&str, bool)] = if by_name { &[("author_lc", false)] } else { &[("downloads", true), ("author_lc", false)] };
    let mut args: Vec<Sql> = Vec::new();
    let mut w = vec!["1 = 1".to_string()];
    if let Some(q) = q.filter(|q| !q.is_empty()) {
        let esc = q.to_lowercase().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        args.push(Sql::Text(format!("%{esc}%")));
        w.push(format!("author_lc LIKE ?{} ESCAPE '\\'", args.len()));
    }
    if let Some(cur) = cursor.filter(|c| !c.is_empty()) {
        let doc: Value = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(cur)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null);
        let Some(vals) = doc["k"].as_array().and_then(|a| a.iter().map(from_json).collect::<Option<Vec<_>>>()) else {
            return Ok(Err(PageErr::BadCursor));
        };
        if vals.len() != keys.len() {
            return Ok(Err(PageErr::BadCursor));
        }
        if doc["f"] != fp.as_str() || doc["n"].as_i64() != Some(snap) {
            return Ok(Err(PageErr::StaleCursor));
        }
        w.push(after_clause(keys, &vals, &mut args));
    }
    let order = keys.iter().map(|(k, d)| format!("{k}{}", if *d { " DESC" } else { "" })).collect::<Vec<_>>().join(", ");
    let limit = limit.clamp(1, 200);
    let sql = format!("SELECT author, models, downloads, likes, author_lc FROM author WHERE {} ORDER BY {order} LIMIT {}", w.join(" AND "), limit + 1);
    let mut st = c.prepare(&sql)?;
    let mut rows = st.query(rusqlite::params_from_iter(args.iter()))?;
    let (mut data, mut last, mut more) = (Vec::new(), None, false);
    while let Some(r) = rows.next()? {
        if data.len() as u32 == limit {
            more = true;
            break;
        }
        let (dl, lc): (i64, String) = (r.get(2)?, r.get(4)?);
        data.push(json!({"author": r.get::<_, String>(0)?, "models": r.get::<_, i64>(1)?, "downloads_30d": dl, "likes": r.get::<_, i64>(3)?}));
        last = Some(if by_name { vec![Sql::Text(lc)] } else { vec![Sql::Integer(dl), Sql::Text(lc)] });
    }
    let next = if more {
        last.map(|k| {
            let doc = json!({"f": fp, "n": snap, "k": k.iter().map(to_json).collect::<Vec<_>>()});
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(doc.to_string())
        })
    } else {
        None
    };
    Ok(Ok(json!({"object": "list", "data": data, "next_cursor": next, "snapshot": snap})))
}

/// Architecture facet: `[{arch, repos}]`, most common first (one GROUP BY over the live rows).
pub fn arches(c: &Connection) -> anyhow::Result<Value> {
    let mut st = c.prepare(
        "SELECT arch, count(*) FROM repo WHERE deleted_at IS NULL AND arch IS NOT NULL
          GROUP BY arch ORDER BY 2 DESC, arch LIMIT 200",
    )?;
    let rows = st
        .query_map([], |r| Ok(json!({"arch": r.get::<_, String>(0)?, "repos": r.get::<_, i64>(1)?})))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"object": "list", "data": rows, "snapshot": snapshot_no(c)?}))
}

pub fn get_repo(c: &Connection, id: &str) -> anyhow::Result<Option<Value>> {
    let sql = format!("SELECT {COLS}, deleted_at FROM repo WHERE id_lc = lower(?1)");
    Ok(c.query_row(&sql, [id], |r| {
        let mut v = row_json(r)?;
        v["deleted_at"] = json!(r.get::<_, Option<String>>(17)?);
        Ok(v)
    })
    .optional()?)
}

pub fn stats(c: &Connection) -> anyhow::Result<Value> {
    let (live, gone): (i64, i64) = c.query_row(
        "SELECT count(*) FILTER (WHERE deleted_at IS NULL), count(*) FILTER (WHERE deleted_at IS NOT NULL) FROM repo",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let authors: i64 = c.query_row("SELECT count(*) FROM author", [], |r| r.get(0))?;
    let mut m = serde_json::Map::new();
    let mut st = c.prepare("SELECT k, v FROM meta ORDER BY k")?;
    for kv in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (k, v) = kv?;
        m.insert(k, json!(v));
    }
    Ok(json!({"repos": live, "deleted": gone, "authors": authors, "sync": m}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hf::ListRow;

    fn row(id: &str, dl: i64, likes: i64, lm: &str) -> ListRow {
        serde_json::from_value(json!({"id": id, "downloads": dl, "likes": likes, "trendingScore": (dl % 7) as f64,
                                      "lastModified": lm, "tags": ["license:mit"], "gated": false})).unwrap()
    }

    fn mem() -> Store {
        Store::open(":memory:").unwrap()
    }

    fn walk(c: &Connection, sort: Sort, f: &Filter, limit: u32) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur: Option<String> = None;
        loop {
            let p = page(c, sort, f, limit, cur.as_deref()).unwrap().unwrap();
            out.extend(p["data"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()));
            match p["next_cursor"].as_str() {
                Some(n) => cur = Some(n.to_string()),
                None => return out,
            }
        }
    }

    fn seed(s: &Store, n: usize) {
        s.with(|c| {
            let rows: Vec<ListRow> = (0..n)
                .map(|i| {
                    // heavy ties on purpose: 37 authors, popularity in coarse buckets, some equal dates
                    let a = format!("Auth{}", i % 37);
                    row(&format!("{a}/Model-{i:05}-GGUF"), ((i * 7919) % 50) as i64 * 10, (i % 5) as i64, &format!("2026-10-{:02}T00:00:00Z", 1 + i % 9))
                })
                .collect();
            for chunk in rows.chunks(1000) {
                upsert(c, chunk, None)?;
            }
            snapshot(c)?;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn every_sort_pages_without_duplicates_or_gaps() {
        let s = mem();
        seed(&s, 10_000);
        s.with(|c| {
            for sort in [Sort::Author, Sort::Popular, Sort::Loved, Sort::Trending, Sort::Name, Sort::Recent] {
                let got = walk(c, sort, &Filter::default(), 173);
                assert_eq!(got.len(), 10_000, "{sort:?} count");
                let uniq: std::collections::HashSet<_> = got.iter().collect();
                assert_eq!(uniq.len(), 10_000, "{sort:?} duplicates");
                // the walk equals one big ordered query
                let one = walk(c, sort, &Filter::default(), 200);
                assert_eq!(got, one, "{sort:?} order differs by page size");
            }
            let f = Filter { author: Some("auth3".into()), ..Default::default() };
            let got = walk(c, Sort::Popular, &f, 7);
            assert!(!got.is_empty() && got.iter().all(|id| id.starts_with("Auth3/")));
            let dl: Vec<i64> = got.iter().map(|id| get_repo(c, id).unwrap().unwrap()["downloads_30d"].as_i64().unwrap()).collect();
            assert!(dl.windows(2).all(|w| w[0] >= w[1]), "popular is downloads desc");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn author_sort_groups_by_author_then_popularity_then_name() {
        let s = mem();
        s.with(|c| {
            upsert(c, &[row("big/b", 100, 1, "x"), row("big/a", 100, 1, "x"), row("big/c", 500, 0, "x"),
                        row("small/z", 50, 9, "x"), row("Mid/q", 300, 0, "x")], None)?;
            snapshot(c)?;
            let got = walk(c, Sort::Author, &Filter::default(), 2);
            assert_eq!(got, ["big/c", "big/a", "big/b", "Mid/q", "small/z"]);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn snapshot_bump_makes_old_cursors_stale_and_polls_dont_reorder() {
        let s = mem();
        seed(&s, 500);
        s.with(|c| {
            let p = page(c, Sort::Popular, &Filter::default(), 50, None)?.unwrap();
            let cur = p["next_cursor"].as_str().unwrap().to_string();
            // a poll changes live numbers only: the cursor stays valid and the order holds
            upsert(c, &[row("Auth1/Model-00001-GGUF", 999_999, 0, "2026-10-09T00:00:00Z")], None)?;
            assert!(page(c, Sort::Popular, &Filter::default(), 50, Some(&cur))?.is_ok());
            snapshot(c)?;
            assert_eq!(page(c, Sort::Popular, &Filter::default(), 50, Some(&cur))?, Err(PageErr::StaleCursor));
            // a cursor reused with other filters is stale too; garbage is a bad cursor
            let f = Filter { q: Some("x".into()), ..Default::default() };
            let fresh = page(c, Sort::Popular, &Filter::default(), 50, None)?.unwrap();
            let cur = fresh["next_cursor"].as_str().unwrap();
            assert_eq!(page(c, Sort::Popular, &f, 50, Some(cur))?, Err(PageErr::StaleCursor));
            assert_eq!(page(c, Sort::Name, &Filter::default(), 50, Some(cur))?, Err(PageErr::BadCursor));
            assert_eq!(page(c, Sort::Popular, &Filter::default(), 50, Some("!!"))?, Err(PageErr::BadCursor));
            // after the snapshot the polled number is the sort number
            let top = page(c, Sort::Popular, &Filter::default(), 1, None)?.unwrap();
            assert_eq!(top["data"][0]["id"], "Auth1/Model-00001-GGUF");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn sweep_marks_unseen_old_repos_deleted_and_refuses_truncated_sweeps() {
        let s = mem();
        s.with(|c| {
            let rows: Vec<ListRow> = (0..20).map(|i| row(&format!("a/m{i:02}"), i, 0, "2026-10-01T00:00:00Z")).collect();
            upsert(c, &rows, None)?;
            // sweep 1 sees all but m19; m18 was modified after the sweep started -> kept
            upsert(c, &rows[..18], Some(1))?;
            upsert(c, &[row("a/m18", 1, 0, "2026-10-09T12:00:00Z")], None)?;
            assert_eq!(finish_sweep(c, 1, "2026-10-09T00:00:00Z", 19)?, 1);
            assert!(get_repo(c, "a/m19")?.unwrap()["deleted_at"].is_string());
            assert!(get_repo(c, "a/m18")?.unwrap()["deleted_at"].is_null());
            // a sweep that saw only 5 of 19 live repos changes nothing
            assert!(finish_sweep(c, 2, "2026-10-10T00:00:00Z", 5).is_err());
            assert_eq!(stats(c)?["deleted"], 1);
            // a deleted repo that shows up again is live again
            upsert(c, &[row("a/m19", 1, 0, "2026-10-10T00:00:00Z")], None)?;
            assert!(get_repo(c, "A/M19")?.unwrap()["deleted_at"].is_null());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn authors_page() {
        let s = mem();
        seed(&s, 2_000);
        s.with(|c| {
            let mut all = Vec::new();
            let mut cur: Option<String> = None;
            loop {
                let p = authors(c, false, None, 5, cur.as_deref())?.unwrap();
                all.extend(p["data"].as_array().unwrap().iter().map(|a| (a["downloads_30d"].as_i64().unwrap(), a["author"].as_str().unwrap().to_string())));
                match p["next_cursor"].as_str() {
                    Some(n) => cur = Some(n.into()),
                    None => break,
                }
            }
            assert_eq!(all.len(), 37);
            assert!(all.windows(2).all(|w| w[0].0 >= w[1].0));
            Ok(())
        })
        .unwrap();
    }
}
