# DuskRouter efficiency slice 3 packet: Suggestions API + GUI

Date: 2026-12-23 (America/New_York, EST). Status: read-only research packet; no code changed.
Inputs: `docs/superpowers/specs/2026-12-23-duskrouter-efficiency-design.md` (§5.1–§5.9, §8),
`docs/superpowers/specs/duskrouter-decisions.md` (§26, §33, §34, §36, §37, §38, §40),
`docs/superpowers/research/2026-12-23-duskrouter/15-efficiency-data-inventory.md` (§5),
`docs/superpowers/specs/duskrouter-ui/ui-spec.md` (Savings/Routers homes).
Code read 2026-12-23 in `crates/server/src/api.rs`, `gui.rs`, `mcp.rs`, `store.rs`,
`keys.rs`, `config_store.rs`, `auth.rs`, `pipeline.rs`, `lib.rs` and
`crates/server/templates/savings.html`, `routers.html`, `base.html`.

Memory search (2 queries: "DuskRouter slice 3 efficiency trials",
"DuskRouter api gui mcp store"): 0 results both — packet built entirely from current files.
Search `trial|task_rollup|stratum` in `crates/`: 0 matches. `is_child` today exists only as
`SessionContext` in `pipeline.rs` (header capture), never persisted to a rollup.

## 1. What slice 3 is (and is not)

| Item | Pin | Source |
|---|---|---|
| Slice 3 scope | Suggestions API + GUI only: §5.6 win rule over slice-2 rollups, both ledgers, coverage, observational labels; MCP thin read mirror only; apply stays Routers hand-edit | Efficiency design §8.3, §5.8 |
| Prerequisite | Slices 1–2 are hard prerequisites: settle scalars (B1 persisted `SessionMeta.turn_index`, B2 `ToolHit` classifier, B3 candidate-threaded failover capture, B5 `escalated`/`cache_warm`), then rollups (G1a eviction-close idempotent on `(session_id, turn_index)`, G2 persisted pending accumulators in `meta_json`, G3 in-SQL `exp()` decay). Slice 3 must not re-derive quality from raw `decisions` rows | Design §8.1–8.2, §5.3 |
| Not in slice 3 | Judge scoring (§5.5/§5.7 is slice 4; rollups carry `judge_score`/`judge_verdict` null until then and slice-3 verdicts must never consume them until held-out calibration passes ≤10% upper bound; §40 two-blind-judge calibration is also slice 4), any write/apply endpoint, auto-apply/one-click, per-agent-role suggestions (deferred §5.8 — agent name never reaches DuskRouter), tier-list auto-moves (observational only §5.8) | §5.5, §5.7, §5.8, §8.4 |

GUI/API homes already chosen by research 15 §5 and the design: Savings page card
(`gui.rs savings_get` + `templates/savings.html`) and Routers banner
(`gui.rs build_routers` + `templates/routers.html` banner pattern), API beside
`GET /api/savings`, MCP read-only mirror. No new nav tab (bottom nav is 5-max by UI §8).

## 2. Measurement pins slice 3 reads (slices 1–2 own the writes)

