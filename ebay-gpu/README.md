# ebay-gpu

Tracks used/new GPU prices on eBay over time through the official Browse API
(no scraping). It lives in hf-resolver as a side section and shares nothing with
the Rust service: stdlib Python plus SQLite.

## How it works

1. `catalog.py` lists ~50 models (search query, title regex, VRAM). The order
   matters: specific names (4070 Ti Super) come before general ones (4070).
   Titles matching `JUNK` (for parts, water block, laptop, lot of, prebuilt PC
   and so on) are dropped.
2. `collect` searches each model in category 27386 (fixed-price, US) and keeps
   one row per eBay item id. Price changes go to `price_change`.
3. When a pass reaches the end of the results, listings of that model that
   weren't seen are marked `gone_at`. Gone before the end date (or Good 'Til
   Cancelled) = `likely_sold`, priced at the last total we saw. That's the
   estimate of sold prices that Browse can't give directly. Truncated passes
   never mark anything gone.
4. `rollup` writes `daily` (per day, model and condition): live listing count,
   p25/median/p75/min of price plus shipping, then the likely-sold count and
   median. Outliers outside 0.3-3x the median are trimmed first.

## Quota

Browse allows 5,000 calls a day. A full pass is about 50 models x 1-3 pages,
roughly 100-150 calls, so 4 passes a day uses about 600. `collect` stops at
`EBAYGPU_CALL_BUDGET` (default 4500, counted from the `pass` table).

## Use

    export EBAY_CLIENT_ID=... EBAY_CLIENT_SECRET=...     # production keyset, developer.ebay.com
    cd ebay-gpu
    python3 -m ebaygpu.cli collect --models rtx3090,p40   # try a couple first
    python3 -m ebaygpu.cli collect                        # all models
    python3 -m ebaygpu.cli report --days 30 --cond used
    python3 -m ebaygpu.cli export daily.csv
    python3 -m unittest discover -s tests                 # offline, no keys

## Deploy (not done yet)

`deploy/ebay-gpu.{service,timer}`: copy `ebaygpu/` to `/opt/ebay-gpu/`, put
the keys in `/etc/ebay-gpu.env` (mode 600), then enable the timer. It runs at
:17 every 6 h, and the DB lives at `/var/lib/ebay-gpu/ebaygpu.db`.

## To do

- Apply for Marketplace Insights (real sold prices) and swap it in for the
  likely-sold estimate if eBay grants it.
- Show the `daily` series on the promptcorn GPU page next to the rental prices
  from pricewatch.
- Add EBAY_GB/EBAY_DE marketplaces (`Browse(marketplace=...)`, currency handling).
- Review rows that get dropped (keep a sample of unmatched titles) to tune the regexes.
