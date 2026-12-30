# 9Router routing engine (03b)

Source: local clone `9router-research` (app v0.6.5, `package.json:3`), read 2026-12-23 (Eastern). Line refs are to that snapshot. No GitHub issues fetched; slowness claims below are code-derived.

## 1. How a request becomes a choice (~algorithm)

1. Parse JSON body, take `body.model` (`src/sse/handlers/chat.js:58,76`); resolve a session id from headers/body (`chat.js:86-87`).
2. If the name (no `/`) matches a saved **combo**, expand to its ordered model list (`src/sse/services/model.js:85-94`, `chat.js:140-141`). Aliases and `provider/model` parsing happen in model resolution (`model.js:71-78`); a bare `claude-*` can silently retarget API-key → Claude OAuth (`model.js:100-107`).
3. Order the combo list by strategy (defaults/settings in `src/lib/db/repos/settingsRepo.js:14,17`; per-combo/per-provider overrides exist):
   - `fallback` (default): fixed order, try #1, then #2…
   - `round-robin`: rotate the start index (in-memory Map, `open-sse/services/combo.js:239-265`); advance after `stickyLimit` uses.
   - `smart`: an extra LLM classifier call picks the model (`src/sse/services/systemoneRouter.js:29-96`, default router model `oc/jev-1.13-free`); session-sticky lock-in unless confidence ≥ threshold to switch (`combo.js:402-454`).
   - `fusion`: not fallback — parallel-call all members, then a judge model synthesises (`combo.js:847-883`).
4. Capability override: scan the trailing user turn for image/pdf/audio/video/search needs; move models lacking them to the back (`combo.js:136-210,468-480`). Also applies to single models via a capacity adapter (`chat.js:143-161`).
5. For the chosen `provider/model`, pick an **account** (`src/sse/services/auth.js:107-244`): filter out tried, model-locked, quota-cache-blocked connections, then either `fill-first` (default: lowest `priority` every time) or per-provider `round-robin` (least-recently-used, but stick ≤3 consecutive uses, persisted `lastUsedAt/consecutiveUseCount`).
6. Call upstream via `handleChatCore` (format translation); on failure, **account loop first**: classify error, cooldown that account, retry next account of the *same* model (`chat.js:278-401`). Only when accounts are exhausted does the combo loop advance to the next model (`combo.js:490-650`). Depth-first: worst case = accounts × models round-trips.
7. Empty-but-200 responses also fall through: zero-content JSON and empty SSE heads are peeked and rejected (`combo.js:22-31,523-572`).

