# hf-resolver

Our own copy of Hugging Face's GGUF catalogue (~210k repos), kept current and served in pages.
Standalone: not tied to any gateway, site or domain.

```
Hub listing ──pull (once)──► SQLite ◄──poll (every 5 min, newest changes)── Hub
                                 ◄──sweep (nightly, full list: downloads, deletions)── Hub
                                 └──► HTTP: /v1/library (paged), /v1/library/authors, /v1/library/{author}/{name}
```

## Run

```bash
cargo build --release
HFR_DB=data/catalogue.db ./target/release/hf-resolver serve   # first pull if needed, then poll + sweep forever
```

| command | does |
|---|---|
| `serve` | HTTP + sync loop. Set `HFR_SYNC=0` to serve without touching the Hub |
| `pull` | one full pull; resumes an interrupted one from the saved next-page URL |
| `poll` | newest changes back to the watermark (minus 15 min overlap) |
| `sweep` | full list without the gguf block: refresh popularity, mark deletions, snapshot |
| `stats` | counts + sync state |

As a service: `deploy/hf-resolver.service` (systemd, `Restart=always`, state in `/opt/hf-resolver/data`).
The first `serve` on an empty database does the full pull itself (~90 s, ~220 MB on disk).

`hub_total_file_size` is the Hub's `gguf.totalFileSize` passed through. It is **not** the size of all
quants together (the 9B Defiant-Fable repo reports 4.94 GB while its Q4_K_M alone is 6.98 GB); don't
size GPUs from it. The deep resolve will read real file sizes from the tree API.

Env: `HFR_DB` (hf-resolver.db), `HFR_BIND` (127.0.0.1:8095), `HF_ENDPOINT`, `HF_TOKEN` (optional,
higher rate limits), `HFR_POLL_S` (300), `HFR_SWEEP_H` (24).

## How it stays current

- **Pull**: `GET /api/models?filter=gguf&sort=lastModified&direction=-1&limit=1000&expand[]=…`,
  following `Link: rel="next"`. The watermark (newest `lastModified`) is taken before the walk, so
  anything changed during the walk is caught by the first poll. The next-page URL is saved after each
  page, so a crash resumes.
- **Poll**: same order, 100 per page, until rows are older than the watermark minus 15 min. The Hub
  changes ~800 GGUF repos a day, so a poll is usually one page (~0.25 s).
- **Sweep**: the full list without `gguf` (13x smaller: chat templates ride in it). Download counts
  change without `lastModified` moving, and the listing never shows deletions, so this pass handles
  both. A repo the sweep didn't see, last modified before the sweep began, gets `deleted_at`. A sweep
  that saw < 90 % of live repos refuses to mark anything (truncated listing guard). A deleted repo that
  reappears is live again.
- Hub webhooks only fire for repos/authors you watch, so they can't replace polling. They could be
  added later as a fast path for a few big authors.

## Front end

`GET /` serves `web/index.html` (compiled into the binary): promptcorn's model-library browser (served at promptcorn.com/models) in the Atrium
look (same tokens and fonts as `openwebui- rust or kotlin/mockups/chat-shell.html`). Sidebar
filters by architecture (`/v1/library/arches`) and author (paged, searchable); sort chips; search;
infinite scroll on `next_cursor`; a detail drawer with the model id, Hub facts and a link to the repo;
filters live in the URL so links can be shared. A `stale_cursor` (re-rank mid-scroll) restarts the list
with a notice. Repo names are user-supplied, so everything is rendered with `textContent`/escaping.

## History (popularity over time)

`history.db` (next to the catalogue, attaches it as `cat`): one row per repo per day (`point`:
30-day downloads, all-time downloads, daily downloads, likes, trending), daily totals per author /
architecture / everything (`agg`), the covered days (`hday`), and the top-500 movers (`gainer`).

- **Ours, from now on:** the first poll after each UTC midnight runs the sweep, which records the
  day (`record_day`: ~210k rows in 2–4 s). Listing fields include `downloadsAllTime`, so daily
  downloads come from our own counts.
- **Backfill, the past:** `backfill/hubstats_backfill.py` walks `cfahlgren1/hub-stats` (a full-Hub
  `models.parquet` almost every day since 2024-07-29, Apache-2.0) newest → oldest, reads only the
  needed column chunks (parallel range requests into a sparse local file, ~80 MB per snapshot), keeps
  GGUF repos, and writes the same tables (`src = 1`). Resumable; never overwrites our own days.
  Coverage: likes + 30-day downloads from 2024-07-29, trending from 2024-09-30, daily downloads
  (`downloadsAllTime` differences) from 2025-02-27; gaps where the dataset has none.
- Tables are clustered **day first**. Each snapshot touches nearly every repo, so a repo-first key
  rewrote every page per snapshot (write time grew 5 s → 25 s and would have kept growing); day-first
  each snapshot is one contiguous block. Reads walk `hday` and seek `(day, rid)`.
- Gainers are rebuilt after each recording and whenever new days arrive (the poller notices).

Routes: `/v1/history/coverage`, `/v1/history/days`, `/v1/history/all`, `/v1/history/author/{author}`,
`/v1/history/arch/{arch}`, `/v1/history/repo/{author}/{name}`,
`/v1/history/top?date=YYYY-MM-DD&metric=trending|downloads_day|downloads_30d|likes|rising&author=&arch=&q=&limit=`
(the ranking as it stood that day; a date without a snapshot snaps to the covered day before it;
`rising` = downloads gained in the 7 days up to it; answer carries `date`, `prev`, `next`),
`/v1/gainers?metric=downloads|likes&window=1|7|30&limit=` (from/to dates in the answer).
Page: trend panel (all / author / arch), a Rising view, a history chart in the drawer, and
"On a date" (`?view=past&date=&pm=`): date picker, ←/→ day steps, a slider over covered days;
clicking any point on the trend chart opens that day.

## Paging

`GET /v1/library?sort=author|popular|loved|trending|name|recent&author=&q=&arch=&licence=&open=true&limit=50&cursor=`
→ `{object:"list", data:[…], next_cursor, snapshot}`. `GET /v1/library/authors?sort=popular|name&q=&limit=&cursor=`.

- Keyset paging (no OFFSET). Every order ends in the unique `id`, so pages never shuffle.
- `author` = author's total downloads desc, author A–Z, then downloads desc, likes desc, name A–Z.
- Popularity has a live copy (written by polls) and a sort copy (changed only by a snapshot, after
  the pull and each sweep). A cursor carries its snapshot; after a re-rank it answers
  `400 stale_cursor` (start again from page 1), so a walk never sees duplicates or gaps. Filters
  are in the cursor too: reusing it with other filters is also `stale_cursor`.

## Not built yet

The per-model deep resolve (file tree, quant pick, GGUF header → GPU class + context, hash pin,
refusals) and anything that launches a pod. Spec: `docs/library.md` (from the verdantbloom draft).

## Test

`cargo test`: listing parsing (incl. junk metadata), Link header, timestamp math, and the store: 10k
rows walked in every sort order (no dup / no gap, same result at any page size), author grouping,
stale cursors, deletion marking with the truncation guard.