| Pin | Rule |
|---|---|
| Task | One user turn `(session_id, turn_index)`; requests inside are attempts. Title/compaction/system-reminder/trailing-tool-result never start a task or advance `turn_index` (§5.1, FR3-B1) |
| Sessionless | Meter-only, never grouped: no `turn_index`, no rollup row, excluded from every clean-rate/cost-per-clean denominator (still counted in request/cost drill-down on `decisions`) (§5.1) |
| Role | Lead vs sub-agent only: `is_child = parent header present`; no header → lead. Affinity/prompt-cache key is not a parent substitute (§5.1) |
| Stratum | Role × tier × coarse task type, always × router key; never a global per-model average. Coarse type priority (FR3-G5, first match wins): `edit` > `test` > `explore` > `explain` (§5.1) |
| Candidate | `(connection, model, effort/variant)`; model-group candidate = one rank line (same model across grouped connections/efforts). First-model rule (FR3-G4): candidate and stratum tier are the first model served in the episode, immutable once opened; rescuer cost lands in episode total, `served_by` kept for drill-down (§5.1, §5.8) |
| Clean (§5.2) | End state, not first try: final test/build pass → presumptively clean; fail-then-fixed → clean (failed attempts still in episode cost); TDD-red/grep-no-match/probes never fail a task; interrupted/errored stream never clean; statuses from `StreamReport` (B49-live, never hardcoded `"ok"`); pre-commit provider failures (outage/quota/connection, §25 classes) excluded from clean-rate denominator (FR3-B3). Sampled judge audit may veto an objective pass on `unsupported_claim`; hard objective failure is never rescued by a judge score. Next-turn signal (corrects/repeats → not clean; unknown never guessed) is slice-4 plumbing (B4) — slice 3 reads it only if present, else `unknown` (§5.2, §5.5) |
| Cost (§5.4) | Episode-total list-$ and quota tokens. Unpriced rows (`NULL` price, never $0) leave both numerator and denominator; priced coverage shown per stratum. Claude actuals stay §37 seven-day recompute (estimated flag on), never a settle snapshot; non-Claude snapshot `actual_cost`/`actual_basis` is slice 1. Judge/trial spend in a separate measurement ledger, never inside candidate cost-per-clean; GUI also shows all-in total (§5.4) |
| Aggregation (FR3-G3) | SQL `GROUP BY` over rollups only, decay-weighted in SQL: row weight `exp(-ln2 × age_days / 45)` vs single query-time `now`, summed per stratum × candidate. Index `(role,tier,task_type,candidate,closed_ts)`. App never loads history into memory (256m container) (§5.3, §5.6) |

## 3. Win rule to implement (§5.6) — read-time, per stratum

Per candidate report: clean rate + 95% interval, list-$ cost-per-clean **and** quota
cost-per-clean (both always shown, never collapsed), attempts/clean, decay-weighted
effective n (45-day half-life; hard reset on known version change), coverage (§5.2/§5.4).

A candidate is suggestion-eligible only if **all three** hold:

1. **Non-inferior quality** — 95% lower bound (Newcombe, difference of proportions) of
   candidate − incumbent clean rate above **−10 points** (default margin, configurable;
   margin used stated on every suggestion; no "intervals overlap/do not exclude" logic
   anywhere as a gate).
2. **Clearly lower cost-per-clean** — bootstrap 95% interval entirely below the incumbent
   on the row's primary ledger, and not clearly worse on the other ledger (its interval
   not entirely above the incumbent's).
3. **Minimum clean rate** — candidate point estimate ≥ stratum floor (default 70%,
   configurable); below floor never wins however cheap.

Gates by effective tasks:

| Effective n | Behaviour |
|---|---|
| <30 | Show nothing |
| 30–199 | Provisional low-confidence hint: intervals/coverage shown, **no suggestion wording** |
| ≥200 + win rule | Suggestion-eligible, labelled, never auto-applied in v1; eligible suggestions link to Routers for hand-edit (§5.8) |

Power note for GUI copy: −10 points needs ~200/arm at ~80% power only near an 85% clean
rate; at 70% clean rate ~200/arm gives only ~60% power; a 5-point margin needs ~800/arm
(n ∝ 1/margin²) and is not the default (§5.6).

## 4. Trials — decided (decisions §40), design card superseded

The design spec left trials as a pending user card (§5.9) and "who marks" pending (§5.7).
Decisions **§40 (9:15 PM ET, Wed Dec 23 2026) resolves both**: design approved; trials ON;
calibration by two blind decision-model judges (longer-term, not a slice-3 dependency).