**Cooldown/quota.** Classification is rule-first-match, text rules then status (`open-sse/config/errorConfig.js:59-98`, `open-sse/services/accountFallback.js:29-75`): 401/402/403/404 → 2 min; 429/"rate limit" → exponential backoff 2s doubling, cap 5 min, level ≤15 (`errorConfig.js:32-36`); unmatched → 30 s transient; provider `resets_at` honoured precisely for Antigravity/Claude, capped 30 min otherwise, GitHub monthly to month-end (`auth.js:300-324`). Locks are per-connection fields `modelLock_<model>` or `modelLock___all` (`accountFallback.js:131-175`); a few rules lock only that model. Success clears locks + backoff (`auth.js:349-393`). Other 4xx are "request-scoped": next model tried, account *not* cooled (`accountFallback.js:69-71`). **Quota is reactive, not predictive:** remaining quota is not consulted when picking an account (except Antigravity's lazy in-RAM cache, `auth.js:118-142`, and Claude usage windows used to *release* locks, `auth.js:423-459`). Mostly it learns limits by hitting them.

**Session affinity.** Only at combo level, only for `smart`: in-memory `comboName:sessionId → model`, 2 h TTL (`open-sse/services/systemoneRouter.js:170-205`). No client session id → no affinity; restart/multi-process loses it. Account choice has no session affinity (above).

| Layer | Choice rule | Default |
|---|---|---|
| Combo model | fallback / round-robin / smart / fusion | fallback (`settingsRepo.js:17`) |
| Account | fill-first by priority, or LRU round-robin | fill-first (`auth.js:241-244`) |
| Capabilities | capable models floated first | on (`combo.js:470`) |
| Cooldown | error rules → per-model lock | 2 min / backoff / 30 s |

## 2. Why users can't tell why a request went where

- **Client sees an ordinary completion.** No routing-decision response header exists (only `x-9router-token-saver`, `open-sse/config/runtimeConfig.js:145`). The client asked for a combo name; which member/account answered is invisible unless it inspects logs.
- **Logs are scattered prose, not a decision record.** Tags `CHAT/COMBO/AUTH/FALLBACK/AG_QUOTA` at INFO/WARN in `src/sse/utils/logger.js` (default level INFO, so key detail — candidate counts, which accounts were locked/excluded, `auth.js:111,150-157` — is DEBUG-only and off). Smart choices do log choice+confidence (`combo.js:421,447-450`); rotation starts log the ordered list (`chat.js:230`).
- **Persisted usage keeps only the winner.** `usageHistory` stores final provider/model/connectionId/tokens/cost/status (`src/lib/db/repos/usageRepo.js:322-344`). Not stored: requested combo, attempts that failed first, strategy in effect, capability reorder, sticky hit/miss, locks at pick time, classifier probabilities. A request that silently fell through three models looks identical to a clean first-try success — except tokens/cost.
- **State that explains choices is ephemeral or elsewhere:** combo rotation and session affinity are in-memory Maps (restart = amnesia); locks/backoff live as fields on connection rows, visible only via dashboard account views, not per-request.
- **Many silent overrides stack:** alias → combo → capability reorder → capacity adapter → Claude-OAuth retarget → account fill-first. Each logs (or debug-logs) separately with no correlation id joining them into one "why" answer. Errors returned to the client collapse to last-error + earliest retry-after (`combo.js:664-681`).

For DuskRouter this is the main lesson: emit one structured decision record per request (requested → ordered candidates → skips with reason → attempts → winner), and surface it in GUI + optionally a header.

## 3. Performance overheads visible in code

- **Process model:** single Node process — Next.js app + custom server (`custom-server.js:1-40`, `package.json:15`), background token-refresh scheduler in-process. Everything shares one event loop.
- **Per-request DB work (SQLite, sync driver):** settings re-read inside the account loop (`chat.js:311`), credential query per attempt (`chat.js:279`), model/alias/combo lookups per member (`model.js:71,89,103`), awaited writes on *every* pick in round-robin (`auth.js:220-239`), plus success/failure connection updates (`chat.js:351-360`, `auth.js:326-332`) and a usage transaction (dedup SELECT + insert + daily upsert + counter, `usageRepo.js:294-346`). `better-sqlite3` is synchronous, so writes block the loop.
- **Full-body handling:** whole request JSON-parsed and retained (`chat.js:58,67-71`), capability scan over messages per combo request, format translation per attempt (retried accounts redo it), error bodies `clone().json()`-parsed per failed member (`combo.js:581`).
- **Serial fallback latency:** each failed member/account is a full upstream round-trip; nested loops multiply attempts. Transient 502/503/504 additionally *sleep* up to the cooldown (≤5 s) before the next member (`combo.js:634-638`).
- **Streaming peek:** combo path buffers the SSE head until content/timeout before releasing bytes (`combo.js:22-31,510`), delaying first token even on success.
- **Smart strategy:** one extra LLM inference before the real call, 8 s timeout race (`open-sse/services/systemoneRouter.js:8`, `src/.../systemoneRouter.js:78-96`); adaptive mode re-classifies every turn to check for a switch (`combo.js:411-414`). Fusion = N parallel calls + a serial judge call.
- **Optional extras** when enabled: token refresh/proxy resolution per attempt, RTK/Headroom compression HTTP hops (`chat.js:326-342`).

No benchmark or slowness reports were in the local tree (`CHANGELOG.md:39` mentions only a dashboard-usage UI perf fix) — external issue reports unverified. But the structure predicts perceived slowness: worst-case latency stacks classifier + accounts × models × timeouts + sleeps, all serialised through one Node process with sync SQLite writes. DuskRouter's Rust design should keep routing decisions in-memory, batch/async persistence, bounded attempt budgets, and make classifier calls optional/cached rather than default-path.

## 4. Licence and reuse verdict

**MIT** (`LICENSE:1-21`, © decolua and contributors): use, copy, modify, merge, publish, distribute, sublicense and sell freely, provided the copyright + permission notice is kept in copies/substantial portions. No copyleft, no patent clause, no trademark grant.

Verdict for DuskRouter: **low licence risk.** Porting the *algorithm* (combo fallback order, error-rule cooldown table, fill-first vs round-robin) is fine; copying code wholesale into the Rust codebase (in practice: translating files) should carry the MIT notice in an attribution/NOTICE file. Separate caveats not in the licence: upstream providers' own terms govern using subscription/OAuth credentials through a router, and bundled third-party JS dependencies keep their own licences. Nothing here blocks reuse; the opaque-logging and single-process design are reasons to reimplement rather than adopt.

Uncertainty: defaults above are this snapshot's; per-combo/provider UI settings can override. Smart/fusion paths were read statically, not executed.
