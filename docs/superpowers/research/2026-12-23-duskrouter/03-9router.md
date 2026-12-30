# 9Router study for DuskRouter (slice 03)

**Repo:** https://github.com/decolua/9router at commit [`e6214d7`](https://github.com/decolua/9router/commit/e6214d7) (2026-12-22), `package.json` v`0.6.5`, Node `>=20.18.1`. Shallow clone at `C:/Users/<user>/AppData/Local/Temp/opencode/9router-research`. GitHub "latest release" lagged at `v0.5.35`, so HEAD and `CHANGELOG.md` v0.6.1–v0.6.5 are authoritative here.
**Method:** source-only read on 2026-12-23 (nothing built, run, or load-tested) plus live GitHub issue/advisory API queries that day. **Paths** below are relative to `https://github.com/decolua/9router/blob/e6214d7/`.
**Tracker noise:** ~1,649 open issues, ~827 closed, ~1,472 open PRs, and **19 published security advisories**. Several open issues are already fixed at HEAD (flagged inline), so issue state is a weak signal.
**Sibling slices:** `03a-9router-ui.md`, `03b-9router-routing.md`, `03c-9router-auth.md`. This report covers all nine assigned areas independently and cross-checks against them.

---

## 1. Architecture and stack

**One Node process runs both the Next.js dashboard and the LLM proxy**, plus optional separate MITM proxy processes and an npm CLI wrapper.

| Layer | At `e6214d7` | Evidence |
|---|---|---|
| UI / framework | Next.js **16.5.3** App Router, React 19, Tailwind CSS 4, Zustand, `jose` JWT, `bcryptjs` | `package.json` |
| Server | Next standalone output run through **`custom-server.js`**; in-process token-refresh loop, watchdog, and console-log capture | `custom-server.js`, `src/shared/services/initializeApp.js:119,247`, `src/app/layout.js:4-11` |
| Ports | **20128** Docker, **20127** dev | `Dockerfile`, `package.json` |
| Storage | **SQLite** adapter chain (`bun:sqlite` → `better-sqlite3` on Node <24 → `node:sqlite` on Node ≥22.5 → `sql.js`). DB at `$HOME/.9router/db/data.sqlite` (or `/app/data/db/data.sqlite`) holds connections, settings, combos, usage | `src/lib/db/adapters/*`, `src/lib/db/paths.js`, `src/lib/db/schema.js:34-50` |
| Layout | `src/app/(dashboard)` pages, `src/app/api` HTTP routes, `src/sse` chat handlers + account selection (`src/sse/handlers/chat.js`, `src/sse/services/auth.js`), **`open-sse/`** shared engine (registries, executors, translators, RTK/Headroom compression, combos, fallback), `src/mitm`, `cli/` | directory tree |
| Scale | 155 files in `open-sse/providers/registry/`, 68 executors, 55 translators, ~1,100+ JS/JSX files and ~160k+ lines across `src` + `open-sse` (local count) | `git ls-files` |
| Heavy deps | Monaco editor, `@xyflow/react` topology graphs, `@dnd-kit/*`, AWS SDK credential providers, `node-forge` (MITM CA), `socks-proxy-agent`; lazy downloads of `wreq-js` (TLS ClientHello impersonation) and `playwright-core` (browser logins/executors) | `package.json`, `Dockerfile` |

**Takeaway:** it is a full web app, database layer, MITM CA toolchain, and browser-automation runtime fused with the proxy — explaining both its attractive UI and its efficiency gap against LiteLLM.

---

## 2. Full feature list

From `README.md`, dashboard routes, `CHANGELOG.md`, and code:

