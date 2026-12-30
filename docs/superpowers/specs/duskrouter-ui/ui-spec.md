# DuskRouter UI spec

Single-page app shipped as one self-contained HTML file in production (external `/assets/app.js` under strict CSP), served by the DuskRouter server on LAN at `http://<host>:4141`. Identity: warm charcoal "workbench" cards with sand folder-style section tabs, honey accent, one primary button max per visible view. Dark only. No box-shadow, no gradients, no backdrop blur, no emoji, no drag-and-drop, no `window.confirm/alert/prompt`.

## 1. Layout and grid

Desktop ≥760px: sticky header bar (brand + tagline, top nav, settings gear); content centered `max-width: 1200px` with `var(--section-gap)` (24px) between cards. Below 760px: top nav hides, a fixed 5-item bottom nav appears (`var(--bg-bar)` border-top), Settings reachable only via the header gear.

| Zone | Desktop ≥760px | Mobile <760px |
|---|---|---|
| Header | sticky top, full nav + gear | sticky top, brand + gear only |
| Bottom nav | hidden | fixed bottom, 5 items, ≥60px tall, safe-area padding |
| Tier grid | 2×2 cards | 1 column |
| `.grid-2` / `.home-grid` | 2 columns | 1 column |
| Today's numbers | 4 tiles in a row | 2×2 tiles |
| Tables | real `<table>` with sticky-less headers | stacked cards, `td::before` labels |
| Save bar | sticky bottom 12px | sticky bottom 68px (above bottom nav) |
| Feed rows | 4-cell top row | stacked cells, label/value pairs |

`?frame=390` wraps the shell in an exact 390px centered column (`body.is-framed`) and mirrors every mobile rule under `.app-shell.frame-390`, so deterministic screenshots and the self-test see true mobile layout even in a wide window.

## 2. Navigation

Hash views: `#wizard`, `#home`, `#routers`, `#roles`, `#models`, `#activity`, `#savings`, `#settings`. Each hash opens directly on load; no hash defaults to `#home`. Desktop top nav carries Savings; mobile keeps the 5-item bottom nav and reaches Savings from Home's "Est. savings" tile (`#home-savings-tile`). Nav switches views without reload (`history.replaceState`, `aria-current="page"`, scroll reset). Wizard steps 1/2/3 switch inside the wizard panel. Router tabs (`Auto` + named routers), Models sub-tabs (`Connections`/`Catalog`) and any future tab groups use one ARIA tablist pattern: `role="tab"` buttons, `aria-selected`, roving `tabindex`, ArrowLeft/Right/Home/End, Enter/Space activates.

```
Desktop 1440px                          Mobile 390px
+------------------------------------+  +--------------+
| DuskRouter  Home Routers Roles ... |  | DuskRouter  ⚙|
+------------------------------------+  +--------------+
| [Right now]      [Switch to Live]  |  | [Right now]  |
| Today's numbers: 4 tiles           |  | 2x2 tiles    |
| Your routers    | JEV judge        |  | stacked      |
| Latest 8 picks                     |  | [Save bar]   |
+------------------------------------+  | Home Routers |
                                        | Roles Models |
                                        | Activity     |
                                        +--------------+

Routers desktop                       Routers mobile
+--[ Router settings ]---------------+ +--[ Router settings ]
| Name  Mode  Connections chips      | | Name  Mode (stacked)
+------------------------------------+ +---------------------+
| +-- SIMPLE ----+ +-- MEDIUM -----+ | | +-- SIMPLE --------+ |
| | Primary 1of4 | | Primary 1of3  | | | | Primary share line|
| | [deepseek#max| | [muse-spark]  | | | | [deepseek][litellm]|
| | [litellm .11]| | ↑ ↓ ×         | | | | ↑ ↓ ×            |
| | ↑ ↓ ×        | |               | | | +------------------+ |
| +--------------+ +---------------+ | | [All saved][Save] |
| [All saved][Discard][Save]         | | [bottom nav]      |
+------------------------------------+ +---------------------+
```

## 3. Screens

**Wizard** — 3 steps (welcome → connect → starter setup). Connect step has per-connection Test buttons showing OK state (`deepseek-v4.1-flash replied in 612 ms`) and an error example (`401 · Key rejected`). Finish opens Home. Steps switchable inside the view via the tab pattern; Prev disabled on step 1.

