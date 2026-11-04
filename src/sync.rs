//! Keeping the catalogue current.
//!
//! - `pull`  once: every GGUF repo, newest change first, with the gguf block. Resumable: the next-page
//!   URL is saved after every page, so a crash continues where it stopped.
//! - `poll`  every few minutes: newest changes until we reach the watermark (minus an overlap), with
//!   the gguf block. ~800 repos change per day, so a poll is usually one small page.
//! - `sweep` nightly: the full list without the gguf block (13x smaller). Refreshes download counts
//!   (they change without `lastModified` moving), marks repos that disappeared, then snapshots.
use crate::hf::{Hub, Order};
use crate::log;
use crate::store::{self, Store, meta_get, meta_set};
use serde_json::json;
use std::time::{Duration, Instant};

/// Re-read this much before the watermark: listing order and commit times are not perfectly aligned.
const OVERLAP_S: i64 = 15 * 60;
const POLL_PAGE: u32 = 100;
const PULL_PAGE: u32 = 1000;

fn ts_minus(ts: &str, secs: i64) -> String {
    // RFC 3339 arithmetic by SQLite, keeping the Hub's millisecond format so string order = time order
    let c = rusqlite::Connection::open_in_memory().unwrap();
    c.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1, ?2)",
        rusqlite::params![ts, format!("-{secs} seconds")],
        |r| r.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
    .unwrap_or_default()
}

fn utc_now() -> String {
    ts_minus("now", 0)
}

pub async fn pull(hub: &Hub, st: &Store) -> anyhow::Result<()> {
    let resume = st.run(|c| Ok(meta_get(c, "pull_next")?)).await?;
    let mut url = match resume {
        Some(u) => {
            log("pull_resume", json!({}));
            u
        }
        None => {
            // the watermark is taken BEFORE the walk: anything modified during the walk is newer and
            // the first poll picks it up
            let first = hub.page(&hub.first_url(Order::LastModified, false, 1)).await?;
            let wm = first.rows.first().and_then(|r| r.last_modified.clone()).unwrap_or_default();
            st.run(move |c| {
                meta_set(c, "pull_started_at", &utc_now())?;
                meta_set(c, "watermark", &wm)?;
                Ok(())
            })
            .await?;
            hub.first_url(Order::LastModified, true, PULL_PAGE)
        }
    };
    let t0 = Instant::now();
    let mut pages = 0u32;
    loop {
        let p = hub.page(&url).await?;
        let n = p.rows.len();
        let next = p.next.clone();
        let saved = next.clone();
        st.run(move |c| {
            store::upsert(c, &p.rows, None)?;
            match &saved {
                Some(u) => meta_set(c, "pull_next", u)?,
                None => {
                    c.execute("DELETE FROM meta WHERE k = 'pull_next'", [])?;
                }
            }
            Ok(())
        })
        .await?;
        pages += 1;
        if pages % 10 == 0 || next.is_none() {
            let total = st.run(|c| Ok(c.query_row("SELECT count(*) FROM repo", [], |r| r.get::<_, i64>(0))?)).await?;
            log("pull_progress", json!({"pages": pages, "last_page_rows": n, "repos": total, "elapsed_s": t0.elapsed().as_secs()}));
        }
        match next {
            Some(u) => url = u,
            None => break,
        }
    }
    let snap = st
        .run(|c| {
            let n = store::snapshot(c)?;
            meta_set(c, "pulled_at", &utc_now())?;
            meta_set(c, "last_sweep_at", &utc_now())?; // a full pull is as good as a sweep
            Ok(n)
        })
        .await?;
    log("pull_done", json!({"pages": pages, "elapsed_s": t0.elapsed().as_secs(), "snapshot": snap}));
    Ok(())
}

/// Newest changes back to the watermark. Returns rows written.
pub async fn poll(hub: &Hub, st: &Store) -> anyhow::Result<usize> {
    let wm = st.run(|c| Ok(meta_get(c, "watermark")?.unwrap_or_default())).await?;
    let stop = if wm.is_empty() { String::new() } else { ts_minus(&wm, OVERLAP_S) };
    let mut url = hub.first_url(Order::LastModified, true, POLL_PAGE);
    let (mut written, mut newest, mut pages) = (0usize, wm.clone(), 0u32);
    loop {
        let p = hub.page(&url).await?;
        pages += 1;
        let keep: Vec<_> = p.rows.into_iter().filter(|r| r.last_modified.as_deref().unwrap_or("") >= stop.as_str()).collect();
        let reached = keep.len() < POLL_PAGE as usize;
        if let Some(m) = keep.iter().filter_map(|r| r.last_modified.clone()).max() {
            if m > newest {
                newest = m;
            }
        }
        written += keep.len();
        st.run(move |c| store::upsert(c, &keep, None)).await?;
        match p.next {
            Some(u) if !reached && pages < 2000 => url = u,
            _ => break,
        }
    }
    let n = written;
    st.run(move |c| {
        meta_set(c, "watermark", &newest)?;
        meta_set(c, "last_poll_at", &utc_now())?;
        meta_set(c, "last_poll_rows", &n.to_string())?;
        Ok(())
    })
    .await?;
    Ok(written)
}

