#!/usr/bin/env python3
"""Backfill hf-resolver's history.db from cfahlgren1/hub-stats (one full-Hub models.parquet per day).

Walks the dataset's git history NEWEST -> OLDEST, one snapshot per UTC day (the latest commit that
day), reads only the needed columns over HTTP range requests, keeps GGUF repos, and writes the same
tables hf-resolver's own nightly recording writes (src = 1). Days already present (ours, or done by
an earlier run) are skipped, so the job resumes after a crash or restart.

Daily downloads: walking backwards, the snapshot just processed (newer, N) is kept in memory; when
the next older snapshot (O) is read, N's per-repo `dl_day` = (N.dl_all - O.dl_all) / (N.day - O.day)
and N's per-author / per-arch / overall `dl_day` totals are filled in.

GGUF = library_name == 'gguf' in that snapshot, or the repo is in today's catalogue.

Run as the service's user so the database stays writable by the service:
  systemd-run --unit hf-resolver-backfill -p DynamicUser=yes -p User=hf-resolver \
    -p StateDirectory=hf-resolver -p MemoryMax=600M \
    /opt/hf-resolver/backfill/venv/bin/python /opt/hf-resolver/backfill/hubstats_backfill.py \
    --hist /var/lib/hf-resolver/history.db --cat /var/lib/hf-resolver/catalogue.db

Requires: pyarrow, requests. history.db must exist (hf-resolver creates it).
"""
import argparse
import datetime as dt
import json
import sqlite3
import sys
import time
import urllib.request

import tempfile

import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq

DATASET = "cfahlgren1/hub-stats"
HF = "https://huggingface.co"
UA = {"User-Agent": "hf-resolver-backfill/1"}
EPOCH = dt.date(1970, 1, 1)