**Home** — mode card: headline reflects Shadow vs Live ("You're routing smartly — Shadow is watching." / "You're Live — you're routing smartly."), one primary `Switch to Live`, two-step inline confirm before switching. Today's numbers: requests today, est. savings vs `litellm/claude-sonnet-5-6` tagged `Shadow estimates`, est. cost, model stay (warm pin / cache-hit rate). Router list rows with mode chip and per-tier usage percentages. JEV judge card: model on LAN (`torchcast-decision-4b-v1.3` at `http://192.168.2.11:8013/v1/systemone`), median latency p50/p95, budget 2000ms, in-flight cap 1, note that a timeout falls back to heuristic tiering so chats never hang.

**Routers** — tab strip per router; settings card (name input, mode pill radio, connection include chips); four tier cards named `Simple`, `Medium`, `Complex`, `Maximum` (config keys `SIMPLE`, `MEDIUM`, `COMPLEX`, `REASONING`); each card lists rank lines `Primary`, `Fallback 1…6` (max 7); same-model side-by-side share lines with connection chips and `Free first` tag; `↑ ↓ ×` per row and `+ model` per cell; collapsible Advanced rules (rule choice/cumulative/argmax with live explanation, complexFloor, cumThreshold, struggleThreshold, escalationCap, context limit override, shadow baseline, re-pick-after-compaction, per-router JEV override); import warning banner explaining `claude-agent/...` stays native in OpenCode (Claude Code CLI on the PC), never a DuskRouter tier; Try-it box with two canned samples producing predicted tier chip, per-tier probability bars + values, chosen model, rule outcome and rank-line walk trace; sticky Save/Discard bar carrying the view's single primary button. Default seed ships two ready-made, editable named routers alongside the built-in Auto: **Lead-Agent-Router** (SIMPLE / MEDIUM / COMPLEX / REASONING tiers mirroring the Agentic-Lead setup, strongest model reserved for REASONING) and **Sub-Agent-Router** (every tier: `opencode-go/muse-ember-1.1` first, fallback 1 `opencode-go/deepseek-v4.1-flash`, fallback 2 `claude-haiku-5-5` on LiteLLM). Both are ordinary routers — rename, re-tier or delete them like any other. Both seed routers use available free-tier usage first: the free variant (for example `muse-ember-1.1-free`) is listed above its paid counterpart, with the paid model as fallback. That is the only seed UI note — there is no new control for it.

**Roles** — a reserved status line (no v1 controls): "Agent routing: off (plugin not connected)", reserved for the post-v1 OpenCode plugin that forwards every agent/subagent call to DuskRouter. It sits flat on the Routers screen beside the v1 banner. **v1 banner:** OpenCode's own task-router (policy v3: explorer → researcher → implementer → task-reviewer → re-reviewer → adversarial-reviewer → final-reviewer) stays in charge; opt-in checkbox reveals the exact `router-policy.json` snippet and the host command (`scripts/connect-opencode.ps1 -EnableRoles`) you run yourself with backup — the container never edits host files. Route cards carry selectable role chips (`default`, `explorer`, `researcher`, `implementer`, `task-reviewer`, `re-reviewer`, `adversarial-reviewer`, `final-reviewer`); select ≥2 chips from different routes → Merge selected; Auto-group merges cards with identical model lines; each card has ≤7 rank lines with ↑ ↓, remove, Add line, Group by model. A provider-stated limit is shown wherever status appears as one flat line, "limited until `<time ET>` (`<source>`)" (for example "limited until 3:00:00 PM EST (OpenCode Go 5-hour window)") — on the Cooldown card, the connection card and the affected Activity row. Honouring a stated reset is not a guessed cooldown and is never shown as one; a Clear action sits on that same line and needs the `edit_routing` permission (admin profile or master key). Cooldownn card: numeric field (default 240000ms = 4 min) with 1m/2m/4m/10m presets; never cools the last alive candidate. Error-pattern chips with add field. Save bar.

