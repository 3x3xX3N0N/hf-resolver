"""Turn Browse item summaries into listing rows and run collection passes."""
from . import catalog, store


def _money(m) -> float | None:
    if not m or m.get("currency") != "USD":
        return None
    try:
        return float(m["value"])
    except (KeyError, ValueError):
        return None


def to_row(it: dict) -> dict | None:
    """Item summary -> listing row, or None if junk / unmatched / not USD."""
    title = it.get("title", "")
    model = catalog.classify(title)
    if model is None:
        return None
    price = _money(it.get("price"))
    if price is None or price <= 0:
        return None
    ships = [_money(o.get("shippingCost")) for o in it.get("shippingOptions", [])]
    ships = [s for s in ships if s is not None]
    ship = min(ships) if ships else None
    seller = it.get("seller") or {}
    return {
        "item_id": it["itemId"],
        "model": model,
        "cond": catalog.condition_bucket(it.get("conditionId")),
        "title": title,
        "price": price,
        "ship": ship,
        "total": round(price + (ship or 0), 2),
        "seller": seller.get("username"),
        "feedback": seller.get("feedbackScore"),
        "url": it.get("itemWebUrl"),
        "created": it.get("itemCreationDate"),
        "ends": it.get("itemEndDate"),
    }


def run_pass(db, browse, model: str, max_pages: int = 3) -> dict:
    """Search one model, upsert matching listings, retire vanished ones."""
    q = catalog.QUERIES[model]
    started = store.now()
    calls0 = browse.calls
    browse.truncated = False
    seen = kept = 0
    for it in browse.search(q, max_pages=max_pages):
        seen += 1
        row = to_row(it)
        # A search for "4070" also returns 4070 Ti cards; keep only the model we
        # searched for so every model's pass owns its own rows (needed by mark_gone).
        if row is None or row["model"] != model:
            continue
        store.upsert(db, row, started)
        kept += 1
    complete = not browse.truncated
    gone = store.mark_gone(db, model, started, store.now()) if complete else 0
    db.execute("INSERT INTO pass VALUES (?,?,?,?,?,?,?)",
               (model, started, store.now(), seen, kept, int(complete), browse.calls - calls0))
    db.commit()
    return {"model": model, "seen": seen, "kept": kept, "gone": gone,
            "complete": complete, "calls": browse.calls - calls0}
