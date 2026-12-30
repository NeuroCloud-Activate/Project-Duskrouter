# R3 — sertdisk/OpenCode-Model-Router: what aspects could improve DuskRouter

Date: 2026-12-23 (Wed, US Eastern). Reviewer: read-only researcher leaf.
Clone reviewed: `C:\Users\<user>\AppData\Local\Temp\opencode\sertdisk-compat` (shallow `--depth 50`), HEAD `1934ee0b1c9fd843371cb693224b0a0a4374ac96`. Nothing was executed from the clone; no secrets were printed (none found by name-only grep; the code reads only key *names* from `auth.json` — see §4).
DuskRouter baseline read first: `docs/superpowers/specs/duskrouter-decisions.md` §§19, 25, 28, 33, 34 (plus §§2–18, 20–24, 26–27, 29–32 as needed) and the current `Project-Duskrouter` tree.

**Bottom line up front:** sertdisk's router is a small, actively maintained, single-author **OpenCode in-process plugin** that gives each named agent a static primary→secondary→tertiary model chain, applied into OpenCode/oh-my config and enforced by a retry hook. It owns no routing *brain* (no judge, no tiers, no costs, no cooldowns). DuskRouter already exceeds it on every engine axis. The genuinely transferable items are three small UX/config-editing micro-patterns (visibility-mirrored picker, comment-preserving JSONC edit, variant-preservation precedence) plus one migration-warning detector. Everything else is "we already have equal or better." Details and citations below.

---

## 1. Repo facts

| Fact | Evidence |
|---|---|
| Purpose | Per-agent primary/secondary/tertiary model chains for OpenCode v2, managed by a local web UI; "Give OpenCode agent primary, secondary, and tertiary model" (`README.md:14`, `package.json:18`). |
| Language / stack | Plain JavaScript (ESM, `"type": "module"`), **zero dependencies** (`package.json:9-17,40-44`; badge `README.md:9`). Peer dep only: `@opencode/plugin >=2.6.1`, optional (`package.json:32-39`). Web UI is vanilla JS/CSS/HTML (`web/app.js`, `web/style.css`, `web/index.html`), no framework, no build step. |
| Size | **18 tracked files, ~4,641 total lines.** One monolith: `src/model-router.js` 1,982 lines / 91.6 KB contains plugin setup, catalog probing, JSONC parsing/policy, retry hook, and the HTTP server. Web UI ~1,179 lines (`app.js` 505, `index.html` 104, `style.css` 570). Test/dev tools ~843 lines (`tools/compat-test.mjs` 423, `tools/dev-server.mjs` 287, `tools/reload-test.mjs` 133). Rest is README EN/TR, CHANGELOG, LICENSE, two SVG assets, promo drafts. |
| License | MIT, © 2026 sertdisk (`LICENSE:1-3`, `package.json:31`). Low licensing risk for idea/code reuse with attribution. |
| Last activity | HEAD `1934ee0` 2026-12-23 22:53 +0300 (= 2:53 PM EST Dec 23, 2026) "fix: re-enable web UI Apply button after first use (v0.4.1)". Prior release v0.4.0 on 2026-12-17. Very recent, but only **22 commits total** in the full history (all within Oct 4 – Dec 23, 2026), single author (`sertdisk`). |
| Maintenance signals | Version 0.4.1 (pre-1.0). Semver CHANGELOG present but only two detailed entries (0.4.0, 0.4.1). No CI configuration among the 18 tracked files (no `.github/`). No test-runner script (`package.json` scripts are only `check`/`install-dev`/`dev-server`). README roadmap still lists "npm package publishing" and "cross-platform install script" as unchecked (`README.md:235-236`) even though `package.json:2` carries the scoped publish name `@sertdisk/opencode-v2-agents-model-router`. Windows-first (platform badge `README.md:8`; macOS/Linux are manual-copy paths, `README.md:65,162-168`). Code comments are predominantly Turkish. Promo/marketing drafts committed (`docs/promo-drafts.md`). |
| Integration with OpenCode | Lives **inside** the OpenCode process as a V2 plugin: entry `src/model-router.js:2010` `export default { id: "opencode-model-router", setup }`; installs by copying two paths (`tools/install-dev.ps1`, `README.md:76-83`). Uses only the plugin-facing API surface: `ctx.agent.list/transform/reload`, `ctx.model.list`, `ctx.provider.list`, `ctx.plugin.list`, `ctx.command.transform`, `ctx.session.prompt`, `ctx.session.hook("retry")`, `ctx.session.switchModel`. It never sees or rewrites HTTP traffic. |
| Tests present (not run) | `tools/compat-test.mjs` — mocked 2.6.1 ctx, temp files only, loopback port 39997, asserts state→save→apply flows including slash-containing model ids and variant round-trips. `tools/reload-test.mjs` — regression: web listener must survive plugin reload. `tools/dev-server.mjs` — standalone mock server + self-test. **Skipped execution:** the suite appears offline (mock ctx + tmpdir + loopback), but it binds a port and writes temp files, and static review was sufficient for this assessment; per brief, execution was optional. Syntax check script exists (`package.json:41` `node --check`). |