def log(event, **kw):
    kw.update(event=event, ts=dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"))
    print(json.dumps(kw), flush=True)


def day_of(iso):
    return (dt.date.fromisoformat(iso[:10]) - EPOCH).days


def date_of(day):
    return (EPOCH + dt.timedelta(days=day)).isoformat()


def http_json(url):
    for attempt in range(8):
        try:
            with urllib.request.urlopen(urllib.request.Request(url, headers=UA), timeout=60) as r:
                return json.load(r), r.headers.get("link") or ""
        except Exception as e:  # noqa: BLE001
            wait = min(300, 5 * 2**attempt)
            log("http_retry", url=url[:120], err=str(e)[:200], wait_s=wait)
            time.sleep(wait)
    raise RuntimeError(f"giving up on {url}")


def snapshot_commits():
    """Newest-first list of (day, commit) for models.parquet uploads, latest commit per UTC day."""
    url, commits = f"{HF}/api/datasets/{DATASET}/commits/main?limit=1000", []
    while url:
        page, link = http_json(url)
        commits += page
        url = None
        for part in link.split(","):
            if 'rel="next"' in part:
                url = part.split(";")[0].strip()[1:-1]
    seen, out = set(), []
    for c in commits:  # API order: newest first
        if c.get("title") != "Upload models.parquet with huggingface_hub":
            continue
        d = day_of(c["date"])
        if d not in seen:
            seen.add(d)
            out.append((d, c["id"], c["date"]))
    return out


def read_snapshot(commit, gguf_ids, workdir):
    """-> (rows: list of (id_lc, id, dl30, dl_all, likes, trend), repos_in_snapshot, MB fetched).

    Range requests one after another are latency-bound (~380 per snapshot for the newest files), so:
    resolve the CDN redirect once, read the footer, then fetch every needed column chunk in parallel
    into a sparse local file at its real offset and let pyarrow read that file locally."""
    import concurrent.futures as cf
    import os
    import requests

    sess = requests.Session()
    sess.headers.update(UA)
    url = f"{HF}/datasets/{DATASET}/resolve/{commit}/models.parquet"
    r = sess.get(url, headers={"Range": "bytes=-65536"}, timeout=120, allow_redirects=True)
    r.raise_for_status()
    final = r.url
    size = int(r.headers["Content-Range"].rsplit("/", 1)[1])
    tail = r.content
    path = os.path.join(workdir, f"snap-{commit[:12]}.parquet")
    flen = int.from_bytes(tail[-8:-4], "little") + 8
    with open(path, "wb") as f:
        f.truncate(size)
        if flen > len(tail):  # big footer: fetch all of it
            tail = sess.get(final, headers={"Range": f"bytes={size - flen}-{size - 1}"}, timeout=120).content
        f.seek(size - len(tail))
        f.write(tail)
    try:
        md = pq.ParquetFile(path).metadata
        names = set(pq.ParquetFile(path).schema_arrow.names)
        cols = [c for c in ("id", "library_name", "downloads", "downloadsAllTime", "likes", "trendingScore") if c in names]
        ranges = []
        for g in range(md.num_row_groups):
            rg = md.row_group(g)
            for j in range(rg.num_columns):
                cc = rg.column(j)
                if cc.path_in_schema.split(".")[0] in cols:
                    start = cc.dictionary_page_offset if cc.has_dictionary_page and cc.dictionary_page_offset else cc.data_page_offset
                    ranges.append((start, start + cc.total_compressed_size))

        def fetch(rng):
            a, b = rng
            for attempt in range(6):
                try:
                    resp = sess.get(final, headers={"Range": f"bytes={a}-{b - 1}"}, timeout=180)
                    resp.raise_for_status()
                    if len(resp.content) != b - a:
                        raise IOError(f"short range {a}-{b}: {len(resp.content)}")
                    return a, resp.content
                except Exception:  # noqa: BLE001
                    if attempt == 5:
                        raise
                    time.sleep(2 * 2**attempt)

        mb = 0
        with open(path, "r+b") as f, cf.ThreadPoolExecutor(16) as ex:
            for fut in cf.as_completed([ex.submit(fetch, rg) for rg in ranges]):
                a, data = fut.result()  # written as each arrives: nothing piles up in memory
                f.seek(a)
                f.write(data)
                mb += len(data)
                del data

        pf = pq.ParquetFile(path)
        rows, repos = [], 0
        for g in range(md.num_row_groups):  # one row group at a time keeps memory flat
            t = pf.read_row_group(g, columns=cols)
            id_lc = pc.utf8_lower(t.column("id"))
            keep = pc.is_in(id_lc, value_set=gguf_ids)
            if "library_name" in cols:
                keep = pc.or_kleene(keep, pc.fill_null(pc.equal(t.column("library_name"), "gguf"), False))
            keep = pc.fill_null(keep, False)
            t = t.filter(keep)
            id_lc = id_lc.filter(keep)
            repos += t.num_rows

            def col(name):
                return t.column(name).to_pylist() if name in cols else [None] * t.num_rows

            for lc, rid, d30, dall, lk, tr in zip(id_lc.to_pylist(), col("id"), col("downloads"), col("downloadsAllTime"), col("likes"), col("trendingScore")):
                rows.append((lc, rid, int(d30 or 0), None if dall is None else int(dall), int(lk or 0), tr or None))
            del t, id_lc, keep
        return rows, repos, mb / 1e6
    finally:
        try:
            os.remove(path)
        except OSError:
            pass


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--hist", required=True)
    ap.add_argument("--cat", required=True)
    ap.add_argument("--limit", type=int, default=0, help="stop after N snapshots (0 = all)")
    ap.add_argument("--workdir", default=tempfile.gettempdir(), help="sparse scratch files (~80 MB real each)")
    a = ap.parse_args()

    db = sqlite3.connect(a.hist, timeout=120, isolation_level=None)
    db.execute("PRAGMA busy_timeout = 120000")
    db.execute("PRAGMA journal_mode = WAL")
    db.execute("PRAGMA cache_size = -65536")  # 64 MB page cache
    cat = sqlite3.connect(f"file:{a.cat}?mode=ro", uri=True, timeout=120)
    arch_of = {lc: (ar or "unknown").lower() for lc, ar in cat.execute("SELECT id_lc, arch FROM repo")}
    cat.close()
    gguf_ids = pa.array(list(arch_of.keys()), type=pa.string())
    rid_of = dict(db.execute("SELECT id_lc, rid FROM hrepo"))
    done = {d for (d,) in db.execute("SELECT day FROM hday")}
    log("start", catalogue_ids=len(arch_of), hrepo=len(rid_of), days_done=len(done))

    snaps = snapshot_commits()
    todo = [s for s in snaps if s[0] not in done]
    log("plan", snapshots=len(snaps), todo=len(todo), newest=date_of(snaps[0][0]), oldest=date_of(snaps[-1][0]))

    # the newest day already stored and older than everything still to do is "N" for the first O
    newer = None
    if todo:
        cand = [d for d in done if d > todo[0][0]]
        if cand:
            nd = min(cand)
            newer = {"day": nd, "dl_all": dict(db.execute("SELECT rid, dl_all FROM point WHERE day = ? AND dl_all IS NOT NULL", (nd,)))}
            log("newer_loaded", day=date_of(nd), rows=len(newer["dl_all"]))

    t_all, mb_all = time.time(), 0.0
    for i, (day, commit, cdate) in enumerate(todo):
        if a.limit and i >= a.limit:
            break
        if newer and newer["day"] <= day:
            newer = None  # a gap in "done" days: never pair across it
        t0 = time.time()
        for attempt in range(6):
            try:
                rows, repos, mb = read_snapshot(commit, gguf_ids, a.workdir)
                break
            except Exception as e:  # noqa: BLE001
                wait = min(600, 15 * 2**attempt)
                log("snapshot_retry", day=date_of(day), err=str(e)[:300], wait_s=wait)
                time.sleep(wait)
        else:
            log("snapshot_skipped", day=date_of(day), commit=commit)
            newer = None
            continue
        t_read = time.time() - t0

        db.execute("BEGIN IMMEDIATE")
        try:
            cur = db.cursor()
            # ids -> rid
            for lc, rid_text, *_ in rows:
                if lc not in rid_of:
                    cur.execute("INSERT OR IGNORE INTO hrepo (id_lc, id) VALUES (?, ?)", (lc, rid_text))
                    rid_of[lc] = cur.lastrowid or db.execute("SELECT rid FROM hrepo WHERE id_lc = ?", (lc,)).fetchone()[0]
            # this day's points (nonzero only), never over a row we recorded ourselves
            pts = [(rid_of[lc], day, d30, dall, lk, tr) for lc, _, d30, dall, lk, tr in rows if d30 or lk or (dall or 0)]
            pts.sort(key=lambda t: t[0])  # rid order = one sequential pass through this day's block
            cur.executemany(
                "INSERT OR IGNORE INTO point (rid, day, dl30, dl_all, dl_day, likes, trend, src) VALUES (?, ?, ?, ?, NULL, ?, ?, 1)", pts)
            # this day's totals (dl_day comes when the next older snapshot is read)
            agg = {}
            for lc, _, d30, dall, lk, tr in rows:
                author = lc.split("/", 1)[0]
                for key in (("author", author), ("arch", arch_of.get(lc, "unknown")), ("all", "*")):
                    s = agg.setdefault(key, [0, 0, 0])
                    s[0] += d30
                    s[1] += lk
                    s[2] += 1
            cur.executemany("INSERT OR REPLACE INTO agg (kind, key, day, dl30, dl_day, likes, repos) VALUES (?, ?, ?, ?, NULL, ?, ?)",
                            [(k, key, day, s[0], s[1], s[2]) for (k, key), s in agg.items()])
            # the newer day's daily downloads, now that we know this older day's cumulative counts
            filled = 0
            if newer:
                gap = newer["day"] - day
                old_all = {rid_of[lc]: dall for lc, _, _, dall, _, _ in rows if dall is not None}
                upd, by_key = [], {}
                for rid, n_all in newer["dl_all"].items():
                    o_all = old_all.get(rid)
                    if n_all is None or o_all is None:
                        continue
                    v = max(0, (n_all - o_all) // gap)
                    upd.append((v, rid, newer["day"]))
                    lc = newer["lc_of"].get(rid) if "lc_of" in newer else None
                    if lc is None:
                        continue
                    for key in (("author", lc.split("/", 1)[0]), ("arch", arch_of.get(lc, "unknown")), ("all", "*")):
                        by_key[key] = by_key.get(key, 0) + v
                upd.sort(key=lambda u: u[1])
                cur.executemany("UPDATE point SET dl_day = ? WHERE rid = ? AND day = ?", upd)
                filled = len(upd)
                if "lc_of" not in newer:
                    # N was loaded from the database (e.g. our own day): total its dl_day from the stored points
                    pairs = db.execute("SELECT p.rid, p.dl_day, h.id_lc FROM point p JOIN hrepo h ON h.rid = p.rid WHERE p.day = ? AND p.dl_day IS NOT NULL", (newer["day"],)).fetchall()
                    by_key = {}
                    for _, v, lc in pairs:
                        for key in (("author", lc.split("/", 1)[0]), ("arch", arch_of.get(lc, "unknown")), ("all", "*")):
                            by_key[key] = by_key.get(key, 0) + v
                cur.executemany("UPDATE agg SET dl_day = ? WHERE kind = ? AND key = ? AND day = ?",
                                [(v, k, key, newer["day"]) for (k, key), v in by_key.items()])
            cur.execute("INSERT OR REPLACE INTO hday (day, src, ref, repos, at) VALUES (?, 1, ?, ?, strftime('%Y-%m-%dT%H:%M:%SZ','now'))",
                        (day, commit, repos))
            db.execute("COMMIT")
        except BaseException:
            db.execute("ROLLBACK")
            raise

        newer = {"day": day, "dl_all": {rid_of[lc]: dall for lc, _, _, dall, _, _ in rows if dall is not None},
                 "lc_of": {rid_of[lc]: lc for lc, _, _, dall, _, _ in rows if dall is not None}}
        del rows
        pa.default_memory_pool().release_unused()
        mb_all += mb
        log("snapshot", n=i + 1, of=len(todo), day=date_of(day), repos=repos, points=len(pts), dl_day_filled=filled,
            mb=round(mb, 1), read_s=round(t_read, 1), total_s=round(time.time() - t0, 1),
            done_gb=round(mb_all / 1000, 2), elapsed_min=round((time.time() - t_all) / 60, 1))
    log("finished", gb=round(mb_all / 1000, 2), minutes=round((time.time() - t_all) / 60, 1))


if __name__ == "__main__":
    sys.exit(main())