**Models** — sub-tabs `Connections` and `Catalog`. Connections: one card per connection — base URL, API key masked (`Saved (••••k9Qx)` placeholders only, Show/Hide toggle), test-model field, `Test & save` (OK and error example states), per-connection extras. OpenCode Go card shows 5h/weekly/monthly usage meters with reset times labelled EST; Each Go card shows its plan name (Go, Go Plus or a custom name, free text) and its remaining 5-hour usage ("12% used · 88% left", polled every 120 s); a usage read that fails says so rather than guessing. Above the card grid, one flat "OpenCode Go plans" card lists every Go connection’s plan and remaining 5-hour usage and carries the single switch "Share load across Go plans": on by default with two or more Go connections and forced off when fewer than two exist (turning it off is never silent). The switch’s one risk line reads: "OpenCode’s terms forbid using multiple accounts to circumvent usage limits; grouping your own paid accounts is your call." No submenus, no extra screens. LiteLLM (.11): spend meter, `x-litellm-num-retries: 0` (DuskRouter owns failover), healthy-only refresh. Ninfer-Live: local, $0, excluded from paired savings. OpenRouter: 401 error example, no key material echoed. Add-connection form with per-type URL defaults. Catalog: search box (`GET /api/catalog?q=`), connection + capability selects, Free-only chip, 8-row sample (ref, price/1M in/out/cached, context, capabilities, price-step badge), count note that production search is server-side and pages.

**Activity** — "Why model?" feed. Filters: tier chips (All/Simple/Medium/Complex/Maximum), router select, result select (ok/failover/shadow), model-contains search. Each row: time labelled EST, router, tier chip, served model with variant, one-line why, status icon+word. Expandable `Why?` trace shows: JEV probability bars per tier (or "cached/skipped"), rule outcome, pin kept, struggle escalation when present, cooldown skips, attempt chain (`tried muse-ember (429, cooled 4m) → glm-4.7-flash`), Router overhead ms and Upstream TTFT ms shown separately, tokens, cost and savings. Shadow rows labelled `Shadow estimates`. Savings banner counts paired rows only. CSV/JSONL export. Empty state: "No matches — nothing is broken."

**Savings** (`#savings`, verdicts §16) - range chips Today/7d/30d/All (default 7d, `aria-pressed`, announced on change) plus one price-basis toggle, `API price` (default) vs `Actual`, US Eastern (EST) labels. `Actual` prices subscriptions: exact for OpenCode Go (from each request’s own allowance and list-cost fields), estimated for BYOK and LiteLLM connections; the figure caption names the basis ("Basis: API price" / "Basis: Actual — estimated for BYOK and LiteLLM connections; exact for OpenCode Go") so an estimate is never mistaken for a list price. Headline card: "DuskRouter saved $X [range]" plus the sentence "If you always used [baseline model], you'd have spent $Y; DuskRouter spent $Z; saved $X (N%)." Baseline is the router's `baselineModel` (default: priciest COMPLEX-tier model, never Maximum), summed over **paired** rows only (both actual and baseline prices present, deduped by request id); unpaired rows show cost with "not priced / excluded" and never enter totals. Tags state the counted fraction and "Includes Shadow estimates". Cost-by-model table (desktop table, mobile stacked cards): model (chip with conn, baseline row flagged), requests, tokens in/out, cost, baseline cost, saved. Tier distribution: Simple/Medium/Complex/Maximum counts + share bars (`.meter` + tier fill classes) - most requests cheap, few expensive proves routing works. Cache + latency tiles: prompt-cache read/write tokens, cache hit rate, cache savings; added overhead p50/p95 shown **separately** from upstream TTFT p50/p95. Body swap on range change is `#savings-body`, headline in `#savings-headline`; the basis toggle re-renders the same body with the alternative basis and does not fetch a second shape (`GET /api/savings?range=&basis=api|actual`).
**Settings** - security snapshot banner (argon2id, HttpOnly SameSite=Lax cookie, 12h idle expiry, CSRF on every change, 5/min login). Password card (current/new/confirm, 12+ chars, inline errors). **Virtual keys card** (`#keys-card`, one card, no nested settings): a table of virtual keys (name, owner label, profile, created, last used, optional budget) with a Revoke action per key (two-step inline confirm, takes effect at once). Create-a-key takes name, optional owner label, a profile selector (built-ins Chat — default, Viewer, Admin — plus a custom mix with its own name and permission checkboxes; editing a custom profile applies to its keys at once, and a profile in use cannot be deleted) and an optional admin-only budget (dollar cap, daily or monthly; no budget = uncapped, over budget → 402 with Retry-After). The new key text is shown **once** in a highlighted box with Copy; only its SHA-256 hash is stored, so no reveal action exists anywhere. The card states once, plainly: "Admin only: provider addresses and keys, profiles, backup and restore, and the master key stay with the master key or this signed-in admin session. Virtual-key profiles never reach them." The Admin profile manages keys (create/set profile and budget/rename/revoke) but grants none of those master-key-only actions. Owner labels also drive the per-user cost split on the Savings and Keys screens. OpenCode snippet: copy button with plain-HTTP fallback (select-all textarea) since clipboard API is blocked on HTTP LAN. **MCP / API access card** (`#mcp-card`): MCP URL `http://<host>:4141/mcp` (PC: `http://127.0.0.1:4141/mcp`) with Copy, stdio command `duskrouter mcp-stdio` (needs a key too: `DUSKROUTER_API_KEY`, same profile levels), bearer key is any virtual key or the master key, shown once at creation in the Keys card and never again (never a `?key=` query), registration snippet `{ "mcpServers": { "duskrouter": { ... } } }` with Copy + plain-HTTP textarea fallback, and `GET /api/openapi.json` (OpenAPI 3.1) URL with Copy - the same URL the README documents. The OpenCode snippet card cross-links this card. There is no reveal endpoint for any key. MCP exposes 14 tools (backup/restore are REST and GUI only, never MCP tools, and no MCP tool creates a key); optional resources `duskrouter://config`, `duskrouter://routers`, `duskrouter://decisions/recent`. Phone QR card: real QR version 2-M encoding exactly `http://192.168.2.63:4141` as static SVG in `--section-tab-bg`/`--section-tab-text` (10.20:1); "add to Home Screen" note; plain-HTTP warning. Backup: export (secrets opt-in with confirm), import validates then writes atomically; restore never imports the admin password, master key or virtual keys. Advanced: JEV timeout (hard cap 5000ms), in-flight cap, prompt logging (off by default, sensitive), remote-JEV guard (private/loopback only by default). Reset config: type `RESET` unlocks inline confirm; keeps `config.json.bak`, never touches `secrets.json` or history.

