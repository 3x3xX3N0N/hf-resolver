"""ebaygpu CLI.

  python -m ebaygpu.cli collect [--models rtx3090,p40] [--pages 3]
  python -m ebaygpu.cli rollup [--day YYYY-MM-DD]
  python -m ebaygpu.cli report [--days 30] [--cond used]
  python -m ebaygpu.cli export out.csv
"""
import argparse
import csv
import json
import os
import sys
from datetime import datetime, timedelta, timezone

from . import catalog, store

DB = os.environ.get("EBAYGPU_DB", "ebaygpu.db")
DAILY_CALL_BUDGET = int(os.environ.get("EBAYGPU_CALL_BUDGET", "4500"))  # quota is 5000


def calls_today(db) -> int:
    day = datetime.now(timezone.utc).strftime("%Y-%m-%d")
    return db.execute("SELECT COALESCE(SUM(calls),0) FROM pass WHERE started >= ?",
                      (day,)).fetchone()[0]


def cmd_collect(a, db):
    from .api import Browse
    from .collect import run_pass
    b = Browse()
    models = a.models.split(",") if a.models else [m for m, _q, _r in catalog.MODELS]
    used = calls_today(db)
    for m in models:
        if used + a.pages > DAILY_CALL_BUDGET:
            print(json.dumps({"stop": "daily call budget", "used": used}))
            break
        r = run_pass(db, b, m, max_pages=a.pages)
        used += r["calls"]
        print(json.dumps(r), flush=True)
    store.rollup(db, datetime.now(timezone.utc).strftime("%Y-%m-%d"))


def cmd_rollup(a, db):
    day = a.day or datetime.now(timezone.utc).strftime("%Y-%m-%d")
    print(store.rollup(db, day), "groups")


def cmd_report(a, db):
    since = (datetime.now(timezone.utc) - timedelta(days=a.days)).strftime("%Y-%m-%d")
    rows = db.execute(
        "SELECT model, MIN(median), MAX(median), "
        "(SELECT median FROM daily d2 WHERE d2.model=d.model AND d2.cond=d.cond ORDER BY day DESC LIMIT 1), "
        "SUM(sold_n) FROM daily d WHERE day >= ? AND cond = ? GROUP BY model ORDER BY model",
        (since, a.cond)).fetchall()
    print(f"{'model':<12} {'now':>8} {'low':>8} {'high':>8} {'$/GB':>7} {'sold':>5}")
    for model, lo, hi, cur, sold in rows:
        vram = catalog.VRAM_GB.get(model)
        per = f"{cur / vram:7.1f}" if cur and vram else "      -"
        print(f"{model:<12} {cur or 0:8.0f} {lo or 0:8.0f} {hi or 0:8.0f} {per} {sold or 0:5}")


def cmd_export(a, db):
    cur = db.execute("SELECT * FROM daily ORDER BY day, model, cond")
    with open(a.out, "w", newline="") as f:
        w = csv.writer(f)
        w.writerow([c[0] for c in cur.description])
        w.writerows(cur)
    print("wrote", a.out)


def main(argv=None):
    p = argparse.ArgumentParser(prog="ebaygpu")
    p.add_argument("--db", default=DB)
    s = p.add_subparsers(dest="cmd", required=True)
    c = s.add_parser("collect"); c.add_argument("--models"); c.add_argument("--pages", type=int, default=3)
    r = s.add_parser("rollup"); r.add_argument("--day")
    rp = s.add_parser("report"); rp.add_argument("--days", type=int, default=30); rp.add_argument("--cond", default="used")
    e = s.add_parser("export"); e.add_argument("out")
    a = p.parse_args(argv)
    db = store.connect(a.db)
    {"collect": cmd_collect, "rollup": cmd_rollup, "report": cmd_report, "export": cmd_export}[a.cmd](a, db)


if __name__ == "__main__":
    sys.exit(main())