- **Endpoints:** OpenAI Chat Completions, Anthropic `/v1/messages` (+ `count_tokens`), OpenAI `/v1/responses` (+ `/compact`), Gemini `/v1beta`, `/codex`; embeddings, images, TTS, STT, web search, web fetch (`src/app/api/v1/`, `src/sse/handlers/`).
- **API keys:** per-key model allow-lists, daily/weekly/monthly token or USD caps, expiry (`401 key_expired` / `429 quota_exceeded`), pause/resume, per-key usage stats (`src/sse/handlers/chat.js:120-132`; `CHANGELOG.md` v0.6.1).
- **Providers & auth:** OAuth subscription providers (Claude, Codex, Gemini CLI, Antigravity, Copilot, Cursor, Kiro, Grok/xAI, Qwen, Trae, Windsurf, Zed…), 40+ API-key providers, free OpenCode Zen/Go, self-hosted and cloud (Vertex, Bedrock, Azure); multi-account pools; bulk/cookie/token import and local CLI credential auto-import.
- **Routing & reliability:** named combos (`fallback`, `round-robin`, `smart`, `fusion`), nested combos, capacity adapter for vision/PDF/audio/video, README's "3-tier fallback" (subscription → cheap → free), per-account cooldowns and model locks.
- **Prompt rewriting / Token Savers:** RTK compression (`rtkEnabled` default **true**, `src/lib/db/repos/settingsRepo.js:52`), external Headroom HTTP compression, Ponytail/Caveman persona prompt presets (`open-sse/handlers/chatCore.js:131,282-286`).
- **Translation & playground:** cross-format translation (OpenAI Chat/Responses, Anthropic, Gemini, Kiro) with thinking-signature replay and tool-signature repair, plus `/dashboard/translator` playground.
- **Telemetry:** Usage charts/tables, provider topology graph, **Quota Tracker** cards with reset countdowns (`/dashboard/quota`), live activity SSE; opt-in request logs (`ENABLE_REQUEST_LOGS=false` default) and observability records (`enableObservability: false`, `settingsRepo.js:42-46`).
- **Extras:** one-click CLI tool configurator (`/dashboard/cli-tools`), Skills manager, pricing editor, HTTP/SOCKS proxy pools, Cloudflare/Tailscale tunnels, cloud sync (`cloudEnabled: false` default), 6-hour model-catalog refresh, MITM mode and PXPIPE (sidebar-hidden), hidden Basic Chat page, OIDC/SAML SSO (`src/lib/auth/oidc.js`, `saml.js`), DB backup/restore, console-log viewer, self-update, push-notification service worker (`public/sw.js`).

---

## 3. UI, navigation, and approachability

### Copy-worthy

- **Warm identity:** cream `#FDFAF6` light background, coral `#e56a4a` accent, rounded cards (12–26 px), Inter, pre-paint theme script to prevent flash (`src/app/globals.css`, `src/app/layout.js:44-56`).
- **Plain-language sidebar with icons and page subtitles:** Endpoint & Key, Providers, Combo & Vision Adapter, Usage, Quota Tracker, Token Saver, etc. (`src/shared/components/Sidebar.js`, `DashboardLayout.js`).
- **Scannable provider cards:** connection rows with status dot, quota bar, cooldown timer, last error, and Test button; healthy accounts sorted first (`CHANGELOG.md` v0.6.5 `#6182`).
- **Guided combo builder:** `@dnd-kit` drag-and-drop ordering, `ModelSelectModal`, plain strategy labels ("Fallback - try in order", etc.) (`combos/page.js`).
- **Guided OAuth modal:** localhost auto-callback, manual paste for remote hosts, device-code countdown, token-paste fallback (`src/shared/components/OAuthModal.js`).
- **Rendering/mobile hygiene:** v0.6.3 removed full-viewport `blur(72px)` layers that caused <10 FPS and subsetted the 3.8 MB icon font (`CHANGELOG.md` v0.6.3); uses `h-dvh`, `env(safe-area-inset-*)` (`globals.css:1223-1234`), `viewportFit: "cover"`, `src/app/manifest.js`.

### Avoid