## 4. Components and tokens

| Component | Tokens |
|---|---|
| Card | bg `--surface-1`, border `--border-strong` |
| Tile / row inside card | bg `--surface-2` |
| Section tab (sand) | bg `--section-tab-bg`, text `--section-tab-text` (10.20:1) |
| Button primary | bg `--btn-primary-bg`, text `--btn-primary-text` |
| Button secondary | bg `--btn-secondary-bg`, text `--btn-secondary-text`, border `--btn-secondary-border` |
| Button danger / quiet | `--btn-danger-*`, `--btn-quiet-text` |
| Disabled | bg `--btn-disabled-bg`, text `--btn-disabled-text` |
| Input / field | bg `--field-bg`, border `--border-strong`, focus ring `--focus-ring` 3px offset 2px |
| Tier chip | fill `--tier-{t}-fill`, text `--tier-{t}-on`, radius pill |
| Tier text/icon on surfaces | `--tier-{t}-color` on `--bg-page`/`--surface-1`/`--surface-2` only |
| Status | icon + word on surface: `--status-{ok,warn,error,info,idle}` |
| Meter fills | classes `.fill-sage` / `.fill-honey` / `.fill-coral` / `.fill-slate` (map to `--tier-{simple,medium,complex,reasoning}-fill`/`-border` tokens - there are no `--fill-*` tokens); width only via inline style |
| Save bar | bg `--surface-1`, border `--border-strong`, sticky |
| Toast | bg `--surface-1`, left border `--status-ok` |

Typography: body `--text-md` (16px) minimum everywhere including inputs; secondary `--text-sm`; captions `--text-xs`; section headings bold `--text-lg` (20px); page titles `--text-xl` (24px); hero numbers `--text-2xl`. Weakest allowed text pair verified at 4.501 (`--tier-simple-color` on `--surface-2`). Icons: inline SVG `currentColor`, `stroke-width="2.5"`, round caps/joins; tier bars are solid-fill SVG (filled = earned, outlined = not), never Unicode symbols (emoji risk on iOS).

## 5. Rank lines and reorder

Router identity: the picker shows `duskrouter/Auto` (capital A) for the built-in Auto router, while the request body sends model `Auto` (named routers keep lowercase slugs, e.g. `duskrouter/deep-work`).