Plain verdict on scale: **tiny and young.** One 2k-line file, 22 commits, one author, pre-1.0, no CI. Actively maintained *as of today* (same-day fix), but there is no organizational depth, no release automation evidence, and several portability wart

s (hard-coded `C:\Users\Hb\...` default state path, `src/model-router.js:36`; Windows-assumed paths throughout `README.md:134-160`).

---

## 2. How it routes

### 2.1 Mechanism — static per-agent chains, humans are the judge

There is **no classifier, no LLM judge, no tier logic at all.** A human (or the agent being configured, via the `/model-router` command flow) picks, for each *named OpenCode agent*, an ordered chain of at most three model refs:

- Chain step shape: `{ providerID, id, variant? }`; dedup key is the full triple (`src/model-router.js:178-179`). The same underlying model via two providers counts as two distinct steps — this is the repo's central selling point (`README.md:36,111-119`).
- UI slots are exactly three: primary (required), secondary, tertiary (`web/app.js:7-11` `SLOT_DEFS`; chain editor `web/app.js:150-201`).
- `/model-router` in-terminal alternative: the plugin registers a command (`src/model-router.js:738-814`) that sends the *host agent itself* a 4-step instruction prompt — ask agent → primary → secondary → tertiary via OpenCode's question UI, write results to the state file, apply, summarize in 3 lines (`src/model-router.js:686-722`). The LLM is a form-filler, not a router.

### 2.2 Apply path — three ways a chain becomes live

1. **oh-my-opencode-slim present:** chains are written as native `agents.<agent>.model` arrays into `oh-my-opencode-slim.json[c]` (`src/model-router.js:1542-1604`), and oh-my’s own failover engine then owns fallback for those agents. Detection is triple-signal: `ctx` key, active plugin via `ctx.plugin.list()`, or config file existence (`src/model-router.js:274-307` `probeOhMy`).
2. **Plain OpenCode:** primary model written into existing `agents.<agent>.model` / legacy `agent.<agent>.model` blocks in `opencode.jsonc` (`src/model-router.js:1611-1744`). New agents are **never added** to host config — only agents already present are touched (`README.md:128`).
3. **Runtime transform (always):** on startup and Apply, each chain’s primary is applied via sync `ctx.agent.transform` to *every* agent OpenCode reports — including subagents and hidden maintenance agents (`compaction`, `summary`, `title`) with no config block (`src/model-router.js:639-682`). `ctx.agent.reload()` makes it live (`src/model-router.js:1749-1754`).
4. Backups: before any config write, a `.model-router.bak` copy is taken; failure to back up aborts that write (`src/model-router.js:1590-1594,1654-1659,1722-1724`). Writes themselves are plain non-atomic `fs.writeFile` (`src/model-router.js:1516,1596,1662,1730`).
5. JSONC handling is two-tier: if the host file parses as plain JSON it is rewritten with `JSON.stringify` (comments lost); if it is commented JSONC, a block-scoped regex replaces only the `"model": "..."` value and the result is **verified by re-reading** before writing (`src/model-router.js:1671-1738`). Variant preservation is explicit in both paths (`src/model-router.js:1097-1115` `primYazDegeri`; transform keeps an existing variant when the chain step has none, `src/model-router.js:661-668`).

### 2.3 Fallback / cooldown — reactive, per-session, no clocks that matter

Fallback is a **retry hook**, not a proxy walk. When OpenCode's retry machinery fires `session.hook("retry")`, the plugin:

- Classifies the error (`hataYedeklenebilir`, `src/model-router.js:847-866`): type prefixes (`provider.*` except content-filter; abort/cancel excluded), HTTP status 400–599, or a broad message regex (`rate.?limit|quota|overload|timeout|fetch failed|ECONN|ENOTFOUND|…|invalid.?request`). Note: **`invalid request` counts as fallback-worthy** — see conflict flag in §5.
- Yields to oh-my when oh-my is active *and* has a chain for that agent *and* oh-my fallback isn’t disabled (`fallback.enabled: false`, `disabled_hooks` containing `foreground-fallback`, or agent in `disabled_agents`) — otherwise the plugin itself steps in (`src/model-router.js:825-846,881-884` `ohmyZincirVar`).
- Walks the agent’s state chain from the current model, skipping anything already in this session’s tried-set, calls `ctx.session.switchModel({sessionID, model})`, adds the step to tried, and sets `event.decision = { retry: true, delay: 0 }` (`src/model-router.js:885-931`). OpenCode then re-queues the request on the new model.
- Session state is a single in-memory `Map<sessionID, {tried:Set, lastSeen}>` with 15-minute TTL eviction and a 200-entry cap (`src/model-router.js:867-868,897-910`). Chain exhaustion is **log-only**: a console line and return (`src/model-router.js:916-920`).
- **No cooldowns, no Retry-After honoring, no provider-stated reset parsing, no health marking.** A model that just 429’d is tried again by the next session immediately; rate-limit relief relies entirely on OpenCode’s own retry timing plus the chain ordering.
- Mid-stream failures are outside its model entirely: the hook reacts to OpenCode retry *events*, so whatever OpenCode considers retryable drives behavior; the plugin inspects no SSE bytes.

### 2.4 State model

- Single JSON state file at env `MODEL_ROUTER_STATE_PATH`, defaulting to a **hard-coded other-user path** `C:\Users\Hb\.config\opencode\model-router.json` (`src/model-router.js:36,169-175`) — the install script / dev tooling overrides via env; a fresh clone on another machine points at a nonexistent user profile until configured.
- Shape: `{ version: 1, updatedAt, chains: { <agent>: { primary, secondary, tertiary } } }` with refs as `{providerID, id, variant?}` (`src/model-router.js:709,1437-1521`). Save merges per-agent (other agents preserved; agent-name length ≤128 validated; ref shape validated, `src/model-router.js:1461-1479`).
- Runtime mirror: chain cache loaded at setup and refreshed after Apply (`src/model-router.js:637-643,1745-1747`) so the sync transform callback can read memory only.
- No database, no persistence of fallback attempts across sessions/restarts, no usage records.

### 2.5 Catalog & visibility — the one genuinely clever subsystem

The model picker mirrors OpenCode’s own picker `visible()` rule instead of listing everything (`README.md:56`):

- Sources: `ctx.model.list()` (primary), falling back to the local OpenCode HTTP `/api/model` with Basic auth from `service.json` (`src/model-router.js:997-1037`). Password is never logged or returned.
- Filters (`secenekFiltrele`, `src/model-router.js:510-528`): provider `disabled`, model `enabled === false`, `status` deprecated, user-hidden entries, and models whose provider looks *unconnected*. Connected-provider detection is heuristic and deliberately fail-open: `auth.json` key **names** only (`src/model-router.js:408-409`), `ctx.provider.list()`, a fixed env-var→provider map (`src/model-router.js:318`), and credential-table identity columns in `opencode.db` with token/secret/key/data columns explicitly excluded (`src/model-router.js:429-441`). Models already assigned in a chain are "protected" and always shown (`src/model-router.js:749-762`).
- Visibility rule reproduced exactly (`src/model-router.js:1128-1194`): explicit `hide`/`show` in the desktop `drafts.sqlite` store wins; otherwise models released within the last 6 months (or with unknown release time) are visible, older untouched models hidden. Read fresh from SQLite on every request.
- If filtering empties the list, it falls back to the full unfiltered catalog rather than showing nothing (`src/model-router.js:521-526`).

### 2.6 Cost / usage awareness & account weighting — none

No metering anywhere: no token counting, no prices, no budgets, no allowance polling, no per-account weights. The README narrative ("different quotas, speeds, and costs", `README.md:111`) is realized purely as *manual ordering* — the user puts the cheap/quota-rich provider first by hand. There is no dynamic rebalancing of any kind.

### 2.7 GUI / UX