| Trial pin | Value |
|---|---|
| Scope | ~1 in 5 sub-agent tasks routed to ONE candidate per stratum until evidence is reached; **never lead, never Maximum**; Simple/Medium 3–4 weeks, Complex 8 weeks (§40) |
| Candidate pool (OpenCode Go) | Only models cheaper than Muse Ember 1.1: `deepseek-v4.1-flash`, `hy4-flash`, `glm-5.3-flash` — nothing else on Go qualifies (§40). Pool membership is configuration, not hardcoded routing |
| Assignment logging | `propensity` + `assignment` (`router`/`trial`/`shadow`/`user-pin`) on every rollup (deterministic routing logs 1.0; trials log trial share) — slice-1/2 write, slice-3 read (§5.3) |
| Spend | Trial premium in separate measurement ledger (§5.4); GUI names candidate/rate/window and shows trial premium separate from candidate cost-per-clean, plus all-in total |
| End condition | Stop/review at window end; extension is a user decision. Window per stratum by decay-adjusted days (§5.9 table), not a fixed 1–2 weeks (1–2 weeks reaches the 200 gate only pooled) |
| Labelling | Every slice-3 row carries `observational` vs `trial`; trial-backed rows never presented as observational evidence (§5.8, §5.9) |
| Days-to-gate honesty | GUI must say plainly when cells stay provisional: per-tier/per-type cells mostly land in 30–199 for weeks; sub-agent Maximum never reaches effective 200 (saturates ~85) and is observational-only forever (§5.9) |

Remaining builder pins (§7): trial draw mechanism (hash vs random — propensity logged
either way); incumbent definition (current stratum primary); primary-ledger rule
(which ledger is "primary" per row). These are pre-build pins, not slice-3 inventions.

## 5. API surface (new endpoint; do not extend compute_savings)

Mirror the existing savings pattern but keep it separate — `compute_savings`
(`api.rs` @L2292) is paired-baseline math over `decisions` rows; efficiency is over
rollups with decay weighting and a win rule.

| Change | Where | Pattern to copy |
|---|---|---|
| `GET /api/efficiency/suggestions?router=&role=&tier=&type=&candidate=` → `efficiency_suggestions` handler + `compute_efficiency(state, params)`. Response: `{generated_at_et, margin_points, clean_floor, priced_floor, rows[], suggestions[], trials}`; each row: stratum, candidate, effective_n, clean_rate + CI95, cost_per_clean on **both** ledgers + CIs, attempts_per_clean, coverage, verdict `suggest\|provisional\|none`, label `observational\|trial`, basis `objective`, trial block when active, `apply_hint` → `/gui/routers?router=…`. `scrub_value` on output; store unavailable → 500 `duskrouter_internal`, bad params → 400 `duskrouter_invalid_request` | `api.rs routes()` @L4219 (add `.route("/api/efficiency/suggestions", get(efficiency_suggestions))`); handler beside `savings` @L2598 | `savings` handler + `compute_savings` validation (`range`/`basis` match → 400) |
| Permission: `GET` on new segment → `PERM_READ` | `keys.rs permission_for_route()` @L138 group (`overview\|health\|savings\|decisions\|events\|network`) — add `"efficiency"`; default-deny in `auth.rs api_auth_middleware` then applies (Viewer/read keys pass, chat-only 403, GUI session passes as master/GUI, session CSRF only on writes so GET needs none) | Existing read-only group; `auth.rs` @L948–960 |
| OpenAPI path + `efficiency` tag | `api.rs build_openapi_doc()` @L4084 — `add("/api/efficiency/suggestions", "get", op(...))` beside savings @L4127; add tag to tags array @L4188 | `op()` helper @L4085 |
| Mount (no change needed) | `lib.rs build_router` @L512 already merges `api::routes()` @L539 under `api_auth_middleware` @L558 | — |

Explicitly no apply/write endpoint: applying a suggestion is a Routers hand-edit saved
through existing `POST /gui/routers/save` / `PUT /api/config` (`edit_routing`) (§5.8).

## 6. Store + config (slice-3 reads; slice-2 owns the rollup schema)

| Change | Where | Notes |
|---|---|---|
| Read aggregation: `GROUP BY role, tier, task_type, candidate` (+ router) with in-SQL `exp()` decay vs query-time `now`, index `(role,tier,task_type,candidate,closed_ts)`; read via `with_read`, never load history into memory | New read fn in `store.rs` beside `savings_rows` @L1098 (`SavingsRow` @L512 is the shape precedent). Rollup table itself is slice 2 — `MIGRATIONS` @L272 today defines `decisions`/`catalog_models`/`allowance_windows`/`session_states`/`outbox` only; slice 2 adds rollups + `ALTER` columns there | Writer queue (`Job` enum @L227, `record_decision` @L558) is slice-2 territory; slice 3 adds reads only |
| Named knobs with defaults + validation: `duskrouter.efficiency` — margin points (default 10), clean floor (0.70), priced floor (0.80), provisional gate (30), suggestion gate (200), trial share (0.20) | `config_store.rs DuskRouterSettings` @L32, `parse_duskrouter_settings` @L255, `validate_duskrouter` @L590 (precedents: `loadBalanceProfile` §34, `jevFallbackTier` §36) | Bad values rejected at save with field errors, never clamped silently; GUI shows achieved rates next to every knob |

