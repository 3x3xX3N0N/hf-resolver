# Skill updates to apply (from the 2026-11-08 move session; that session could not edit skills)

## 1. `promptcorn-hf-resolver` SKILL.md

### Replace the whole "## Box" section with:

## Box (since 2026-11-08: the verdantbloom gateway box)

- hf-resolver runs on the verdantbloom box `root@45.77.108.197` (litellm-gw; skill `verdantbloom-litellm-gateway`),
  beside podctl/vbgate. Repo `3x3xX3N0N/hf-resolver` (private, branch main); box files in `deploy/verdantbloom/`.
- `hf-resolver.service` (DynamicUser, `MemoryMax=800M`, `MemoryHigh=700M`, `Nice=10`, IO best-effort 7), binary
  `/opt/hf-resolver/hf-resolver`, DBs `/var/lib/private/hf-resolver/{catalogue,history}.db`, binds the docker
  bridge **172.18.0.1:8095** (ufw: 172.18.0.0/16 -> 8095 only; not public). `After=docker.service` (the bridge must
  exist). Logs `journalctl -u hf-resolver -o cat`. Box-side checks use `curl 172.18.0.1:8095/...`, not 127.0.0.1.
- promptcorn.com is a site block in the gateway Caddyfile (`/opt/litellm-gateway/Caddyfile`, caddy CONTAINER;
  edit with the inode rule: back up, `cat new > Caddyfile`, `caddy validate`, `caddy reload`; never restart the
  container). Routes: `/` = public GPU price page (pricewatch-web, 172.18.0.1:8096); `/models` = the catalogue page
  (rewritten to hf-resolver `/`); `/v1/*` + `/healthz` = hf-resolver; `/?<query>` (old shared links) 302 ->
  `/models?<query>`; other paths 404; `www` 301 -> apex. Source block: `deploy/verdantbloom/Caddyfile.promptcorn`.
  Certs: the gateway Caddy's default ACME (issued first try 2026-11-08, Let's Encrypt).
- DNS at Namecheap by the owner: A @ -> 45.77.108.197, NO AAAA (the box has no IPv6), CNAME www -> promptcorn.com.
- REBUILD: verdantbloom-host `deploy/gateway-box/REBUILD.md` rows + `box-config/etc/systemd/system/hf-resolver.service`.
  The DBs are not in the age bundle: copy them (below) or let an empty dir re-pull (~90 s; history then needs the
  hub-stats backfill, hours).
- Offline DB copy (2026-11-08 02:25 UTC): `/mnt/nebula/excal/hf-up/promptcorn-20261108/hf-resolver-dbs.tar.zst`.
- **Old VPS** Vultr `promptcorn` (id `aa869cd9-e271-4ffd-9c02-4a07ebf9f4d6`, 149.28.44.169, $5/mo) still runs its own
  copy untouched (rollback = Namecheap A back to it + re-add AAAA `2001:19f0:0:8b57:5400:6ff:fed5:de32`). Deleting it
  needs the owner's go after the 24 h watch PASSes. Once deleted, drop this bullet and the old-box text.
- 24 h watch: `/root/hfwatch/` on the box (transient `hfwatch.timer`, every 10 min, ends 2026-11-09 02:46 UTC, then
  writes `/root/hfwatch/VERDICT` and stops itself). Read: `cat /root/hfwatch/VERDICT; tail -2 /root/hfwatch/samples.jsonl`.

### Deploy section: replace the two commands with

scp target-noble/release/hf-resolver root@45.77.108.197:/root/
ssh root@45.77.108.197 'cp /opt/hf-resolver/hf-resolver /opt/hf-resolver/hf-resolver.bak-$(date +%s) && install -m 755 /root/hf-resolver /opt/hf-resolver/hf-resolver && rm /root/hf-resolver && systemctl restart hf-resolver && sleep 2 && systemctl is-active hf-resolver && curl -s 172.18.0.1:8095/healthz'

### Backfill: same `systemd-run` line, on the gateway box. Its ~590 MB RSS runs OUTSIDE hf-resolver's 800M cap but
### on the shared box: check `free -m` first (need > 1.2 GB available) and keep `-p MemoryMax=800M -p Nice=10`.

### "Status check" bullet: the ssh target is `root@45.77.108.197` and the curl is `172.18.0.1:8095/v1/history/coverage`.

### "Sizing" bullet: delete it (the 1 GB box is no longer the home).

### Add to Pitfalls

- Moving the DBs: python `sqlite3` `backup()` of both live DBs (catalogue 16 s, history 167 s on the 1-core box), then
  `ssh old 'tar -cf - ... | zstd -3' | ssh new 'zstd -d | tar -x'` (2.7 GB in 45 s), sha256 both ends, `mv` into
  `/var/lib/private/hf-resolver/` BEFORE the first start: DynamicUser's StateDirectory chowns it on start.
- QA paths moved: the catalogue page is `https://promptcorn.com/models` now (`scripts/qa_past_view.py` targets `/`:
  point it at `/models`).

## 2. `verdantbloom-litellm-gateway` SKILL.md ("Facts" or "Hosting another app on this box")

- **promptcorn.com on this box (2026-11-08):** `hf-resolver.service` (172.18.0.1:8095, MemoryMax 800M, ~250 MB
  steady) + pricewatch (`pricewatch-box.timer` every 15 min, RunPod/Vast/Shadeform only, MemoryMax 200M;
  `pricewatch-web.service` = python http.server on 172.18.0.1:8096, ~10 MB) + a `promptcorn.com`/`www` block in the
  Caddyfile. ufw 172.18.0.0/16 -> 8095, 8096. Keys `/opt/pricewatch/pricewatch.env` (600; RUNPOD/VAST/SHADEFORM only;
  DigitalOcean/Hyperstack stay on the dev PC by owner pick). Undo: `systemctl disable --now hf-resolver
  pricewatch-web pricewatch-box.timer` + `cat /opt/litellm-gateway/Caddyfile.bak-promptcorn-1794105854 >
  /opt/litellm-gateway/Caddyfile` + caddy reload. Skill `promptcorn-hf-resolver` has the details.
- Disk: +2.8 GB (hf-resolver DBs, growing ~80 MB/day) -> free 19 GB on 2026-11-08.

## 3. pricewatch (no skill yet; README is the doc: super repo `ops/pricewatch/README.md`)

- Public page = `page.build(public=True)`: ranked cards + charts only; it asserts no key value reached the page.
  Never add funding/balances, markup, rentals or missed deals to it. Private page stays on the dev PC
  (`/mnt/nebula/excal/PRICEWATCH.html`), fed by the hourly slow run, which first copies the box's CSVs into `data/box/`.
- Box deploy: scp `pricewatch.py page.py` -> `/opt/pricewatch/`, `box/*` -> `/etc/systemd/system/`, daemon-reload;
  sha256 against git after.