- Local web UI on `http://127.0.0.1:37337`, served **by the plugin process itself** (`Bun.serve` preferred, `node:http` fallback, `src/model-router.js:1830-1927`). A `globalThis`/`Symbol.for` shared singleton with refcounting keeps exactly one listener alive across plugin reloads — the reload-survival behavior is regression-tested (`tools/reload-test.mjs`; mechanism `src/model-router.js:134-149,1771-1821,1931-1996`). Port/state/oh-my/host/web-HTML paths all env-overridable (`README.md:156-160`).
- API: `GET /api/state`, `GET /api/models`, `POST /api/save`, `POST /api/apply`, `GET /api/probe` (`src/model-router.js:1316-1766`; documented `README.md:178-184`).
- UI (`web/index.html`, `web/app.js`): agent list with chain pips + dirty dots, 3-slot chain editor with "if it doesn’t respond → next" arrows, provider-grouped searchable model drawer with full keyboard support (`aria-activedescendant`, focus restore, Esc/↑↓/Enter — `web/app.js:250-351`), toasts, connection banner with retry, an honest header showing catalog/visible/hidden counts and oh-my detection (`web/app.js:94-108`). Turkish throughout (`<html lang="tr">`, `web/index.html:2`). Desktop-oriented layout; no mobile/responsive/iOS story, no auth, no CSRF/Origin checks (loopback bind is the only boundary — see §4).
- Request logging to `model-router-server.log` beside the state file; errors sanitized and truncated, with a redaction hook for the service password (`src/model-router.js:959-985`).

---

## 3. Comparison vs DuskRouter

| Axis | sertdisk/OpenCode-Model-Router | DuskRouter (current) |
|---|---|---|
| **Routing brain ownership** | Brain (such as it is) lives **inside OpenCode** as a plugin; it mutates agent→model assignments and switches models mid-session (`ctx.agent.transform`, `switchModel`). OpenCode remains the executor of every request. | Brain lives in the **proxy container** (`crates/core` machine/selector/decide + `crates/server` pipeline); OpenCode sees only a virtual `duskrouter` provider and never learns the served model. Explicit user decision: no OpenCode plugin runtime in v1 (§2); a small role-forwarder plugin is post-v1 only (§27). |
| **JEV / tier classification** | None. Static per-agent 3-step chains chosen by a human. Same chain for a “hello” and for a hard debug session. | S10 JEV judge (`crates/server/src/jev.rs`, ~1,554 lines): `tier` + parallel `struggle` questions, `choice` rule with `complexFloor 0.4`, 8000-char prior-turn state builder, golden-vector-gated wording (§15). Mechanical struggle escalation in core (§5, §19). |
| **Session keying** | `sessionID → tried-set`, in-memory only, 15-min TTL, 200-entry cap (`src/model-router.js:867-910`). No cross-session, cross-restart, or parent/child awareness. | `crates/server/src/sessions.rs` keyed on real OpenCode identity (`x-opencode-session-id` per session; affinity value shared parent/child, §14), pin/cooldown/loop state persisted in SQLite with TTLs and warm-affinity windows (§5/§14). |
| **Failover semantics** | Reactive: waits for OpenCode retry event, classifies by regex/status, `switchModel` + `delay: 0`. No cooldowns, no pre-commit peek, no last-alive protection, exhaustion = log line. `invalid request` treated as fallback-worthy. | Pre-commit peek (headers withheld until first real chunk), bounded walk (default 4 attempts), 240 s error-class cooldowns, provider-stated resets honored to the second (§25, `crates/server/src/limits.rs`), never-cool-last-alive for guessed cooldowns, `503 + Retry-After` / `400 + x-should-retry:false` contract (§14.5, §19, `crates/server/src/failover.rs`). |
| **Provider native-API handling** | Not applicable — operates purely at OpenCode model-ref level (`provider/id#variant`); OpenCode owns wire format. No concept of native API per model. | Native-API-only per (connection, model) from provider catalogs (`api`/`recommended_api`), unknown = ineligible (§28, §30); single sanctioned OpenAI-chat→Anthropic translator (`crates/server/src/anthropic.rs`); Responses passthrough without conversion. |
| **Identity relaying** | Not applicable — in-process, so OpenCode’s own identity handling is untouched. Reads local credential stores’ *names/shape* for picker filtering only. | Relays real OpenCode harness headers verbatim to Go/Zen, never synthesizes them (§29A); strips all harness identity on Anthropic/Claude-bridge paths (§32, `claude_bridge.rs`); §30 pins the no-identity Go behavior (`400 MissingSessionID` accepted, never fabricated). |
| **Accounting / budgets** | None. No usage, cost, savings, budgets, or rate-limit awareness of any kind. | Full accounting: `usage.cost` returned per response, SQLite decision log purposes ledger, Savings screen with API-vs-Actual two-price views (§16, §23), per-virtual-key budgets with `402` refusal (§18.1), Go allowance weights (§20, §34). |
| **GUI** | Vanilla 3-slot chain editor + drawer on loopback:37337. Good keyboard a11y in the drawer; Turkish; desktop-only; **unauthenticated** mutating endpoints; no mobile, no activity/explanation views, no dry-run. | `crates/server/src/gui.rs` (~5,443 lines per spec §13 layout): password auth + CSRF, warm-theme design system, 390 px mobile bottom-nav, Routers/Roles/Models/Activity/Savings screens, dry-run “Try it”, live “Why?” decision feed (§9/§16). |
| **Security posture** | Loopback-only bind (both adapters hard-pin `127.0.0.1`, `src/model-router.js:1836,1921`) — the main control. No GUI auth, no CSRF token, no Origin/Host check on `POST /api/save|apply`, so any local process can rewrite the user’s OpenCode/oh-my config and state file. Non-atomic writes. Positives: backs up before writing and aborts on backup failure; reads only credential *names*, explicitly excluding token-ish columns; error strings sanitized/redacted. | Auth required including loopback (§4): argon2id password login, `HttpOnly` cookie, CSRF on all state-changing calls, Origin/Host allowlist, login rate-limit, security headers; `/v1` client keys with profiles/budgets (§18); SSRF guard module (`crates/server/src/ssrf.rs`), secret redaction filter, secrets only in `/data/secrets.json`, atomic config saves (§4, §5). |
| **Catalog** | Mirrors OpenCode picker visibility (hide/show + 6-month recency + disabled/deprecated), heuristic connected-provider detection, fail-open. No prices/limits/native-API facts. | Provider-fed catalog (`crates/server/src/catalog.rs`): per-connection `/models` imports, prices, context/output limits, native-API facts, free-variant handling, price-step badges (§6, §20, §28/§30). |
| **Tests** | Mock-ctx compat suite + reload regression + dev-server self-test; all on temp files; no CI, no runner script. (Not run for this review.) | 235 core `#[test]`s + golden vectors incl. S10 parity gates, refusal/security suites (§12, §15); verification via `rust-anything` replay (§17, §19). |