One line per model slot: `Primary`, `Fallback 1…6`. Models sharing an ID across connections render side-by-side on one line (shareGroup) with one shared ↑ ↓ set and per-cell `×`. Reorder is buttons only (HTML5 DnD is broken on iOS touch); keyboard users tab to the button and activate — the row moves in DOM and an `aria-live="polite"` region announces "Moved X line up in SIMPLE". Roles cards use identical semantics. Merge/group are explicit buttons; chips never move silently.

## 6. Picker UX

Searchable dropdown fed by `GET /api/catalog?q=…` — server-side filtering and paging so the browser never loads the full model map. Type-to-filter list (not a giant `<select>`), ArrowUp/Down moves options, Enter/Space picks, Escape closes and returns focus to the trigger; options are full-width ≥44px for touch. "Show all from connection" loads the next page. Connection chips gate which pools a router may use; LiteLLM/OpenRouter never auto-grouped.

## 7. State design

Edits are client-side preview until Save; the sticky bar shows dirty (`● Unsaved changes`) vs clean (`✓ Saved`) state; Discard restores the saved snapshot. Save issues a partial `PUT /api/config` merge with optimistic concurrency (`revision` field, 409 conflict → reload prompt, never silent clobber). Destructive actions use two-step inline confirms. Secrets live in `secrets.json` (0600); API responses carry only `configured: true` + last-4 hint.

## 8. Accessibility and iOS

- Every interactive target ≥44px (`--touch-min`); checkbox rows use the whole label as target.
- Focus always visible (`:focus-visible`); no hover-only affordances.
- `aria-current="page"` on nav; `aria-live="polite"` for announcements and filter counts; tab lists per §2.
- Contrast only from theme.md's allowed pairs; `--tier-*-color` never on `--surface-3`/`--bg-bar`/`--field-bg` as a token pair.
- Safe areas: `env(safe-area-inset-*)` on header, bottom nav and save bar.
- Non-secure HTTP LAN: clipboard API may fail → fallback select-all textarea; no service worker caching `/api/...` (always fresh state).
- CSP: production `script-src 'self'` with external `/assets/app.js`; boot data, if inlined, as one escaped `<script type="application/json" id="boot-data">` with `<` escaped to `\u003c` (prevents `</script>` breakout). The mockup inlines JS solely for one-file preview.

## 9. Screen → API map

| Screen | Endpoints |
|---|---|
| Wizard | `POST /api/setup/bootstrap`, `POST /api/auth/*`, `POST /api/providers`, `POST /api/providers/{id}/test`, `POST /api/jev/test` |
| Home | `GET /api/overview`, `GET /api/jev/status`, `GET /api/routers` |
| Routers | `GET/POST /api/routers`, `PUT/DELETE /api/routers/{key}`, `POST /api/dry-run`, `GET /api/catalog` |
| Roles | `GET/PUT /api/config` (roles), `GET /api/catalog` |
| Models | `GET/POST /api/providers`, `POST /api/providers/{id}/test`, `DELETE /api/providers/{id}`, `POST /api/providers/{id}/models/refresh`, `GET /api/catalog`, `POST /api/catalog/refresh` |
| Activity | `GET /api/decisions`, `GET /api/decisions/stream`, `GET /api/decisions/export.csv` / `.jsonl` |
| Savings | `GET /api/savings?range=7d` (ranges `today`/`7d`/`30d`/`all`); optional `GET /api/savings/stream` (SSE) |
| Settings | `POST /api/auth/password`, `GET/PUT /api/config`, `POST /api/config/reset`, `GET /api/opencode/snippet`, `GET /api/backup`, `POST /api/backup/restore`, `PUT /api/jev/config`, `GET /api/openapi.json` (OpenAPI 3.1), `GET/POST /api/keys`, `DELETE /api/keys/{id}`, `GET/POST/PUT/DELETE /api/profiles`, MCP Streamable HTTP `/mcp` + stdio `duskrouter mcp-stdio` |

