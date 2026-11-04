# contract: model library (resolver + paged catalogue)   — status: DRAFT (2026-10-09, paper only)

Lets a customer pour **any GGUF on Hugging Face by name** without us listing 210 192 repos. Nothing
here is served yet; TODO section B builds it. When built, the new routes and error codes are added
to `customer-api.md` (add-only, v1 stays frozen) and the podctl side to `worker-env.md`.

Three shelves:

| shelf | what | how it gets there |
|---|---|---|
| `house` | named taps in `taps.json` (`qwen38-27b` …), priced per `levels.md` | by hand, as today |
| `library` | resolved **and** passed a test pour; measured cold start + tok/s | resolver + test pour, or N clean customer pours |
| `open` | resolved, never poured cleanly yet ("bring your own bottle") | first request or `POST /v1/library/resolve` |

The catalogue only ever holds rows we have resolved (crawled authors + on-demand). It never mirrors
all of Hugging Face; an unresolved repo is one paste away.

## 1. Who writes it, who reads it

| piece | writer | reader |
|---|---|---|
| table `library.model` (Postgres, db `litellm`, own schema beside `gate` + `ledger`) | resolver (vbgate, `host/gateway/src/library.rs`, planned) and crawler (`host/library/crawl.py`, planned) | vbgate catalogue routes, podctl (tap spec), site-api (catalogue page) |
| `GET /v1/library…` routes (§4) | vbgate | customers, site, Hermes |
| library tap spec (§6) | `library.model` row | podctl `_spec()` → worker env |

## 2. Model ids

Customer-facing id = **`<author>/<repo>:<quant>`**, e.g.
`DavidAU/Qwen3.5-9B-The-Defiant-Fable-Uncensored-Heretic-NEO-IMATRIX-MAX-MTP-GGUF:Q4_K_M`
(same shape as llama.cpp `-hf` and Ollama `hf.co/…`).

- `:quant` is optional. Without it the resolver walks the ladder `Q4_K_M → Q4_K_S → IQ4_XS → Q4_0 →
  Q5_K_M → Q6_K → Q8_0` and answers with the quant it picked. The canonical id always carries it.
- Case-insensitive on the way in; the canonical id uses Hugging Face's casing.
- House taps keep their plain names (`qwen38-27b`). A name without `/` is never sent to the resolver.
- Internal tap key (podctl leases, pod names `vbctl-<key>-…`) = **`lib-` + first 12 hex of the
  weights' Xet hash**. Content-addressed: two repos with the same bytes share pods and stats.

## 3. Resolver

Runs in vbgate on a chat request whose `model` contains `/`, and on `POST /v1/library/resolve`.
Resolving never launches a pod.