Note on the brief’s module list: `crates/server/src/situation` does not exist in the current `Project-Duskrouter` tree (server modules present include `adapter, anthropic, api, auth, catalog, claude_bridge, config_store, connections, context_fit, failover, gui, jev, keys, limits, main, mcp, pipeline, pricing, proxy, redact, sessions, ssrf, store, upstream`). “Situation” comparisons above therefore map to `sessions` + `pipeline` state handling; flagging the name mismatch rather than inventing a module.

Scale honesty: DuskRouter’s server+core Rust tree is roughly an order of magnitude larger (server alone: `api.rs` 5,393 lines, `gui.rs` 5,443, `upstream.rs` 3,073, `proxy.rs` 2,598, `adapter.rs` 2,538 …). sertdisk’s entire repo is 18 files / ~4.6k lines. This is a configuration convenience plugin, not a routing engine competitor.

---

## 4. Pull list — prioritised

### Genuinely new ideas worth importing (small, targeted)

| # | Pull | Size | Risk | Why / what we’d change |
|---|---|---|---|---|
| P1 | **Visibility-mirrored picker filter.** Mirror OpenCode’s `visible()` rule (explicit hide/show → last-6-months → older hidden; plus disabled-provider / `enabled:false` / deprecated filtering) when presenting model choices — see `src/model-router.js:510-528,1128-1194`, claim `README.md:56`. | small | low (correctness: verify the 6-month rule still matches installed OpenCode 2.6.6 before trusting it; DuskRouter already has live-capture discipline, §14) | Our catalog is connection-driven (§6) and intentionally hides unconnected providers, but the *OpenCode-facing* experience can still confuse: a model visible in DuskRouter’s GUI may be one the user hid in OpenCode’s picker, and vice-versa. Adding an “also show what OpenCode shows” filter/badge in the catalog picker (and in the generated `opencode.jsonc` snippet review) closes that parity gap. Implement in `catalog.rs` as a filter flag fed by provider catalog facts we already store; do **not** port the SQLite-scraping — read visibility from OpenCode-facing sources we control. |
| P2 | **Comment-preserving surgical JSONC edit + read-back verification** for host-config writes — `src/model-router.js:1671-1738`. | small–medium | low–medium (their regex `[^}]*` breaks on nested objects inside an agent block; port the *pattern* — block-scoped replace + verify-by-reread + abort-on-mismatch — not the regex verbatim) | We already decided the connector must be JSONC-safe and never strip comments (§10) and config saves must be atomic (§5). sertdisk is working proof of the surgical-edit half; our Rust implementation should adopt: (a) edit only the targeted value in place, (b) re-read and verify the written value equals intent before reporting success, (c) backup-first with abort-on-backup-failure (they do this at `src/model-router.js:1590-1594` — matches our §5 `.bak` discipline; keep our atomic tmp+rename on top). |
| P3 | **Variant-preservation precedence on save:** (a) previous state same model+variant → keep; (b) else live assignment same model+variant → keep; (c) else write variant-less — `src/model-router.js:1480-1502`; same idea in the transform (`src/model-router.js:661-668`) and host-write path (`src/model-router.js:1097-1115`). | small | low | DuskRouter already parses/preserves `#variant` in core (§3, `parse_ref`); the transferable micro-rule is the *GUI save precedence*: when a user re-picks the same model in a slot without touching variant, don’t silently drop the live variant to “none”. Cheap to encode in `panel_save`/GUI save path; add a golden case. |
| P4 | **oh-my-opencode-slim co-existence detection — warning only.** Triple-signal detection (plugin list / ctx key / config file) plus “oh-my fallback disabled?” checks — `src/model-router.js:274-307,825-846`. | small | low | During cutover (§10 manual, reversible) the dangerous failure is *double-apply*: oh-my failover + DuskRouter walk fighting over the same session. A GUI/setup warning (“oh-my-opencode-slim detected with active fallback — switching models may double-apply; disable one”) is cheap insurance using exactly their signal set. Detection only — **not** adopting their routing role (see conflicts). |
| P5 | **Assigned-always-visible protection + honest catalog counts in the picker.** Models already used in a chain stay selectable even if their provider looks disconnected (`src/model-router.js:749-762` “korumali” set); header shows catalog/visible/hidden counts (`web/app.js:102-104`); empty-filter falls back to full catalog instead of a dead end (`src/model-router.js:521-526`). | small | low | Directly applicable to our searchable catalog dropdown (§9): never let a health/visibility filter hide a model already placed in a tier (that strands saved config), and show the counts so filtering is explainable. Fits §34’s “explainable, never opaque” rule. |
| P6 (negative pull) | **Reject their error classification as a fixture source.** Their fallback regex includes `invalid.?request` as switch-worthy (`src/model-router.js:862`) and any 4xx–5xx status (`src/model-router.js:860`). | small (test-only) | medium **if copied**; zero if quarantined as negative cases | Add these exact shapes as *must-not-fallback* fixtures in failover/limits tests: invalid-request 400s and non-limit 429s must never walk (§14.5 non-retryable `400 + x-should-retry:false`; §25 “a 429 that is not a limit gets no cooldown”). This turns their weakest point into regression armor. |

