"""SQLite storage: one row per eBay listing, price changes, daily rollups."""
import sqlite3
import statistics
from datetime import datetime, timezone

SCHEMA = """
CREATE TABLE IF NOT EXISTS listing (
  item_id    TEXT PRIMARY KEY,
  model      TEXT NOT NULL,
  cond       TEXT NOT NULL,          -- new / refurb / used
  title      TEXT NOT NULL,
  price      REAL NOT NULL,          -- item price, USD
  ship       REAL,                   -- cheapest shipping, NULL if unknown/calculated
  total      REAL NOT NULL,          -- price + ship (ship NULL counts as 0)
  seller     TEXT,
  feedback   INTEGER,
  url        TEXT,
  created    TEXT,                   -- itemCreationDate from eBay
  ends       TEXT,                   -- itemEndDate if eBay gave one
  first_seen TEXT NOT NULL,
  last_seen  TEXT NOT NULL,
  gone_at    TEXT,                   -- set when it vanished from a complete pass
  likely_sold INTEGER DEFAULT 0      -- vanished before its end date
);
CREATE INDEX IF NOT EXISTS listing_model ON listing(model, last_seen);

CREATE TABLE IF NOT EXISTS price_change (
  item_id TEXT, at TEXT, old_total REAL, new_total REAL
);

CREATE TABLE IF NOT EXISTS pass (
  model TEXT, started TEXT, finished TEXT, seen INTEGER, kept INTEGER,
  complete INTEGER, calls INTEGER
);

CREATE TABLE IF NOT EXISTS daily (
  day TEXT, model TEXT, cond TEXT,
  n INTEGER, p25 REAL, median REAL, p75 REAL, min REAL,
  sold_n INTEGER, sold_median REAL,
  PRIMARY KEY (day, model, cond)
);
"""


def now() -> str:
    # Microseconds: mark_gone compares last_seen < pass start, so two passes
    # in the same second must still get distinct timestamps.
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%fZ")


def connect(path: str) -> sqlite3.Connection:
    db = sqlite3.connect(path)
    db.execute("PRAGMA journal_mode=WAL")
    db.executescript(SCHEMA)
    return db


def upsert(db, row: dict, ts: str) -> None:
    cur = db.execute("SELECT total FROM listing WHERE item_id=?", (row["item_id"],)).fetchone()
    if cur is None:
        db.execute(
            "INSERT INTO listing (item_id,model,cond,title,price,ship,total,seller,feedback,url,"
            "created,ends,first_seen,last_seen) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (row["item_id"], row["model"], row["cond"], row["title"], row["price"], row["ship"],
             row["total"], row["seller"], row["feedback"], row["url"], row["created"],
             row["ends"], ts, ts))
        return
    if abs(cur[0] - row["total"]) > 0.005:
        db.execute("INSERT INTO price_change VALUES (?,?,?,?)",
                   (row["item_id"], ts, cur[0], row["total"]))
    db.execute(
        "UPDATE listing SET price=?, ship=?, total=?, title=?, last_seen=?, gone_at=NULL, "
        "likely_sold=0 WHERE item_id=?",
        (row["price"], row["ship"], row["total"], row["title"], ts, row["item_id"]))


def mark_gone(db, model: str, pass_start: str, ts: str) -> int:
    """After a COMPLETE pass: listings of this model not seen since pass_start are gone.

    Gone before their end date (or with no end date, i.e. GTC) = likely sold.
    Only call this when the pass reached the end of the results, or truncated
    passes would mark the unseen tail as sold.
    """
    rows = db.execute(
        "SELECT item_id, ends FROM listing WHERE model=? AND gone_at IS NULL AND last_seen < ?",
        (model, pass_start)).fetchall()
    for item_id, ends in rows:
        sold = 1 if (ends is None or ends > ts) else 0
        db.execute("UPDATE listing SET gone_at=?, likely_sold=? WHERE item_id=?", (ts, sold, item_id))
    return len(rows)


def _q(vals, p):
    if len(vals) == 1:
        return vals[0]
    return statistics.quantiles(vals, n=100, method="inclusive")[p - 1]


def trim(vals: list[float]) -> list[float]:
    """Drop outliers outside 0.3x-3x the median (wrong-model, junk, scam prices)."""
    if len(vals) < 3:
        return vals
    m = statistics.median(vals)
    return [v for v in vals if 0.3 * m <= v <= 3 * m]


def rollup(db, day: str) -> int:
    """Write daily stats for `day` (YYYY-MM-DD) from listings live or sold that day."""
    lo, hi = f"{day}T00:00:00Z", f"{day}T23:59:59Z"
    groups: dict[tuple, dict] = {}
    for model, cond, total, last_seen, gone_at, sold in db.execute(
            "SELECT model, cond, total, last_seen, gone_at, likely_sold FROM listing "
            "WHERE first_seen <= ? AND (last_seen >= ? OR gone_at BETWEEN ? AND ?)",
            (hi, lo, lo, hi)):
        g = groups.setdefault((model, cond), {"live": [], "sold": []})
        if last_seen >= lo:
            g["live"].append(total)
        if gone_at and lo <= gone_at <= hi and sold:
            g["sold"].append(total)
    for (model, cond), g in groups.items():
        live = sorted(trim(g["live"]))
        sold = trim(g["sold"])
        if not live and not sold:
            continue
        db.execute(
            "INSERT OR REPLACE INTO daily VALUES (?,?,?,?,?,?,?,?,?,?)",
            (day, model, cond, len(live),
             _q(live, 25) if live else None, statistics.median(live) if live else None,
             _q(live, 75) if live else None, live[0] if live else None,
             len(sold), statistics.median(sold) if sold else None))
    db.commit()
    return len(groups)