- **Concept overload and jargon:** ~20 sidebar items exposing internals (`Translator`, `PXPIPE`, `MITM`, `Combo & Vision Adapter`), plus hidden routes (`basic-chat`).
- **Monolithic components and lying controls:**
  - `providers/[id]/page.js` **2,070** lines, `combos/page.js` **1,393**, `OAuthModal.js` **1,180**.
  - **Strategy override silently deleted:** selecting `fallback` deletes the combo's `comboStrategies` entry (`combos/page.js:339-375`), so runtime inherits global `comboStrategy` (e.g., `round-robin`). Open [#4094](https://github.com/decolua/9router/issues/4094).
  - **UI-only disabled models:** `disabledModels` is stored (`src/lib/db/repos/disabledModelsRepo.js`) but `grep disabledModels` across `src/sse/` and `open-sse/` returns **0 hits** — it never gates routing. Open [#4249](https://github.com/decolua/9router/issues/4249).
- **Opaque errors & shell glitches:** Test hides real timeout/DNS/OAuth causes ([#4015](https://github.com/decolua/9router/issues/4015)); empty request-details table ([#3427](https://github.com/decolua/9router/issues/3427)); app shell scrolls ~78 px leaving a blank band ([#6252](https://github.com/decolua/9router/issues/6252), open Dec 22).
- **Thin PWA/iOS polish:** SVG-only manifest icons, no `apple-touch-icon`/`appleWebApp` meta, `public/sw.js` handles push only (no offline caching). Not tested on physical iOS.

---

## 4. Routing, combos, fallback, and quota

### Entry and resolution (`src/sse/handlers/chat.js:101-241`)

- API key required when `settings.requireApiKey` (default `true`); per-key model access checked on both requested and compact `[context]` target (`enforceKeyAccess`).
- `handleBypassRequest` (line 136) intercepts CLI warmup/naming prompts before rotation so they don't consume rotation slots.
- Combos resolve recursively with a `path` `Set` cycle guard; strategy = `settings.comboStrategies[name]?.fallbackStrategy || settings.comboStrategy` (default `"fallback"`, `settingsRepo.js:17`).

### Combo strategies (`open-sse/services/combo.js`)

| Strategy | Mechanics | Sharp edges |
|---|---|---|
| `fallback` (default) | Try members in order; within each `provider/model` try accounts before moving to next member. | Serial upstream round trips, re-translation per attempt, and cooldown sleeps up to ~5s on transient 5xx (`03b`). |
| `round-robin` | Rotates start order via in-memory `comboRotationState` Map (`combo.js:119,239-269`); `comboStickyRoundRobinLimit` default **1** (`settingsRepo.js:18`). | **Pointer advances on selection, not on the model that actually serves.** After fallback to model B, next request starts at B again ([#948](https://github.com/decolua/9router/issues/948)). Per-process, lost on restart. |
| `smart` (System One) | Extra LLM call to router model default **`oc/jev-1.13-free`** (`open-sse/services/systemoneRouter.js:7`) with last ≤2,000 chars (`line 9`), **8s timeout** (`src/sse/services/systemoneRouter.js:26-34`). Sticky 2h TTL in-memory (`line 11`). Switch threshold **0.8** default (`0.7`/`0.9`/`per-turn`/`strict` presets, `combo.js:359-421`). | Adds an LLM call before inference; the router model itself can 429/fail (falls back to combo order on timeout/low confidence). |
| `fusion` | Parallel **non-streaming** panel calls (tools stripped); wait for `minPanel` (default 2) + **8s grace** (~90s hard cap); judge model synthesizes (`combo.js:773-883`, `chat.js:183-223`). | Multiplies cost and latency by design; not a fallback mode. |

**Capability adapter:** detects image/PDF/audio/video in trailing user input, ranks capable models first, defers incapable/nested members last, and can add adapter models to single-model calls (`chat.js:143-161,176-181,225-227`). Nested-combo capability handling hardened in v0.6.5 (`#6213`).

### Account selection inside a provider (`src/sse/services/auth.js`)

- Serialized by a single promise-chain **mutex** (`selectionMutex`, lines 19, 69–71).
- Excludes tried accounts, `modelLock_<model>` / `modelLock___all`, Antigravity quota-cache blocks, Codex `enabledModels`.
- Strategy `providerOverride.fallbackStrategy || settings.fallbackStrategy || "fill-first"` (line 190). Default `fill-first` = lowest `priority` number; `round-robin` = least-recently-used with `stickyRoundRobinLimit` default **3** (`settingsRepo.js:14`).

### Fallback, cooldowns, and quota

- **Ordered substring rules before status rules** (`open-sse/config/errorConfig.js:59-98`): `"rate limit"`, `"tokens per minute"`, `"exceeded your current quota"`, `"capacity"`, `"overloaded"` → backoff; `"request not allowed"` → 5s; `"no credentials"` / `"improperly formed request"` → 2m; HTTP 401/402/403/404 → **2m** (`COOLDOWN.long`, line 46); 429 → backoff. Backoff base **2s**, max **5m**, level cap **15** (lines 32–36); provider `resets_at` capped at **30 min** (line 42); transient default **30s** (line 39).
  - Generic substrings like `"capacity"` can misclassify non-quota errors as rate limits. Rules can lock a whole account or only one model (`modelScoped`, e.g., NVIDIA `"degraded"`, line 67); many 4xx/5xx are request-scoped (try next model without cooling the account). v0.6.1 probes Claude/Codex usage in the background to release 429 locks early (`#6003`).
- **Empty responses:** `combo.js` peeks SSE heads and zero-content JSON. v0.6.1 added `RESPONSES_JSON_IDLE_TIMEOUT_MS` (120s default) and v0.6.2 held Codex handshake to `response.metadata` (`#6046`, `#6050`). Zero-content 200s ([#4736](https://github.com/decolua/9router/issues/4736), [#2188](https://github.com/decolua/9router/issues/2188)) and peek delays/error hiding ([#5187](https://github.com/decolua/9router/issues/5187)) stay open. [#6039](https://github.com/decolua/9router/issues/6039) (Responses non-stream hang) is **open on GitHub but mitigated at HEAD** by the 120s timeout.
- **Quota is reactive, not predictive:** account selection doesn't consult remaining quota from usage APIs (except Antigravity's lazy cache) — it learns by hitting 429s. Dashboard quota cards fetch separately from routing. Complaints follow: 429s with 100% quota shown ([#3274](https://github.com/decolua/9router/issues/3274)), Antigravity tracker mismatch ([#1609](https://github.com/decolua/9router/issues/1609), [#2056](https://github.com/decolua/9router/issues/2056)), 12 providers lacking quota data ([#3701](https://github.com/decolua/9router/issues/3701)), countdown speeding up on visibility change ([#3470](https://github.com/decolua/9router/issues/3470)), missing per-account ignore ([#4767](https://github.com/decolua/9router/issues/4767)).

### Why routing feels unclear

1. **Response reveals nothing:** only `x-9router-token-saver` header (`open-sse/config/runtimeConfig.js:145`); client cannot see requested vs served model or fallback chain.
2. **Prose logs, not decision records:** `CHAT`/`COMBO`/`AUTH`/`FALLBACK` lines mix attempts; excluded-account reasons log at `debug` while default level is INFO (`src/sse/utils/logger.js`, `03b`).
3. **Usage rows omit routing path:** store serving model/account/tokens/cost, not requested alias or fallback hops; users explicitly request combo + key per request and in-flight view ([#5717](https://github.com/decolua/9router/issues/5717)).
4. **Silent overrides and inconsistent catalog:** `#4094`, `#4249`, global-vs-provider inheritance, `/v1/models` IDs unusable in chat ([#1512](https://github.com/decolua/9router/issues/1512)), incomplete `/v1/models` ([#6224](https://github.com/decolua/9router/issues/6224)).
5. **Hidden pre-routing rewrites** (naming bypass, RTK, tool cloaking, capacity-adapter substitution) and **mixed volatile (RAM cursors/stickiness) vs durable (SQLite locks) state** make behavior shift across restarts.

---

## 5. Provider login and OAuth: what breaks and why

### Architecture

- Registry `oauth:` configs in `open-sse/providers/registry/*.js` and `src/lib/oauth/constants/oauth.js` (URLs, client ID, PKCE, scopes, `refreshLeadMs`); **public-client secrets hardcoded in some registries** (not quoted here).
- Generic route `src/app/api/oauth/[provider]/[action]/route.js` plus bespoke import/proxy/device-code routes. `OAuthModal.js` (1,180 lines) drives four flows: localhost popup, remote manual URL/code paste, device-code polling, and special bridges (dynamic-port loopback proxies for `trae`/`windsurf`/`zed`/`google-ai-plan`, token paste, IDE file auto-import).
- Refresh: on-request via `REFRESH_LEAD_MS` (fallback `TOKEN_EXPIRY_BUFFER_MS`, `open-sse/services/tokenRefresh.js:65-70`) plus background sweep every **5 min** refreshing within **30 min** of expiry (`src/sse/services/backgroundTokenRefresh.js:8-10`).

### Broken/fragile logins (live states on 2026-12-23)

| Provider | Issues (state) | Cause and HEAD status |
|---|---|---|
| **Claude OAuth** | [#6099](https://github.com/decolua/9router/issues/6099), [#5999](https://github.com/decolua/9router/issues/5999), [#6119](https://github.com/decolua/9router/issues/6119) (open Dec 14–15); cloaking [#2391](https://github.com/decolua/9router/issues/2391), [#5170](https://github.com/decolua/9router/issues/5170) (open); [#1027](https://github.com/decolua/9router/issues/1027) (closed) | `400 "Third-party apps now draw from extra usage"` — Anthropic gating third-party OAuth. Commenter on `#5999` (Dec 12) bisected trigger to `cc_entrypoint` in `x-anthropic-billing-header` (`open-sse/utils/claudeCloaking.js:660-709`) changed in commit `85e9243f` (v0.5.128); `#6099` cites `mcp_*` tool names. **Unresolved at HEAD.** Cloaking also fails to decloak or double-suffixes `_ide_ide`. HEAD even replays Claude Code's TLS ClientHello via `wreq-js` (`open-sse/services/claudeTlsClient.js`) and still fails the gate. `#1027` 403 was closed as user VPN/egress IP. |
| **Codex** | [#1663](https://github.com/decolua/9router/issues/1663), [#1679](https://github.com/decolua/9router/issues/1679), [#2577](https://github.com/decolua/9router/issues/2577), [#2961](https://github.com/decolua/9router/issues/2961) (all open) | Revoked/invalid after days (`#1663`, `#1679` — rotated refresh-token persistence and sharing one grant with official Codex CLI); workspace/team login fails (`#2577` — account-id handling); macOS `502 fetch connect timeout` (`#2961` — outbound network/proxy). |
| **Kiro** | [#5652](https://github.com/decolua/9router/issues/5652) (open, on v0.5.119) | `400 "This version of Kiro is no longer supported"` — upstream minimum IDE floor. **Fixed at HEAD:** `open-sse/config/kiroClient.js` sets `KIRO_IDE_VERSION = "1.4.154"` (`CHANGELOG.md` ~line 168). **Still fragile:** hardcoded spoofed version breaks on every floor bump (comment cites next floor 2027-01-15). |
| **xAI / Grok** | [#2734](https://github.com/decolua/9router/issues/2734) (open since July, 0 comments) | Reported never-refreshing 6h tokens. **HEAD disagrees:** `tokenRefresh.js:157-158` handles `grok-cli` via `refreshXaiToken`, registry `refreshLeadMs: 5m` (`grok-cli.js:96`), 5-min background tick. Likely fixed at HEAD; unverified live. |
| **Antigravity** | [#4445](https://github.com/decolua/9router/issues/4445), [#2551](https://github.com/decolua/9router/issues/2551), [#4015](https://github.com/decolua/9router/issues/4015) (open) | Workspace business accounts 403 despite official client working (`#4445` — account eligibility; v0.6.5 `#6232` added eligibility checks and PKCE). MITM reinstall breakage (`#2551`). Generic Test errors (`#4015`). |
| **Cursor** | [#2679](https://github.com/decolua/9router/issues/2679) (open) | Valid token returns `ERROR_NOT_LOGGED_IN` — incomplete session token/cookie import; v0.6.2 added macOS session import/refresh (partial mitigation; `03c` notes `testUtils.js` only checks non-empty token). |
| **Copilot** | [#766](https://github.com/decolua/9router/issues/766) (closed), [#1462](https://github.com/decolua/9router/issues/1462) (open) | Relies on MITM interception; breaks with CA trust or IDE updates. |
| **Kimi** | [#2648](https://github.com/decolua/9router/issues/2648), [#2881](https://github.com/decolua/9router/issues/2881) (open) | Wrong host (`api.kimi.com/coding/` vs `api.moonshot.ai`). **Fixed at HEAD:** `CHANGELOG.md` v0.6.2 (`#6062`); issue stale-open. |

**Why logins break structurally:**
1. **ToS-fragile pooling:** six registries carry `RISK_NOTICE` (`src/shared/constants/providersDisplay.js:4`: *"not officially licensed for proxy/router use. Account may be restricted or banned"*): `antigravity`, `claude`, `codex`, `gemini-cli`, `github`, `kiro`.
2. **Fingerprint arms race:** spoofed versions, headers, TLS ClientHellos, and tool cloaking break all users simultaneously on upstream policy changes.
3. **Shared refresh-token rotation** with official CLIs revokes router sessions.
4. **Remote Docker loopback mismatch:** callback lands on the user's laptop while the server runs on a VPS; manual paste fallback requires users to understand redirect URLs.

---

## 6. Performance and overhead

**Complaints (all open 2026-12-23):** memory leak ([#1245](https://github.com/decolua/9router/issues/1245)); OOM at 6 GB heap under concurrent load ([#1982](https://github.com/decolua/9router/issues/1982)); heap-limit mark-compact aborts ([#1905](https://github.com/decolua/9router/issues/1905)); high RAM ([#4281](https://github.com/decolua/9router/issues/4281)); 1–2 min CLI `--help`/`--version` ([#2363](https://github.com/decolua/9router/issues/2363)); slowdown after v59 ([#1513](https://github.com/decolua/9router/issues/1513)); and [#1692](https://github.com/decolua/9router/issues/1692) blaming "hardcoded 20s/30s timeouts".

**Code causes at HEAD (code-derived correlations, not profiler proof):**
- **Shared single event loop:** Next SSR/API, streaming, JSON translation, synchronous SQLite reads/upserts, token refresh, log capture, and optional Playwright all block the same loop.
- **Full-stream string accumulation:** `open-sse/utils/stream.js` does `accumulatedContent += content` and `accumulatedThinking += reasoning` per chunk (lines 273–277, 380–408). Whole responses stay in RAM, plus whole request bodies and per-failure `clone().json()` parsing (`combo.js`); Fusion multiplies this across panel calls — consistent with OOM reports.
- **Per-attempt DB work and re-translation:** `getSettings()` at entry and inside the account loop (`chat.js:102,311`), connection writes on round-robin picks (`auth.js:220-239`), full format re-translation on every retry (`chatCore.js`).
- **Repeated/before-serve work:** RTK compression runs **twice** (`chatCore.js:131` pre-translate, `line 282` post-translate) with `rtkEnabled` on by default; capability scans per request; **empty-content peek buffers SSE heads before releasing headers** (`combo.js` / `#5187`); `smart` adds an up-to-8s router call; `fusion` waits on panel quorum plus judge.
- **Timeout posture:** `#1692`'s "hardcoded 20s/30s" is **outdated at HEAD** — `open-sse/config/runtimeConfig.js` now defaults connect to **60s**, first chunk **200s**, stream stall **360s**, Responses JSON idle **120s** (all env-configurable). Trade-off: multi-minute silent hangs holding sockets and buffers.
- `#2363` slow CLI `--help` is consistent with importing server/registry modules before argument parsing — inferred, not profiled. Patch notes confirm ongoing whack-a-mole (v0.6.3 blur/font removal; v0.6.5 lookup caching `#6216`).

---

## 7. Security concerns to avoid

### Published advisories: 19 total (6 critical, 11 high, 2 medium)

Retrieved via `gh api repos/decolua/9router/security-advisories` on 2026-12-23. Published **2026-05-13 to 2026-07-16** against versions up to `0.5.6` (HEAD is `0.6.5`). Three advisories (`GHSA-vjc7`, `GHSA-qvfm`, `GHSA-6g2f`) still show missing/`none yet` patched-version metadata even where HEAD rewrote the code.

| Severity | GHSA IDs (all under `https://github.com/decolua/9router/security/advisories/`) | Flaw classes |
|---|---|---|
| **Critical (6)** | [fhh6-4qxv-rpqj](https://github.com/decolua/9router/security/advisories/GHSA-fhh6-4qxv-rpqj) (CVE-2026-46339), [g6g7-pvmx-m74p](https://github.com/decolua/9router/security/advisories/GHSA-g6g7-pvmx-m74p), [jphh-m39h-6gwx](https://github.com/decolua/9router/security/advisories/GHSA-jphh-m39h-6gwx) (CVE-2026-49352), [vjc7-jrh9-9j86](https://github.com/decolua/9router/security/advisories/GHSA-vjc7-jrh9-9j86), [qvfm-67h2-2qfx](https://github.com/decolua/9router/security/advisories/GHSA-qvfm-67h2-2qfx) (CVE-2026-55500), [4922-8r65-fq26](https://github.com/decolua/9router/security/advisories/GHSA-4922-8r65-fq26) | Unauth/auth'd **RCE** via MCP plugins and command injection; **hardcoded default JWT secret** auth bypass; unauth provider CRUD + API-key leak via `/api/usage/stats`; **DB import/export** credential theft. |
| **High (11)** | [6g2f-w7g3-77vf](https://github.com/decolua/9router/security/advisories/GHSA-6g2f-w7g3-77vf) (CVE-2026-49353), [7cfm-pqrj-xgq7](https://github.com/decolua/9router/security/advisories/GHSA-7cfm-pqrj-xgq7) (CVE-2026-55501), [qj3v-64wj-q825](https://github.com/decolua/9router/security/advisories/GHSA-qj3v-64wj-q825), [8gmq-j984-vp4r](https://github.com/decolua/9router/security/advisories/GHSA-8gmq-j984-vp4r) (CVE-2026-55638), [86m2-fcxq-5q7c](https://github.com/decolua/9router/security/advisories/GHSA-86m2-fcxq-5q7c) (CVE-2026-55641), [cmhj-wh2f-9cgx](https://github.com/decolua/9router/security/advisories/GHSA-cmhj-wh2f-9cgx) (CVE-2026-56676), [x5c9-v98j-722r](https://github.com/decolua/9router/security/advisories/GHSA-x5c9-v98j-722r) (CVE-2026-56675), [vmjq-hvgq-2wv4](https://github.com/decolua/9router/security/advisories/GHSA-vmjq-hvgq-2wv4) (CVE-2026-56679), [63p9-g54h-prrp](https://github.com/decolua/9router/security/advisories/GHSA-63p9-g54h-prrp) (CVE-2026-62312), [8g4w-4ffg-8vgx](https://github.com/decolua/9router/security/advisories/GHSA-8g4w-4ffg-8vgx) (CVE-2026-56677), [5mj8-gf6m-fhw8](https://github.com/decolua/9router/security/advisories/GHSA-5mj8-gf6m-fhw8) (CVE-2026-56681) | **Host-header / reverse-proxy locality bypass** and `/codex` rewrite auth bypass; **`X-Forwarded-For` / `X-9r-Real-Ip` spoofing** of lockout and API auth; **SSRF with DNS rebinding or Authorization forwarding** (web fetch, image prefetch, OIDC test); MCP RCE; **mass assignment** in `PATCH /api/settings`. |
| **Medium (2)** | [6mwv-4mrm-5p3m](https://github.com/decolua/9router/security/advisories/GHSA-6mwv-4mrm-5p3m) (CVE-2026-56678), [32gc-64m7-hj7v](https://github.com/decolua/9router/security/advisories/GHSA-32gc-64m7-hj7v) (CVE-2026-56682) | Kiro region SSRF forwarding auth header; `X-9r-Real-Ip` lockout bypass. |

Related closed issues: [#376](https://github.com/decolua/9router/issues/376), [#742](https://github.com/decolua/9router/issues/742), [#965](https://github.com/decolua/9router/issues/965) (keys leaked via `/api/cloud/auth`, now removed). Open auth-coverage tracker: [#3669](https://github.com/decolua/9router/issues/3669).

### Anti-patterns to avoid (verified in HEAD)

1. **Locality-based auth bypass (the recurring root flaw):** `dashboardGuard.js` `canAccessPublicLlmApi` skips API-key checks for `isLocalRequest(request)`. `isLocalRequest` (lines 127–136) now checks loopback peer, `Origin`, and `custom-server.js`'s `x-9r-via-proxy` stamp and fails closed on proxy requests — patched repeatedly after `Host`/`X-9r-Real-Ip` CVEs. **Never trust IP/`Host`/`Origin`/forwarding headers for auth bypass; require credentials from loopback too.**
2. **Predictable CLI token:** derived from machine ID + public salt `"9r-cli-auth"` (`src/dashboardGuard.js:8`, `src/shared/utils/machineId.js:10`) and grants privileged route access. Use a random install secret.
3. **Default password `123456` still auto-authenticates locally:** `src/app/api/auth/login/route.js:58` falls back to `INITIAL_PASSWORD || "123456"`. Remote default-password logins get 403 `mustChangePassword` with no JWT (lines 67–87, citing CVE-2026-56679), **but local ones get a valid JWT immediately** and `src/app/login/page.js:254` displays `123456`. `src/app/api/settings/route.js:100-101` also permits password change with omitted or `"123456"` current password. (Good at HEAD: JWT secret is random 32-byte file mode `0600` or `JWT_SECRET`, `src/lib/auth/dashboardSession.js:12-25`; bcrypt + login lockout exist.)
4. **Plaintext token storage at rest:** `providerConnections.data` is plain `JSON.stringify` (`src/lib/db/helpers/jsonCol.js`) containing `accessToken`, `refreshToken`, `idToken`, `apiKey` (`src/lib/db/repos/connectionsRepo.js:65-69`). Only thinking-signature replay and MITM files use encryption. DB read or backup access exposes every provider token.
5. **Unimplemented env toggle:** `REQUIRE_API_KEY` in `README.md:1344`/`.env.example:19` is **never read from `process.env`** ([#2834](https://github.com/decolua/9router/issues/2834)). Impact is bounded by `requireApiKey` setting defaulting `true` plus `dashboardGuard` remote-key check, but it misleads deployers.
6. **CORS / query keys / proxy proto:** `Access-Control-Allow-Origin: *` on `/v1/*` (`src/app/api/v1/chat/completions/route.js:22`); `?key=` query API keys accepted (`dashboardGuard.js:149`, leaks into logs); `shouldUseSecureCookie` trusts `x-forwarded-proto`.
7. **Dangerous privileged features + telemetry:** `tunnelDashboardAccess` defaults `true` (`settingsRepo.js:28`); MITM CA and hosts elevation (`winElevated.js`); MCP plugins; web-fetch/image SSRF; DB import/export; self-update; dependency CVEs (`CHANGELOG.md` node-forge/ws/dompurify/minimatch bumps in v0.6.1, Node CVE-2026-111497 bump in `CHANGELOG.md`). Also **`src/app/layout.js` mounts Google Analytics with hardcoded ID `G-LC959F603F`** on self-hosted dashboards (`src/shared/components/DeferredGoogleAnalytics.js`) with no opt-out prop.

---

## 8. License and reuse

- **MIT**, `Copyright (c) 2024-2026 decolua and contributors` (`LICENSE:1-3`). Code and patterns are reusable **with copyright and permission notice retained**.
- **Keep notices; don't copy blindly:**
  - `public/providers/*` logos are third-party trademarks, not covered for your branding.
  - OAuth client secrets, spoofed CLI/billing fingerprints, and `claudeCloaking.js` renaming are MIT-licensed code but carry upstream ToS/ban risk that MIT does not waive.
  - Take Inter (OFL) and Material Symbols (Apache/OFL) from upstream rather than 9Router's subsets.

---

## 9. Borrow / Avoid / Skip for DuskRouter

| Decision | Item | Concrete action |
|---|---|---|
| **Borrow** | Combo builder & cards | Drag-and-drop ordered combos, searchable `ModelSelectModal`, plain strategy descriptions; provider cards with status, quota bar, cooldown countdown, and Test showing the **real error** (not `#4015`). **Always persist explicit `strategy: "fallback"`** (`#4094`). |
| **Borrow (9Router's missing piece)** | Per-request routing trace | Return and log `requested → tried A (429, 2m cooldown) → tried B (timeout) → served C (1.4s)`; store `requested_model`, `served_model`, `fallback_hops` in usage; show effective strategy per combo (solves `#5717` opacity and `#4094`/`#4249` silent overrides). |
| **Borrow** | Warm theme & hierarchy | Cream/coral palette, rounded cards, icon + plain-label sidebar, page subtitles, pre-paint theme script, static gradients (no GPU-heavy full-viewport blur). |
| **Borrow (refined)** | Error rules & locks | Separate account locks (401/403), model-scoped cooldowns (429/degraded), and request-scoped pass-through; precompile matchers; avoid bare words like `"capacity"`. |
| **Borrow** | Quota cards & timers | Normalize 5h/weekly/monthly `resetAt` windows per account; feed cached quota into routing eligibility (invalidate on 429); compute countdowns from wall clock (`resetAt - Date.now()`, fixes `#3470`). |
| **Borrow** | Universal manual OAuth fallback | Every provider offers "open URL on your PC, paste full redirect URL or code" + device code; sticky session affinity shown visibly in traces with a reset button. |
| **Avoid** | Next.js SSR + proxy + SQLite + browser/MITM monolith | Keep DuskRouter's proxy hot path lean and separate from admin UI; in-memory settings snapshots invalidated on write; batched async usage writes. |
| **Avoid** | Volatile cursor / silent state bugs | Persist rotation cursor durably and advance based on the model that **served** (`#948`); enforce every UI toggle in routing. |
| **Avoid** | String-accumulated streams, head peeking, sleeps | Stream straight through without full-text `+=` concatenation; make empty-response fallback opt-in and <2s bounded; cap first-byte timeouts and cancel losers immediately — never `sleep` on cooldowns inside requests. |
| **Avoid** | Subscription-OAuth spoofing & tool cloaking | Don't center core routing on spoofed billing headers, IDE version strings, or renamed tools. Prefer API keys and permitted OAuth; keep any subscription OAuth provider isolated as an explicitly ToS-risk-labeled plugin. |
| **Avoid** | Locality auth bypass, default password, plaintext tokens, GA | Require API keys even from loopback; no `?key=` URLs; force password setup on first run; encrypt refresh tokens/API keys with key material outside the DB; no analytics beacons. |
| **Skip** | MITM, hosts elevation, CA management | High security surface and recurring Copilot/IDE breakage for marginal gain. |
| **Skip** | `fusion` and default LLM-based `smart` routing | Fan-out+judge multiplies cost/latency and drops tools; `smart` adds an LLM call that itself can fail on `oc/jev-1.13-free`. Use O(1) rules on capability, cost tier, context size, quota. |
| **Skip** | RTK/Ponytail/Headroom/PXPIPE rewriting, Translator/Skills pages, tunnels/cloud-sync/self-update in v1 | Prompt rewriting and extra subsystems bloat the router and hide what reached the model. Keep any future prompt transform opt-in per key, off by default. |

---

## Uncertainty

- Source read only; no runtime profiling, load tests, or live OAuth verification. Memory/CPU attributions and `#2363` CLI cause are code-derived, not measured.
- Where HEAD code contradicts an open issue (`#5652`, `#2881`, `#6039`, `#2734`, `#4622` whose regex is now cached via `patternRegexCache` at `open-sse/providers/pricing.js:597-607`, and `#1692` timeout numbers), both the code path and open issue state are cited; none were re-tested against live upstreams.
- iOS PWA behavior is inferred from manifest/meta/CSS, not tested on hardware. Sibling reports `03a`/`03b` were read; `03c-9router-auth.md` was only spot-checked for overlapping OAuth claims (no contradiction found).