### Things we already have equal or better — do not import

- **Routing engine:** static 3-step chains vs JEV tiers + struggle + pin/cooldown state machine (§5/§15/§19). Not close.
- **Failover semantics:** reactive retry-hook + `delay: 0` + log-only exhaustion vs pre-commit peek, stated-reset cooldowns, last-alive guard, `503/Retry-After` contract (§14.5/§19/§25). Their hook also *depends* on OpenCode retry-event behavior DuskRouter deliberately bypasses.
- **Cost/usage/budgets:** absent vs §16/§18/§23/§34 accounting stack.
- **Native-API & identity handling:** not applicable to them; core DuskRouter differentiators (§28–§32) with no counterpart to borrow.
- **Security:** unauthenticated loopback config-writing API vs §4/§18 full auth model (see conflict below). Their backup-before-write and credential-name-only reads are the only elements already subsumed by our §5/§4 rules.
- **GUI:** functional but desktop-only, Turkish, no auth/mobile/explainability vs §9/§16 screens. One borrowable interaction detail (drawer keyboard pattern, `web/app.js:276-351`) — our searchable dropdown spec (§9) already demands keyboard+touch parity; their `aria-activedescendant` implementation is a reference, not a gap.
- **Plugin-reload-surviving server:** clever (`globalThis` singleton, `src/model-router.js:134-149`) but solves a problem a standalone Rust binary doesn’t have. Skip.
- **`/model-router` LLM-asks-questions flow:** writes state via prompt injection into the user’s session (`src/model-router.js:686-722`). We have a real GUI + dry-run; do not route configuration through chat prompts.