1. Cached row (status not `blocked`, `refreshed_at` < 24 h) → use it.
2. Hugging Face API: repo metadata (licence, gated, popularity) + file tree. Pick the quant.
3. GGUF header (Range GET, the `tapfit.py` method): architecture, layers, KV geometry, trained
   context → **class** = smallest of 24/48/80 where weights + KV(level's max context) fit.
4. Refusal checks, in this order (first hit wins, row stored with `status: blocked`, `reason`):

   | reason | when |
   |---|---|
   | `no_gguf` | repo has no `.gguf` (safetensors-only, EXL2, …) or not the asked quant |
   | `sharded` | file is `-0000N-of-0000M.gguf` (worker fetches one file; lifted later) |
   | `arch` | architecture not in the worker build's table (list published per worker pin) |
   | `too_big` | does not fit class 80 at 8 192 context |
   | `gated` | gated repo our HF account has not accepted |
   | `licence` | licence tag not on the allow-list (§7) |
   | `blocked` | operator block list (by repo, author or hash) |

5. Pin: store `xet_hash` + `size_bytes`. A row is never re-pointed: if the upstream file changes,
   the refresh writes a **new** row (new internal key) and marks the old one `superseded`. Every
   pour answers `X-VB-Model-Hash: <xet hash>` so a customer can see which bytes they got.

The resolver sends Hugging Face repo ids only. No request text ever leaves for the resolver
(RULES.md rule 6).

## 4. Catalogue routes (paged, never the whole list)

| route | answer |
|---|---|
| `GET /v1/library` | one page of models (§4.1) |
| `GET /v1/library/authors` | one page of authors with totals (§4.2) |
| `GET /v1/library/{author}/{repo}[:{quant}]` | one row (§5), resolving it if needed |
| `POST /v1/library/resolve {model}` | the row, or the refusal; never launches a pod |

`/v1/models` is unchanged (house taps this key may pour). The library has its own routes so
OpenAI clients and the Hermes picker don't receive thousands of ids.

### 4.1 `GET /v1/library` query

| param | default | meaning |
|---|---|---|
| `sort` | `author` | `author` · `popular` · `loved` · `trending` · `name` (§4.3) |
| `author` | — | only this author (case-insensitive) |
| `q` | — | substring match on `author/repo`, case-insensitive |
| `shelf` | `library` | `house` · `library` · `open` · `all` (comma list allowed) |
| `class` | — | `24` · `48` · `80` |
| `vision` | — | `true` = has an mmproj |
| `limit` | 50 | 1..200 |
| `cursor` | — | opaque, from the previous page's `next_cursor` |

Answer: `{object:"list", data:[row…], next_cursor: string|null, snapshot: "YYYY-MM-DD"}`.
`next_cursor: null` = last page.

### 4.2 `GET /v1/library/authors`

Query: `sort` = `popular` (default, `author_downloads_30d` desc) or `name`; `q`, `shelf`, `limit`,
`cursor` as above. Answer rows: `{author, models, models_listed, downloads_30d, likes}`.
The usual "author → their models" browse = this route, then `/v1/library?author=X&sort=popular`.

### 4.3 Sort orders (exact; every order ends in a unique key so pages never shuffle)

| `sort` | ORDER BY |
|---|---|
| `author` | `author_downloads_30d DESC, lower(author), downloads_30d DESC, likes DESC, lower(repo), quant` |
| `popular` | `downloads_30d DESC, likes DESC, lower(author), lower(repo), quant` |
| `loved` | `likes DESC, downloads_30d DESC, lower(author), lower(repo), quant` |
| `trending` | `trending DESC, downloads_30d DESC, lower(author), lower(repo), quant` |
| `name` | `lower(author), lower(repo), quant` |

When more than one shelf is asked for (`shelf=all` or a list), every order is prefixed by
`shelf_rank` (house 0, library 1, open 2), so tested models always come before untested ones.

### 4.4 Paging rules

- **Keyset, not OFFSET.** The cursor encodes `{sort, filters hash, snapshot, last row's sort tuple}`;
  the next page is `WHERE (sort tuple) > (cursor tuple)` on an index per sort order.
- Popularity columns (`downloads_30d`, `likes`, `trending`, `author_downloads_30d`) change **only**
  in the crawler's nightly batch, which bumps `snapshot`. A cursor from an older snapshot, or used
  with different filters, answers **400 `stale_cursor`** (start again from page 1). This is what
  stops duplicates and gaps across pages.
- Rows resolved on demand between batches appear with zero popularity until the next batch.

## 5. The row

| field | type | example / meaning |
|---|---|---|
| `id` | string | canonical `author/repo:quant` |
| `author`, `repo`, `quant`, `file` | string | `file` = path inside the repo |
| `size_bytes` | int | weights file size |
| `xet_hash` | hex string | content pin (§3.5) |
| `arch` | string | GGUF `general.architecture`, e.g. `qwen35` |
| `params` | int\|null | total parameters, from Hugging Face |
| `class` | `"24"`\|`"48"`\|`"80"` | smallest GPU class it fits |
| `context_max` | int | largest context we will serve on that class |
| `vision` | bool | an mmproj was found and pinned |
| `licence` | string | Hugging Face licence tag, as given |
| `shelf` | `house`\|`library`\|`open` | |
| `status` | `resolved`\|`tested`\|`listed`\|`failed`\|`blocked`\|`superseded` | |
| `reason` | string\|null | refusal or failure reason (§3.4, or a worker fault name) |
| `downloads_30d`, `likes`, `trending` | int / int / number | Hugging Face's figures at `snapshot` |
| `stats` | object | `{pours, failed_pours, cold_start_p50_s, tok_s_p50, last_poured_at}`: counts and timings only |
| `resolved_at`, `refreshed_at` | RFC 3339 | |

`author_downloads_30d` is stored per row (the author total at `snapshot`) for the `author` sort,
not returned.

## 6. podctl side (library tap spec)

A library row becomes a podctl tap with the internal key from §2 and this env (all existing names
in `worker-env.md` except the new optional `WEIGHTS_REPO_TYPE`, which `fetch_weights.py` already
reads):

| worker env | from |
|---|---|
| `WEIGHTS_REPO_TYPE` | `model` (unset = `bucket`, today's behaviour) |
| `WEIGHTS_BUCKET` | `author/repo` |
| `WEIGHTS_PATH` | `file` |
| `WEIGHTS_XET_HASH`, `WEIGHTS_SIZE` | `xet_hash`, `size_bytes` (always pinned: `VB_REQUIRE_PIN=1` holds) |
| `WEIGHTS_MMPROJ_*` | the pinned mmproj, when `vision` |
| `KCPP_ARGS` | per-arch template + `--contextsize context_max`, `--quiet` (rule 6) |

podctl caps: a **global** ceiling on pods running at once and on summed $/h, across all taps
(missing today; library taps are not enabled until it exists). Library taps: `max_replicas 1`,
`queue_depth` default.

## 7. Policy hooks (values are operator decisions, D-6)

- **Licence allow-list** (initial proposal): `apache-2.0`, `mit`, `llama3`/`llama3.1`/`llama3.2`/
  `llama3.3`/`llama4`, `gemma`, `qwen`, `deepseek`, `openrail`. Everything else, including
  `cc-by-nc-*` and `other`, is `blocked: licence` until reviewed.
- **Who may pour `open` / `library` rows**, and the price: per GPU class (ledgers `gpu_ms_24/48/80`
  already exist), plus the cold-start charge (`X-VB-Cold-Ms`). Walk-In: warm-only, as today.
- **A pour that fails to load is free**: hold voided, the row gets `failed_pours += 1`; at 3
  failures with the same worker fault it becomes `failed`.
- **Promotion**: `open → library` after a test pour or 5 clean customer pours.
- **Marketing** (S-7): the catalogue shows repo names as they are and adds no descriptive copy.
  The catalogue page is served dynamically, so `web/check.py`'s banned-word scan does not run over
  repo names; any static page that lists repo ids must exempt them explicitly.

## 8. Version and compatibility

v1 when frozen. Rows and route answers only gain fields; readers ignore unknown fields. A cursor is
opaque: clients must not parse it. Changing a sort order's keys is a v2.

## 9. How it's checked

None yet. Planned (TODO B):
- resolver unit tests against recorded Hugging Face API + GGUF header fixtures, one per refusal;
- paging test: walk every sort order over a fixture table of 10 000 rows, assert no duplicate and
  no gap, then bump `snapshot` mid-walk and assert `stale_cursor`;
- podctl test (fake driver) that a library row produces exactly the §6 env, pinned;
- live: one 24-class `open` pour end to end through `api.`, settled and booked.
