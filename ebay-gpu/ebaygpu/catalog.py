"""GPU model list and title -> model classifier.

Rules are checked in order; the first match wins, so put specific names
(4070 Ti Super) before general ones (4070). A title that hits JUNK is dropped.
"""
import re

# (model id, search query, title regex). Query is what we send to Browse.
MODELS = [
    # --- NVIDIA consumer, Blackwell ---
    ("rtx5090", "rtx 5090", r"\b5090\b"),
    ("rtx5080", "rtx 5080", r"\b5080\b"),
    ("rtx5070ti", "rtx 5070 ti", r"\b5070\s*ti\b"),
    ("rtx5070", "rtx 5070", r"\b5070\b"),
    ("rtx5060ti", "rtx 5060 ti", r"\b5060\s*ti\b"),
    # --- Ada ---
    ("rtx4090", "rtx 4090", r"\b4090\b"),
    ("rtx4080s", "rtx 4080 super", r"\b4080\s*super\b"),
    ("rtx4080", "rtx 4080", r"\b4080\b"),
    ("rtx4070tis", "rtx 4070 ti super", r"\b4070\s*ti\s*super\b"),
    ("rtx4070ti", "rtx 4070 ti", r"\b4070\s*ti\b"),
    ("rtx4070s", "rtx 4070 super", r"\b4070\s*super\b"),
    ("rtx4070", "rtx 4070", r"\b4070\b"),
    ("rtx4060ti16", "rtx 4060 ti 16gb", r"\b4060\s*ti\b.*\b16\s*gb\b"),
    ("rtx4060ti", "rtx 4060 ti", r"\b4060\s*ti\b"),
    ("rtx4060", "rtx 4060", r"\b4060\b"),
    # --- Ampere ---
    ("rtx3090ti", "rtx 3090 ti", r"\b3090\s*ti\b"),
    ("rtx3090", "rtx 3090", r"\b3090\b"),
    ("rtx3080ti", "rtx 3080 ti", r"\b3080\s*ti\b"),
    ("rtx3080_12", "rtx 3080 12gb", r"\b3080\b.*\b12\s*gb\b"),
    ("rtx3080", "rtx 3080", r"\b3080\b"),
    ("rtx3070ti", "rtx 3070 ti", r"\b3070\s*ti\b"),
    ("rtx3070", "rtx 3070", r"\b3070\b"),
    ("rtx3060ti", "rtx 3060 ti", r"\b3060\s*ti\b"),
    ("rtx3060", "rtx 3060 12gb", r"\b3060\b"),
    # --- workstation ---
    ("rtx6000ada", "rtx 6000 ada", r"\b6000\s*ada\b"),
    ("rtxa6000", "rtx a6000", r"\ba6000\b"),
    ("rtxa5000", "rtx a5000", r"\ba5000\b"),
    ("rtxa4000", "rtx a4000", r"\ba4000\b"),
    # --- datacenter ---
    ("h100", "nvidia h100", r"\bh100\b"),
    ("a100_80", "nvidia a100 80gb", r"\ba100\b.*\b80\s*gb\b"),
    ("a100_40", "nvidia a100 40gb", r"\ba100\b"),
    ("l40s", "nvidia l40s", r"\bl40s\b"),
    ("l4", "nvidia l4 24gb", r"\bl4\b"),
    ("a40", "nvidia a40", r"\ba40\b"),
    ("v100_32", "tesla v100 32gb", r"\bv100\b.*\b32\s*gb\b"),
    ("v100_16", "tesla v100 16gb", r"\bv100\b"),
    ("p40", "tesla p40", r"\bp40\b"),
    ("p100", "tesla p100", r"\bp100\b"),
    ("mi50", "amd mi50", r"\bmi50\b"),
    ("mi100", "amd mi100", r"\bmi100\b"),
    # --- AMD consumer ---
    ("rx9070xt", "rx 9070 xt", r"\b9070\s*xt\b"),
    ("rx9070", "rx 9070", r"\b9070\b"),
    ("rx7900xtx", "rx 7900 xtx", r"\b7900\s*xtx\b"),
    ("rx7900xt", "rx 7900 xt", r"\b7900\s*xt\b"),
    ("rx7800xt", "rx 7800 xt", r"\b7800\s*xt\b"),
    ("rx6900xt", "rx 6900 xt", r"\b6900\s*xt\b"),
    ("rx6800xt", "rx 6800 xt", r"\b6800\s*xt\b"),
    ("rx6800", "rx 6800", r"\b6800\b"),
    # --- Intel ---
    ("arcb580", "intel arc b580", r"\bb580\b"),
    ("arca770", "intel arc a770", r"\ba770\b"),
]

VRAM_GB = {
    "rtx5090": 32, "rtx5080": 16, "rtx5070ti": 16, "rtx5070": 12, "rtx5060ti": 16,
    "rtx4090": 24, "rtx4080s": 16, "rtx4080": 16, "rtx4070tis": 16, "rtx4070ti": 12,
    "rtx4070s": 12, "rtx4070": 12, "rtx4060ti16": 16, "rtx4060ti": 8, "rtx4060": 8,
    "rtx3090ti": 24, "rtx3090": 24, "rtx3080ti": 12, "rtx3080_12": 12, "rtx3080": 10,
    "rtx3070ti": 8, "rtx3070": 8, "rtx3060ti": 8, "rtx3060": 12,
    "rtx6000ada": 48, "rtxa6000": 48, "rtxa5000": 24, "rtxa4000": 16,
    "h100": 80, "a100_80": 80, "a100_40": 40, "l40s": 48, "l4": 24, "a40": 48,
    "v100_32": 32, "v100_16": 16, "p40": 24, "p100": 16, "mi50": 16, "mi100": 32,
    "rx9070xt": 16, "rx9070": 16, "rx7900xtx": 24, "rx7900xt": 20, "rx7800xt": 16,
    "rx6900xt": 16, "rx6800xt": 16, "rx6800": 16, "arcb580": 12, "arca770": 16,
}

# Anything here means "not a working single card".
JUNK = re.compile(
    r"\b(for parts|parts only|not working|broken|faulty|as[- ]is|untested|box only|empty box|"
    r"no gpu|backplate|water ?block|waterblock|heatsink|fan only|fans? replacement|shroud|"
    r"bracket|riser|cable|adapter|laptop|notebook|mobile|mxm|lot of|\d+\s*x\s+(rtx|gtx|rx)|"
    r"bundle|prebuilt|gaming pc|desktop pc|computer|tower|mining rig|read description|"
    r"replica|dummy|sticker|keychain|t-?shirt)\b",
    re.I,
)

_COMPILED = [(mid, re.compile(rx, re.I)) for mid, _q, rx in MODELS]
QUERIES = {mid: q for mid, q, _rx in MODELS}


def classify(title: str) -> str | None:
    """Return a model id, or None for junk / unknown titles."""
    if JUNK.search(title):
        return None
    for mid, rx in _COMPILED:
        if rx.search(title):
            return mid
    return None


def condition_bucket(condition_id: str | None) -> str:
    """Collapse eBay condition ids to new / refurb / used."""
    c = str(condition_id or "")
    if c in ("1000", "1500"):
        return "new"
    if c in ("2000", "2010", "2020", "2030", "2500"):
        return "refurb"
    return "used"