### Conflicts with DuskRouter decisions (cite §)

| sertdisk behavior | Conflicts with | Disposition |
|---|---|---|
| Plugin owns routing inside OpenCode (transform + `switchModel`) | §2 (no plugin runtime v1), §27 (post-v1 small forwarder only) | Reject as architecture; P4 keeps detection only. |
| Static per-agent chains, no tiers/judge | §15 (S10 JEV is the brain), §26 (tiered seed routers) | Reject as brain. Acceptable only as evidence that a 3-slot *presentation* is legible — our Roles screen already allows up-to-7 lines with “+ Add line” (§9); no change needed. |
| `invalid request` and blanket 4xx–5xx treated as fallback-worthy | §14.5 (non-retryable 400s), §25 (non-limit 429 ≠ cooldown) | P6: negative fixtures only. |
| Unauthenticated loopback `/api/save|apply` mutating user config | §4 (auth required including loopback; CSRF; Origin/Host) | Reject pattern; keep §4. |
| `JSON.stringify` rewrite of host/oh-my config (comments destroyed on the JSON path) + non-atomic `writeFile` | §5 (atomic save, `.bak`), §10 (JSONC-safe, never strip comments) | P2 adopts only their JSONC-regex path discipline, upgraded with atomic rename. |
| Hard-coded `C:\Users\Hb\...` default path | §8/§13 (container `/data`, repo-portable layout) | Note as quality signal; no action. |
| No cooldowns; immediate re-try of a just-limited model | §19 (first-output deadlines, cooldown discipline), §25 (provider-stated resets honored to the second) | Reject; our `limits.rs`/`failover.rs` already implement the stronger rule. |

### Licensing / overall risk

MIT © sertdisk — reuse of ideas or small code fragments is low-risk with attribution. The larger risks are *correctness by transplant*: their regex error classification, their `[^}]*` JSONC regex, and their 6-month visibility rule are all environment-specific heuristics that must be re-verified against installed OpenCode 2.6.6 before any adoption (consistent with §14 capture-first discipline). No security-sensitive code needs transplanting; P1–P5 are all small, isolated, and testable offline.

---

## 5. Method & limits of this review

- Read-only: shallow clone to Temp, `git log/ls-files`, file reads of `src/model-router.js` (full, 1,982 lines), `web/app.js`, `web/index.html`, `README.md`, `CHANGELOG.md`, `package.json`, `LICENSE`, and heads of `tools/*.mjs`. No execution of clone code, no writes into the clone, no secrets printed (grep was name/pattern-only; none found). lean-ctx was loaded and memory-searched first; ctx tools refused paths outside the worktree root, so native read/shell were used for `Project-Duskrouter` and the Temp clone (disclosed here per local convention).
- DuskRouter comparisons are grounded in the decisions spec §§2–34 and current module inventory/sizes in `Project-Duskrouter/crates/{core,server}`; `situation.rs` does not exist under that name (see §3 note).
- Uncertainties: (1) the 6-month visibility rule is asserted from OpenCode source (`packages/app/src/context/models.tsx`, referenced at `src/model-router.js:453`) but not re-verified against the installed 2.6.6 build in this review; (2) commit count (22) comes from a `--depth 50` clone whose total history is 22 commits, so it is the full history, but GitHub-side metadata (stars, issues, forks, npm publish state) was not queried; (3) sertdisk test-suite pass/fail state is unknown — tests were read, not run.

**Finished:** reviewed sertdisk/OpenCode-Model-Router (18 files, MIT, v0.4.1, HEAD 1934ee0) against DuskRouter decisions §§19/25/28/33/34 and current modules; top pulls are P1 visibility-mirrored picker, P2 comment-preserving JSONC edit, P3 variant-preservation precedence.
Skipped: running the clone’s mock test suites (static review sufficient; they bind loopback ports) and GitHub-repo metadata (stars/issues) — neither changes the pull list.
Risk to know: the clone’s heuristics (error regex, 6-month rule, JSONC regex) are transplant hazards if copied without re-verification against installed OpenCode 2.6.6.