`GET /api/savings?range=&basis=` returns (basis `api` = list token price; `actual` = subscription value, exact for OpenCode Go, estimated for BYOK/LiteLLM) `{ range, baseline_model, total_requests, paired_requests, total_cost, baseline_cost, saved, saved_pct, by_model:[{model,requests,tokens_in,tokens_out,cost,baseline_cost,saved}], by_tier:{SIMPLE:{count,share},...}, cache:{read_tokens,write_tokens,saved}, latency:{p50,p95} }` - `baseline_cost`/`saved` are `null` on unpaired rows and excluded from headline totals. Auth: a virtual key or the master key as `Authorization: Bearer …` for `/v1/*`, `/api/*` and MCP (GUI session cookie also accepted); never `?key=`. Every key carries exactly one profile (permissions `chat`, `read`, `edit_routing`, `run_tests`; built-ins Chat default, Viewer, Admin, plus custom mixes). Profile permissions never grant master-key-only actions (provider addresses/keys, profiles, backup/restore, whole-config write, auth settings, master rotation).

**Requested API additions:** `GET /api/setup/status` (wizard resume state), `GET /api/network` (LAN URL + QR payload), `revision`/409 optimistic concurrency on `GET/PUT /api/config`, virtual-key/profile endpoints (`GET/POST /api/keys`, `DELETE /api/keys/{id}`, `GET/POST/PUT/DELETE /api/profiles` — master-key/GUI-admin only; `POST /api/keys` returns the plaintext once, there is no reveal endpoint), and `GET /api/savings?range=&basis=` (`api` default, `actual` = subscription value).

## Palette hexes (contract)

`theme.md` names only `#181716` outside `theme.css`; the three palette sets below are the source values those tokens derive from, recorded here so the contract is checkable without editing `theme.md`.

| Palette | Hexes |
|---|---|
| Warm Taupes | `#d2c4b4` `#7c6e5f` `#362f27` `#7c6c5a` `#22180d` |
| Warm Black and Dark Grey | `#181716` `#2a2727` `#393433` `#453f3d` `#57504d` |
| Warm and Cool | `#444c5c` `#ce5a57` `#78a5a3` `#e1b16a` `#aaaaaa` |

## 10. Verification contract

The mockup carries a built-in `?selftest=1` check: every top-level view renders non-empty with no JS error; each view fits a 390px container (`scrollWidth <= clientWidth + 1`); clicking a row `↑` moves it up in DOM; `document.documentElement.scrollWidth <= window.innerWidth + 1`; and the QR matrix decodes (format-info BCH on both copies, unmask, Reed-Solomon syndromes zero, payload equals the configured LAN URL) and the text contains no mojibake sequences (`Â`, `â€`, `Ã`). Results are written to a hidden `<pre id="selftest-output">` and mirrored to `data-selftest` on `<html>`; verified via Edge `--headless=new --dump-dom` at 1280×900 and via CDP `Emulation.setDeviceMetricsOverride` at true 390×844 and 1440×960. Screenshots are captured through CDP `Page.captureScreenshot` (CLI `--window-size=390,844` crops a 518px viewport, so CDP device metrics are authoritative for mobile). Contrast is verified by `duskrouter-mockup-contrast.mjs` (the same allowed-pairs / baseline logic as `duskrouter-contrast.mjs`): it resolves theme token pairs (weakest allowed text 4.501, `--tier-simple-color` on `--surface-2`; weakest UI edge 3.328), scans the assembled CSS for gradients/shadows/backdrop/non-theme hex (zero), and runs a computed-style CDP audit at 1440x960, 1280x900, 768x1024 and true 390x844 over every view (8 incl. `#savings`, folds open and closed) checking WCAG text ratio >=4.5 **and** fg/bg inside the allowed set, UI edges >=3, targets >=44px, `box-shadow: none`, SVG stroke >=2.4, plus interaction checks (Home savings tile -> `#savings`, 30d chip re-renders headline, price-basis toggle re-renders with its basis caption, a created key shows once and clears on Done with no reveal control left in the DOM, the Go share switch is on with two Go connections and forced off with one, bottom nav stays 5 items). The self-test's 390px pass forces the shell to 390px in a wide window; the true-390 claim rests on the CDP audit. `theme.css` and `theme.md` stay byte-identical (SHA-256 unchanged across all runs). Screenshots: `preview-desktop-home.png`, `preview-desktop-routers.png`, `preview-desktop-savings.png` (1440x960); `preview-mobile-routers.png`, `preview-mobile-activity.png`, `preview-mobile-savings.png` (390x844).
GUI copy does not describe security mechanisms or deployment placement; the service is treated as internet-facing (user preference).