## 7. GUI surface (no new nav tab — bottom nav is 5-max by UI §8)

| Home | Change |
|---|---|
| **Savings page** `/gui/savings` (`savings_get` @L5541, `SavingsTemplate` @L1966, `templates/savings.html`) | Additive "Efficiency — cost per clean finish" card: per-stratum candidate table (candidate, effective N, clean % + CI, $/clean, quota/clean, attempts/clean, coverage, verdict/label incl. margin used, trial state). States: <30 → "Not enough settled tasks yet"; 30–199 → provisional hint wording only; ≥200 no win → "No cheaper clean winner yet"; unpriced stratum below 80% priced floor → no cost suggestion, coverage shown. §6 honest-limits copy always present (success-biased early rows, sparse configured baseline/`baseline_ref` NULL never fabricated, sessionless exclusion, escalation charged to first model, pre-slice-1 rows understate failover churn). Tier labels via `tier_label` (Simple/Medium/Complex/Maximum, §36). **Do not copy** `savings_get`'s `recent_decisions(1000)` + 60s-cache pattern (@L5561): add a dedicated `GuiBackend` method (trait @L65, default empty; `AppStateBackend` impl @L1186 calls the same store/win-rule compute as the API) with its own cache key `efficiency:{router}:{role}:{tier}:{type}`. `SavingsTemplate` extended additively only (`suggestions`, `has_suggestions`, `eff_margin_note`, …); existing fields untouched |
| **Routers page** (`build_routers` @L4122, `RoutersTemplate` @L1832, `templates/routers.html` banner @L13–15) | Per-selected-router/tier suggestion banner beside the load-balance card (@L17), linking to the tier card to hand-edit; observational/trial label and "based on N settled tasks" always shown; no apply button — sticky Save bar stays the only write path. Seed-router tier moves stay observational (§5.8, §33) |

Nav unchanged: `templates/base.html` top nav + bottom nav (Home, Routers, Roles,
Models, Activity, Savings) stay as-is; efficiency lives inside Savings + Routers.
Home page (`home_get` @L3643) gets at most a one-line pointer if a suggestion is
eligible — optional, not required for slice 3.

## 8. MCP surface (thin read mirror only, §8.3)

| Change | Where |
|---|---|
| One new tool `duskrouter_get_suggestions` mirroring `GET /api/efficiency/suggestions` (args → query string via `rest_request`/`invoke`, same 1:1 REST-body pattern) | `mcp.rs TOOL_NAMES` @L37 (14 → 15), `invoke` dispatch @L117 (new match arm calling `crate::api::efficiency_suggestions`), handler fn @L316 family |
| Permission `PERM_READ` | `keys.rs mcp_tool_permission()` @L158 — add tool to the read group @L160; `allowed()` @L81 then gates it; stdio env-key path inherits the same check |
| Tests to update | `tool_names_exact_14` / `mcp_tools_list_14_permission_filtered` in `mcp.rs` tests @L541/@L553 → exact 15, permission-filtered |

Apply stays the existing `duskrouter_set_router` (`edit_routing`, `PUT /api/config`) —
no new write tool, per §5.8 and research 15 §5 ("apply via existing duskrouter_set_router").

## 9. Build sequence

1. **Pin the two builder choices first** (§7): incumbent definition + primary-ledger rule;
   trial draw mechanism (hash vs random). Confirm Go candidate pool config (§40 list vs
   live catalog "cheaper than Muse Ember" rule — config wins, catalog is the check).
2. **Slices 1–2** (settle scalars B1/B2/B3/B5; rollup close G1a idempotent on
   `(session_id, turn_index)`, persisted pending accumulators G2, SQL decay G3).
   Objective-only basis, labelled so; suggestions ship usable regardless of slice 4 (§8).
