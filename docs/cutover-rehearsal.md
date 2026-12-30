# DuskRouter cutover rehearsal (SUPERSEDED) — previous gateway (.11) → DuskRouter (.63:4141)

> **Superseded:** DuskRouter has replaced the previous gateway entirely. This historical rehearsal is kept for the record only and is no longer the operating procedure.

(Historical:) a step-by-step cutover from the previous gateway on `192.168.2.11:4000` to DuskRouter on `192.168.2.63:4141`. Do not follow this as a procedure — the previous gateway is retired; see the banner above.

> **Superseded:** DuskRouter has replaced the previous gateway entirely. This historical rehearsal is kept for the record only and is no longer the operating procedure.

Times below follow US Eastern (America/New_York, EST/EDT labelled) — DuskRouter's GUI, headers, and logs display Eastern.

## Before you start

- [ ] Machine running DuskRouter: this Windows PC (`192.168.2.63`), Docker Desktop up.
- [ ] You have a copy of your real `opencode.jsonc` to rehearse on (the rehearsal edits a **copy** first; the live file only changes at Step 5).
- [ ] Note your current OpenCode provider/model selection (the picker value you'll roll back to).
- [ ] **Heads-up (Approach A limits):** after cutover the OpenCode picker shows `DuskRouter / Auto` (or the router name), never the real served model. The GUI Activity feed and `x-duskrouter-model` header show what actually served. Title/compaction requests are forwarded to the current pin without a JEV call. `claude-agent/…` models are not fronted — keep those chats on the native provider (decisions §2, §14).

## The steps

### 1. Stop clients of the previous gateway (historical heading)

Pause the chats/automation that currently send to the previous gateway so nothing is mid-request when you switch. (Historical note: at the time, the gateway itself stayed up; it is retired now.)

### 2. Confirm local ACP harnesses (only if you use Claude Code / Antigravity)

Skip this step entirely if your tiers use API-key connections only. There are no sidecar containers or host-bridge scripts anymore: Claude and Antigravity run locally via the built-in ACP client. Before the rehearsal, confirm on this host: `claude` CLI >= 2.1.327 logged in with the `claude-agent-acp` adapter on PATH (or `agy` signed in via `agy acp --login`). After step 4, click **Connect local Claude Code** / **Connect local Antigravity** on the Providers page (`GET /api/acp/harnesses` shows detection; `POST /api/acp/connect` connects). No `ANTHROPIC_API_KEY` anywhere (decisions §31).

### 3. Start DuskRouter

```powershell
docker compose up -d --build
Invoke-WebRequest http://127.0.0.1:4141/healthz   # expect 200 {"status":"ok",...}
```

The build runs the full workspace test suite inside the image; a red build stops here — do not proceed on a failed build.

### 4. Bootstrap + provider + key (first run only)

1. Open `http://127.0.0.1:4141/gui`. Paste the one-time **setup token** (`docker logs duskrouter` or the `/data/setup-token` file), set the admin password, and store the returned **master key** (`sk-dkr-admin-…`) — shown once.
2. Add your providers (Settings → Models): OpenCode Go / Zen, Anthropic API key, and local ACP harnesses (Claude Code / Antigravity via one-click Connect), etc. (The removed gateway kind is no longer addable; see the banner above.) Test each connection live before trusting it.
3. Build tier lines per router (Routers screen): `connectionId/model[#variant]` per line, Primary + Fallback 1–6. Leave routers in **shadow** for now.
4. Create a **virtual key** for OpenCode (shown once; scope it to chat use). Keep the master key for admin/MCP.

### 5. Point OpenCode/OpenChamber at DuskRouter

Rehearse on the copy first, then apply to the real config:

```powershell
# preview (writes nothing) — confirm only the providers.duskrouter block would change:
.\scripts\connect-opencode.ps1 -ConfigPath <COPY of opencode.jsonc>

# apply to the real config (backs up to opencode.jsonc.bak-duskrouter-<yyyyMMdd-HHmmss> America/New_York):
$env:DUSKROUTER_API_KEY = "sk-dkr-..."   # your virtual (or master) key, from Step 4
.\scripts\connect-opencode.ps1 -Apply

# verify: byte-diff real config vs its .bak — only providers.duskrouter may differ:
Compare-Object (Get-Content $cfg) (Get-Content $bak)
```

The script is idempotent, JSONC-safe (comments/trailing commas/BOM survive), and prints the key masked (`sk-dkr-…<last4>`). It updates the existing `providers` container (v2) — or the singular `provider` container if that's what your file uses — never both (decisions §14.1).

Then **restart OpenChamber fully** (desktop main process + tray) so it reloads config. In a new chat, pick **DuskRouter / Auto**.

### 6. Verify DuskRouter is serving

```powershell
Invoke-WebRequest http://127.0.0.1:4141/healthz                 # 200
Invoke-WebRequest http://192.168.2.63:4141/healthz               # 200 (LAN bind, phone path)
# no-key request must be 401 (loopback is NOT trusted):
try { Invoke-WebRequest -Method Post http://127.0.0.1:4141/v1/chat/completions -Body '{}' -ContentType application/json } catch { $_.Exception.Response.StatusCode.value__ }
```

`GET /api/setup/status` must report bootstrap complete. `GET /api/openapi.json` must be a valid OpenAPI 3.1 document.

### 7. Run one test prompt through DuskRouter

In OpenCode (new chat, model **DuskRouter / Auto**), send a short prompt. Confirm in the GUI **Activity** feed: the decision row shows tier, served model, why-trace, tokens, cost, and router overhead. A **dry-run** from the Routers "Try it" box exercises the same logic without a live prompt — tier bars + chosen target + would-failover list.

Then flip **one** router from Shadow to Live (only after the provider test in Step 4 passed and the row above looks right) and send another prompt: the Activity feed must now show the live-chosen model, and the response headers carry `x-duskrouter-model` / `x-duskrouter-tier`.

### 8. Verify the GUI

Home (status banner, JEV card reachable, tiles), Routers (ladders save/discard), Activity (live tail + a "Why?" trace), Savings (headline renders; range switch refetches `/api/savings`), Settings (MCP card — `/mcp` URL + snippet with the key masked until reveal). Check the JEV card: if the judge is unreachable, routing degrades to the core heuristic and chats still complete — note it as an open item, not a cutover blocker (see the runbook troubleshooting table).

### 9. Run the benchmark

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\bench.ps1 -SkipBuild
```

`-SkipBuild` requires `target\release\duskrouter.exe` to exist; drop the flag to rebuild first. The harness measures pinned overhead p50/p99, via-SSE p99, JEV wrapper overhead, via concurrency, tool-loop JEV posts, and RSS, and writes `bench-results.json`. Confirm latency budgets in [`docs/benchmark-report.md`](benchmark-report.md) — **missed budgets are legitimate findings, not failures to hide** (spec §16 wording). Note: the via-Auto legs measure through the Auto picker path; if they report pending/no-capacity, that's a harness/config gap to report honestly, not a pass.

### 10. Confirm latency budgets + declare cutover

- Pinned overhead p50 ≤ 1.5 ms / p99 ≤ 5 ms, via-SSE p99 ≤ 3 ms, JEV wrapper ≤ 5 ms (spec §14.2) — read the fresh numbers, not the table's history.
- `/healthz` 200 from both loopback and the LAN IP.
- One live test prompt served by DuskRouter with a correct Activity trace.
- MCP `tools/list` returns 14 tools over `/mcp` (and over stdio), `GET /api/openapi.json` valid 3.1, savings headline cross-checks against the DB paired/dedup query.

When those hold, DuskRouter is the active router for the chats you switched. (Historical note only: the previous gateway on .11 is retired — it is not an upstream connection and not a rollback target any more; see the banner above.)

## Rollback

Two independent rollbacks; use either or both:

1. **Re-pick in OpenCode (fastest):** select your previous provider/model in the picker (any provider still configured there — the removed gateway-backed provider no longer exists). No restart needed for a picker change.
2. **Restore the config backup:** copy `opencode.jsonc.bak-duskrouter-<ts>` (created beside your config at apply time, timestamp America/New_York) back over `opencode.jsonc`, then restart OpenChamber fully. The script created exactly one backup per apply; the byte-diff in Step 5 shows precisely what returns.
3. **Revoke the DuskRouter key** given to OpenCode (Settings → API keys) if you want the DuskRouter surface closed as well. Optionally `docker compose down` to stop the container — the volume (and your history) persists for a later retry.

After rollback, `Invoke-WebRequest http://127.0.0.1:4141/healthz` may still return 200 if you left the container up — that's fine and expected; rollback is about where clients point, not about stopping servers.

## Notes

- **Shadow period:** keep routers in Shadow until Step 9's numbers and Step 7's live trace are both green, then flip one router at a time (runbook Operations notes).
- **Go multi-account:** leave account-grouping off (decisions §3) — manual selection only; grouping your own paid accounts is your call.
- **Phone access:** plain HTTP on the LAN via `http://192.168.2.63:4141/gui` is intended (decisions §9); no port-forwarding. HTTPS (Tailscale/reverse proxy) is a later upgrade.
- **Backup before experimenting:** Settings → Backup, or the volume tar in the runbook — restore is one upload away.
