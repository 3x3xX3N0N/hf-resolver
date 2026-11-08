#!/bin/bash
# 24 h watch after the promptcorn.com move (runs on the verdantbloom box from a transient systemd timer, every
# 10 min). One JSON line per sample in $D/samples.jsonl; after END it writes $D/VERDICT (PASS/FAIL + reasons) and
# stops its own timer. Read-only: it never restarts or changes anything.
#   start: systemd-run --unit hfwatch --on-calendar='*:0/10' -p RuntimeMaxSec=300 /root/hfwatch/watch24.sh
#   status: tail -3 /root/hfwatch/samples.jsonl; cat /root/hfwatch/VERDICT
D=/root/hfwatch
START=$(cat $D/START)            # epoch seconds, written once at setup
END=$((START + 86400))
now=$(date +%s)
st() { systemctl show "$1" -p "$2" --value; }
code() { curl -s -o /dev/null -m 20 -w '%{http_code}' --resolve promptcorn.com:443:45.77.108.197 "https://promptcorn.com$1"; }
sync=$(curl -s -m 10 http://172.18.0.1:8095/v1/sync)
page_age=$(( now - $(stat -c %Y /var/lib/private/pricewatch/public/index.html 2>/dev/null || echo 0) ))
python3 - "$now" "$sync" <<EOF >> $D/samples.jsonl
import json, sys
try: s = json.loads(sys.argv[2]).get("sync", {})
except Exception: s = {}
print(json.dumps({"ts": int(sys.argv[1]),
  "hfr": "$(systemctl is-active hf-resolver)", "web": "$(systemctl is-active pricewatch-web)",
  "timer": "$(systemctl is-active pricewatch-box.timer)", "box_job": "$(st pricewatch-box Result)",
  "hfr_mem": int("$(st hf-resolver MemoryCurrent)" or 0), "hfr_peak": int("$(st hf-resolver MemoryPeak)" or 0),
  "hfr_restarts": int("$(st hf-resolver NRestarts)" or 0), "web_restarts": int("$(st pricewatch-web NRestarts)" or 0),
  "avail_mb": int("$(awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo)"),
  "disk_free_gb": int("$(df -BG --output=avail / | tail -1 | tr -dc 0-9)"),
  "last_poll": s.get("last_poll_at"), "last_sweep": s.get("last_sweep_at"),
  "page_age_s": $page_age,
  "https": {"/": "$(code /)", "/models": "$(code /models)", "/v1": "$(code /v1/history/coverage)"},
  "vb_api": "$(curl -s -o /dev/null -m 20 -w '%{http_code}' https://api.verdantbloom.bar/v1/models)"}))
EOF
[ "$now" -lt "$END" ] && exit 0
# ---- verdict
python3 - "$START" <<'EOF' > $D/VERDICT
import json, sys, datetime as dt
start = int(sys.argv[1])
S = [json.loads(l) for l in open("/root/hfwatch/samples.jsonl") if l.strip()]
bad = []
for s in S:
    t = dt.datetime.utcfromtimestamp(s["ts"]).strftime("%H:%MZ")
    if s["hfr"] != "active" or s["web"] != "active" or s["timer"] != "active": bad.append(f"{t} unit down {s['hfr']}/{s['web']}/{s['timer']}")
    if any(v != "200" for v in s["https"].values()): bad.append(f"{t} https {s['https']}")
    if s["vb_api"] != "401": bad.append(f"{t} verdantbloom api {s['vb_api']}")
    if s["page_age_s"] > 2400: bad.append(f"{t} price page stale {s['page_age_s']} s")
    if s["avail_mb"] < 800: bad.append(f"{t} box MemAvailable {s['avail_mb']} MB")
last = S[-1]
if last["hfr_restarts"] or last["web_restarts"]: bad.append(f"restarts hfr={last['hfr_restarts']} web={last['web_restarts']}")
peak = max(s["hfr_peak"] for s in S)
if peak > 760 * 2**20: bad.append(f"hf-resolver MemoryPeak {peak >> 20} MB (cap 800)")
sweep = last.get("last_sweep") or ""
if sweep < dt.datetime.utcfromtimestamp(start).strftime("%Y-%m-%dT%H:%M"): bad.append(f"no nightly sweep since start (last {sweep})")
print("PASS" if not bad else "FAIL")
print(f"samples {len(S)}, hf-resolver peak {peak >> 20} MB, min MemAvailable {min(s['avail_mb'] for s in S)} MB, "
      f"last sweep {sweep}, last poll {last.get('last_poll')}, disk free {last['disk_free_gb']} GB")
for b in bad[:40]: print(" -", b)
EOF
systemctl stop hfwatch.timer