/// Full list without the gguf block; marks deletions; snapshots popularity; records today's
/// history point for every repo (when a history store is given).
pub async fn sweep(hub: &Hub, st: &Store, hist: Option<&Store>) -> anyhow::Result<()> {
    let started = utc_now();
    let id = st.run(|c| Ok(meta_get(c, "sweep_no")?.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0) + 1)).await?;
    let t0 = Instant::now();
    let mut url = hub.first_url(Order::LastModified, false, PULL_PAGE);
    let mut seen = 0usize;
    loop {
        let p = hub.page(&url).await?;
        seen += p.rows.len();
        let rows = p.rows;
        st.run(move |c| store::upsert(c, &rows, Some(id))).await?;
        match p.next {
            Some(u) => url = u,
            None => break,
        }
    }
    let (gone, snap) = st
        .run(move |c| {
            let gone = store::finish_sweep(c, id, &started, seen)?;
            let snap = store::snapshot(c)?;
            meta_set(c, "sweep_no", &id.to_string())?;
            meta_set(c, "last_sweep_at", &utc_now())?;
            meta_set(c, "last_sweep_seen", &seen.to_string())?;
            Ok((gone, snap))
        })
        .await?;
    log("sweep_done", json!({"sweep": id, "seen": seen, "deleted": gone, "snapshot": snap, "elapsed_s": t0.elapsed().as_secs()}));
    if let Some(h) = hist {
        let t1 = Instant::now();
        let r = h.run(|c| crate::history::record_day(c, None)).await?;
        log("history_recorded", json!({"result": r, "elapsed_s": t1.elapsed().as_secs()}));
    }
    Ok(())
}

/// The long-running loop behind `serve`: finish/run the first pull, then poll, and sweep when due.
pub async fn run_forever(hub: Hub, st: Store, hist: Store, poll_every: Duration, sweep_every: Duration) {
    loop {
        let pulled = st.run(|c| Ok(meta_get(c, "pulled_at")?.is_some())).await.unwrap_or(false);
        if pulled {
            break;
        }
        if let Err(e) = pull(&hub, &st).await {
            log("pull_error", json!({"err": e.to_string()}));
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    }
    let mut last_attempt: Option<std::time::Instant> = None;
    let mut days_seen = -1i64;
    loop {
        match poll(&hub, &st).await {
            Ok(n) => log("poll", json!({"rows": n})),
            Err(e) => log("poll_error", json!({"err": e.to_string()})),
        }
        // days arriving from the backfill (another process) re-rank the gainers here
        let days = hist.run(|c| Ok(c.query_row("SELECT count(*) FROM hday", [], |r| r.get::<_, i64>(0))?)).await.unwrap_or(days_seen);
        if days != days_seen {
            match hist.run(|c| crate::history::rebuild_gainers(c)).await {
                Ok(n) => {
                    days_seen = days;
                    log("gainers", json!({"rows": n, "days": days}));
                }
                Err(e) => log("gainers_error", json!({"err": e.to_string()})),
            }
        }
        // one history point per UTC day: sweep as soon as today has none (first poll after midnight),
        // or when the last sweep is older than sweep_every. A failed sweep waits 30 min to retry.
        let stale = st
            .run(move |c| {
                let last = meta_get(c, "last_sweep_at")?.unwrap_or_default();
                Ok(last.is_empty() || last < ts_minus("now", sweep_every.as_secs() as i64))
            })
            .await
            .unwrap_or(false);
        let today_missing = hist
            .run(|c| {
                let d = crate::history::today(c)?;
                Ok(c.query_row("SELECT count(*) FROM hday WHERE day = ?1 AND src = 0", [d], |r| r.get::<_, i64>(0))? == 0)
            })
            .await
            .unwrap_or(false);
        let cooled = last_attempt.is_none_or(|t| t.elapsed() > Duration::from_secs(1800));
        if (stale || today_missing) && cooled {
            last_attempt = Some(std::time::Instant::now());
            if let Err(e) = sweep(&hub, &st, Some(&hist)).await {
                log("sweep_error", json!({"err": e.to_string()}));
            }
        }
        tokio::time::sleep(poll_every).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_keep_the_hub_format_so_strings_compare_as_times() {
        assert_eq!(ts_minus("2026-10-09T19:14:30.000Z", 900), "2026-10-09T18:59:30.000Z");
        assert_eq!(ts_minus("2026-10-01T00:05:00.000Z", 600), "2026-09-30T23:55:00.000Z");
        assert!(ts_minus("2026-10-09T19:14:30.000Z", 1).as_str() < "2026-10-09T19:14:30.000Z");
        assert!(utc_now().ends_with('Z') && utc_now().len() == 24);
    }
}