3. **Slice-3 API**: store aggregation (§6) → `compute_efficiency` win rule (§3) →
   handler + route + permission + OpenAPI (§5). Config knobs (§6).
4. **Slice-3 GUI**: Savings card + Routers banner + `GuiBackend` method (§7).
5. **MCP**: one read tool + permission + test updates (§8).

## 10. Tests to add with the build

| Area | Cases |
|---|---|
| Win rule (unit) | Margin pass/fail at exactly −10pt (Newcombe LB95); candidate below 70% floor never wins; bootstrap primary-ledger entirely-below required; other-ledger clearly-worse blocks; both ledgers always present |
| Gates | Effective n 29 (nothing) / 30 (provisional, no suggestion wording) / 199 / 200 (eligible only with win rule) |
| Cost/coverage | Unpriced rows excluded from both ledgers; stratum below 80% priced floor → no cost suggestion; Claude rows keep §37 estimated flag, never settle snapshot |
| Store decay | In-SQL `exp()` half-life 45d vs query-time now; hard reset on version change; aggregation over rollups only |
| API permission | Viewer/read key 200; chat-only key 403; GUI session 200; store unavailable 500; bad params 400 |
| GUI states | Empty (<30), provisional (30–199), suggest (≥200+win), no-win, unpriced-below-floor, trial-active; Savings existing fields byte-identical |
| MCP | 15 tools listed; read key allowed, chat-only denied; tool output equals REST output for same params |

## 11. Validation performed for this packet

- `ctx_search` for `trial|task_rollup|stratum` in `crates/`: 0 matches (slices 1–2 unbuilt;
  `is_child` only in `pipeline.rs SessionContext`).
- Signatures/line reads of `api.rs` (`routes()` @L4219, `build_openapi_doc` @L4084,
  `compute_savings` @L2292, `savings` @L2598, `overview` @L3111), `gui.rs` (`GuiBackend`
  trait @L65, `AppStateBackend` @L1186, `call_api_route` @L1129, `SavingsTemplate` @L1966,
  `savings_get` @L5541, `gui_router_with_backend` @L6213, templates `savings.html`/
  `routers.html`/`base.html`), `mcp.rs` (`TOOL_NAMES` @L37, `invoke` @L117, `allowed` @L81),
  `store.rs` (`MIGRATIONS` @L272, `Job` @L227, `savings_rows` @L1098, `SavingsRow` @L512),
  `keys.rs` (`permission_for_route` @L100, `mcp_tool_permission` @L158), `config_store.rs`
  (`DuskRouterSettings` @L32, `validate_duskrouter` @L590), `auth.rs`
  (`api_auth_middleware` @L844), `lib.rs` (`build_router` @L512).
- Design/decisions/research/UI-spec reads: efficiency §5.1–§5.9 + §8 slices, decisions
  §33–§40 (esp. §34 load-balance config precedent, §36 tier casing, §37 seven-day rule,
  §38 once-per-turn boundary, §40 trials ON + two-blind-judge calibration), research 15 §5
  suggestion homes, ui-spec Savings/Routers homes. No tests run; no live DB inspected
  (read-only packet by design).

## 12. Uncertainties / builder pins left open

1. Several very long design lines (§5.3 schema pins, §5.6) were truncated by the context
   tool and are paraphrased from fragments — exact rollup column names/types are slice-2's
   to finalize against the live §5.3 text before coding the store aggregation.
2. Primary-ledger rule and incumbent definition need the §9 step-1 pin (which ledger is
   primary per row: configured default vs row's cheaper basis).
3. Trial candidate-pool membership: §40 names three Go models; whether eligibility is a
   static config list or a live catalog price comparison is a builder/user pin at build time.
4. `savings_get` currently reads `recent_decisions(1000)` — the dedicated `GuiBackend`
   method in §7 is new surface; its default (empty) must keep the mock/test backend honest.
5. Pre-slice-1 rows in any live DB are success-biased with sparse `baseline_ref` (§6);
   slice-3 GUI copy must never present them as clean-rate evidence.
