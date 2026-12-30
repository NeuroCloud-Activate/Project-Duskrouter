# 02a — Rust routing core: config, JEV, decision algorithm, liftability

## 1. Which copy is authoritative

| Copy | Location | Version | State |
|---|---|---|---|
| Live | `C:/Users/<user>/.config/opencode/plugins-local/autorouter-merged/` | package.json `0.8.0` | Loaded by OpenCode; `index.ts` 150076 B, `autorouter-0.8.0.node` 1320960 B (2026-12-22 22:21), also `0.7.0.node` kept as fallback |
| Source of that binary | sibling worktree `…/1e6422…/Dynamic-Auto-Router/autorouter-dev-disabled/rust/` | crates still stamped `0.5.0`, lib names bumped | **Untracked in git** (`git status` shows the whole `autorouter-dev-disabled/` tree as `??`); newest file `napi/src/lib.rs` 2026-12-22 22:20 |
| Repo copy | `DuskRouter/.opencode/plugins/autorouter/rust/` | `0.5.0`, single crate mixing napi + core | Committed at `5e6d0e4` "autorouter 0.5.0: named routers, tier rules…" — an older snapshot, **not** the build source |

Evidence the live build came from the sibling tree: `.node` binary contains `core\src\config.rs`, `core\src\decide.rs`, `core\src\allowance.rs`, `core\src\expand.rs`, `core\src\panel_save.rs`, `napi\src\lib.rs` and deps `napi-2.16.17, napi-sys-2.4.0, once_cell-1.21.4, serde_json-1.0.157` — exactly the sibling workspace layout (core/napi/wasm). Its `index.ts`, `jev.mjs`, `config.mjs`, `status.mjs` and both `.node` files are byte-identical (SHA-256 prefix match) to the copies in `autorouter-dev-disabled/`. **Conclusion: the untracked sibling rust/ workspace is authoritative; the committed repo copy is stale by the allowance/expand/selector/panel_save/merged_config modules and the whole napi/wasm split.** Unverified: no absolute build path string was found in the binary, so the match rests on module set + hashes + timestamps.

`plugins-local/autorouter/` is the pre-merge 0.5/0.6 generation (no `rust/` dir at all). The whole `autorouter-dev-disabled/` tree being untracked is the single biggest risk for resurrection: nothing of 0.6–0.8 is in git.

## 2. Config schema (per-router block, `config.rs`)

Constants (sibling `core/src/config.rs:7-14`, identical in repo copy):
`DEFAULT_TTL_MS=300_000.0`, `DEFAULT_COOLDOWN_MS=240_000`, tiers `[SIMPLE, MEDIUM, COMPLEX, REASONING]`, default router key `auto` / id `Auto` / name `Auto Router`, `DEFAULT_COMPLEX_FLOOR=0.40`, `DEFAULT_CUM_THRESHOLD=0.8`.

`RouterCfg` (`config.rs:65-87`, defaults `config.rs:89-110`):
`name="Auto Router"`, `mode=shadow`, `endpoint={url:"", model:""}`, `tiers=[[];4]`, `shareGroups=[[];4]` (`Vec<Vec<Vec<ModelRef>>>`), `struggleThreshold=0.35`, `escalationCap=1`, `ttlTable={}` + `defaultTtlMs=300000`, `cooldownMs=240000`, `rule="choice"`, `complexFloor=0.40`, `cumThreshold=0.8`.

`Rule` (`config.rs:37-64`): `choice|cumulative|argmax`, unknown → choice. `Mode` (`config.rs:17-20`): `enforce|shadow`, missing/unknown → shadow (never switches models on a typo).

Named routers: top-level `routers` object, each entry overlays the default router (`parse_config_value`, `config.rs:429-457`); `slugify_router_id` (`config.rs:136`) lowercases non-alphanumerics to `-`, empty → `"router"`. Unknown top-level keys preserved verbatim into `Config.extra` and never dropped by normalization (`config.rs:404-438`, emitted back at `config.rs:515-521`). Known keys list `config.rs:406-427` (20 keys incl. snake_case aliases `struggle_threshold`, `cooldown_ms`, `complex_floor`, `cum_threshold`, `default_ms`).

Parsing rules: model refs are `"provider/model[#variant]"` strings (`parse_ref_string`, `config.rs:169-190`, variant taken at LAST `#`, `#default`→None) or objects `{providerID|provider, modelID|model|id, variant, costPer1k|cost_per_1k}` (`parse_ref_value`, `config.rs:206-227`). **Pricing** = optional `costPer1k` on a ref; absent → 0.0. `ttl_for` (`config.rs:527`) per-provider table entry else default, non-positive → 300000. `shareGroups` validated against kept tier rows: dupes keep first, <2 present rows dissolves the group (`config.rs:240-301`).

Delivered defaults (`autorouter-merged/config.mjs:9-38`, used when file missing): `rule:"choice"`, `complexFloor:0.4`, `cumThreshold:0.8`, `mode:"shadow"`, endpoint `http://192.168.1.10:8013/v1/systemone` + `torchcast-decision-4b-v1.3`, the four tier ladders verbatim (SIMPLE 5 refs incl. `Ninfer-Live/swift-qwen4-35b#xhigh`, MEDIUM 4, COMPLEX 3, REASONING 3), `struggleThreshold:0.35`, `escalationCap:1`, `ttlTable:{defaultMs:300000}`, `cooldownMs:240000`. All normalization is in Rust; the JS store only reads/watches (`config.mjs:1-96`, keep-last-good on bad edits).

## 3. Live merged document — `~/.config/opencode/model-selector.json` (keys only)

Two plugins share one file: model-selection-router keys at top level, autorouter keys inside the `auto` block. Key inventory observed (no values read beyond lengths):
- Top level: `version:int`, `cooldownMs:int` (240000 — selector's top-level default lives here too), `errorPatterns:list[6]`, `routes: {adversarial-reviewer, default, explorer, final-reviewer, implementer, re-reviewer, researcher, task-reviewer}` each `list[6]`.
- `auto`: `cooldownMs:int`, `mode:str`, `escalationCap:int`, `struggleThreshold:float`, `version:int`, `endpoint:{url, model}`, `tiers:{SIMPLE:list[5], MEDIUM:list[4], COMPLEX:list[3], REASONING:list[3]}`, `ttlTable:{defaultMs:int}`.

`merged_config.rs:1-6` defines the contract: top-level `version` forced to integer `1`, top-level `cooldownMs` always 240000 (superseding the selector's 300000 default), unknown top-level keys preserved. `parse_merged_config` normalizes the `auto` block through the config surface (`merged_config.rs:31-40`); `migrate_auto_block`/`export_auto_block` move a legacy `autorouter.json` in/out verbatim, no re-normalize (`merged_config.rs:51-84`). Selector half: `selector.rs` (`DEFAULT_COOLDOWN_MS=240000` there too, `selector.rs:18`; `MAX_ROUTE_LENGTH=7`, `selector.rs:13`; 5 default error patterns `selector.rs:19-25`).

## 4. JEV (classifier) contract

Location: `autorouter-merged/jev.mjs` (peer of the addon; authored texts mirror `deploy/litellm/profiles/agentic-lead.json` tier_definitions, `jev.mjs:14-17`).

Wire shape (`jev.mjs:1-13, 51-67, 244-263`): `POST {model, state, questions:{tier:{type:"choice", instructions, criteria:{SIMPLE,MEDIUM,COMPLEX,REASONING}}, struggle:{type:"noul", instructions, criteria:{true,false}}}}`; answers read at `answers.tier.{choice, probabilities, confidence}` and `answers.struggle.noul`. Unknown fields are rejected by the shim (400), so `{choices}` is invalid.

Criteria text, verbatim where short (`jev.mjs:37-55`):
- Instructions: "You are a tier classifier. Classify the user's latest ask into exactly one complexity tier: SIMPLE, MEDIUM, COMPLEX, or REASONING. Judge only the latest ask. Prior conversation is context, never the thing being classified. Do not use REASONING unless the latest ask explicitly requests it. When unsure between SIMPLE and MEDIUM, choose SIMPLE. When unsure between MEDIUM and COMPLEX, choose MEDIUM. Never choose COMPLEX for routine work with a clear plan."
- SIMPLE: "SIMPLE: a single clear task whose answer or fix is specified and needs no real investigation beyond looking things up: one-shot questions, small edits, and routine debugging with an obvious cause. Statements about working alone, delegation, or access keys are not SIMPLE. Most work belongs here. Move up when verification, ambiguity, open cause or design, or costly risk appears. When unsure, choose the LOWER tier. Conversation length never changes the tier."
- MEDIUM: "MEDIUM: work with real ambiguity, costly mistake risk, or interacting pieces: unfamiliar multi-file changes, non-trivial diagnosis, or work needing careful coordination. A clear known plan stays SIMPLE unless stakes or interdependencies are high. Conversation length never changes the tier."
- COMPLEX: "COMPLEX: genuinely open root cause, architecture or design choice, high-stakes live-system change where mistakes are costly and the answer is not specified, or an investigation, audit, or validation whose approach and acceptance checks must be worked out across interacting parts. Do not use for routine work with a clear plan; use SIMPLE or MEDIUM. Conversation length never changes the tier."
- REASONING: "REASONING only when the user's latest ask explicitly requests a decision among several options backed by quantitative evidence, a formal statistical test, or an adversarial quality rating. Exclude why-did-this-happen questions, status updates, explanations, follow-ups to analysis already given, and any tables or comparisons written by the assistant. If unsure between COMPLEX and REASONING, choose COMPLEX."
- Struggle instructions: "The user text is a transcript of an AI coding agent at work. Is the agent struggling: repeatedly failing without progress, looping on the same approach, guessing fixes with no new evidence, or unable to diagnose a blocker?"
- Struggle criteria: `true` = "Clear struggle: the same fix or command retried unchanged, errors repeat without new diagnosis, guesses churn, or the agent ignores failing output and cannot move forward." ; `false` = "Not struggling: steady progress, a single failure with evidence-based diagnosis, or a job/subagent/user correctly doing its part."

State building (`jev.mjs:showState`, 82-118): sanitized (system-reminders stripped, secrets/emails/keys redacted, `jev.mjs:71-80`), rendered as `[1] <prior user text…>` / `[assistant] <last 500 chars…>` inside "Recent conversation (context only, do not classify these):", then a classify marker + the ask; prior turns truncated from the head so the ask is never cut; hard cap `MAX_STATE_CHARS=8000` keeping the tail. Struggle state = ask + evidence only (`jev.mjs:289-294`).

Call discipline (`jev.mjs:24, 244-317`): tier and struggle POSTs run **in parallel under one shared 5 s deadline** (`AbortSignal.timeout` + controller, `JEV_TIMEOUT_MS=5000`); any failure/timeout/garbage → `null` → heuristic fallback, module never throws, never logs state or keys. Endpoint resolution is LAN-only by design (`jev.mjs:134-180`): URL comes only from config (default `http://192.168.1.10:8013/v1/systemone`); `OPENCHAMBER_JEV_URL`/`_MODEL`/`_API_KEY` env may override; the classifier-endpoint file's URL is **never** used (it points at the LiteLLM group which fails over to cloud), its model/key are used only when origins match.

Answer parsing (`jev.mjs:182-242`): distribution under `probabilities|scores|marginals`, clamped [0,1]; label under `choice|value|answer|label`; label-only answers synthesize a one-hot flagged `tierProbsFromServer:false` so the complex floor ignores them. Result object: `{tier_probs, tier_choice, tier_probs_from_server, struggle_noul}`.

## 5. Decision algorithm (~15 lines, `decide.rs` + `machine.rs`)

```text
1  canonicalise every ref: variant "default" == None                      decide.rs:139-154
2  effective unavailable = caller list ∪ {share-group members whose weight ≤0/non-finite} decide.rs:156-189
3  base tier: keyword "escalate reasoning" -> REASONING(3,Cause::Keyword)
              else JEV argmax (first max wins ties) -> Cause::JeV
              else pin tier, else MEDIUM(1) -> Cause::Heuristic           decide.rs:204-212
4  clamp_tier: nearest non-empty tier upward, then downward               decide.rs:104-136
5  escalation (skip if Keyword): struggle_escalates? -> +1 tier max       decide.rs:216-226
     struggle_escalates: repeat≥3 OR fail≥3 OR edit_fail_loop
                         OR (noul ≥ threshold(0.35) AND fail≥1)           struggle.rs:10-18
6  de-escalation: pin tier < desired only when ttl_cold (Cause::Deescalate);
     warm pin above desired is KEPT (never move down while warm)          decide.rs:228-243
7  resolve_available_tier: first tier ≥ desired with an available member,
     else search downward; none -> empty sentinel (provider/model "")     decide.rs:245-254
8  cold grouped pin withheld (pin_warm==Some(false) && pin in a share
     group of the resolved tier) so weighted pick can rebalance           decide.rs:255-270
9  pick = choose_rung_share: pin exact > pin provider+model > first avail;
     within a share group: free-first (any eligible free member ⇒ free-only,
     equal weights) -> paid fresh-only (weight present, finite, >0)
     -> distinct-provider deficit round-robin
        deficit_p = share_p × (counter+1) − served_p, argmax, ties earliest
     -> first eligible row of winning provider; no usable data -> first row cache.rs:58-189
10 cost: est = chosen.costPer1k × ctx/1000; baseline = same on first member
     of highest non-empty tier                                             decide.rs:86-89,298-306
11 cache_action = "stay" iff pick == pin, else "switch"; sentinel => "switch" decide.rs:308-315
```

Tier-rule mapping of the server verdict happens in `machine.rs`, **not** in `decide()` (`config.rs:31-35`, `machine.rs:356-397` `rule_tier`): `choice` = server choice verbatim (argmax if no choice), then the COMPLEX floor: if `max(P(COMPLEX), P(REASONING)) < complex_floor` (0.40) and tier would be COMPLEX, downgrade to MEDIUM — server probs only, one-hot never floored; `cumulative` = lowest tier whose cumulative probability ≥ `cum_threshold` (0.8), missing entries count 0.0; `argmax` = probability argmax (no choice floor). No verdict → keyword/heuristic one-hot (`machine.rs:590-603`).

State machine layers around it (`machine.rs`): `promptEvent` resets per-turn counters, restores `on_auto` when the <=1 h quiet window (`AFFINITY_WARM_MS=3_600_000`, `machine.rs:412`) expires, calls decide, and either records a stay or stores a `PendingSwitch` + emits one `switch` action; manual model pick turns Auto off (`machine.rs:996-1025`). TTL stickiness: `ttl_cold = now − switched_at ≥ ttl_for(provider)` (per-provider `ttlTable`, default 300 s) — only then may the pin tier de-escalate. `toolEvent` mechanical escalation: ≥3 repeats of one tool signature sets `repeat_count`, failures bump `fail_count`, ≥2 edit-tool failures set `edit_fail_loop=true`; if `struggle_escalates(last_noul, mechanical)` and `bumps < escalation_cap` (default 1) it re-decides one-hot at pin tier +1 and emits one escalate switch (`machine.rs:782-842`). Shadow mode: records rows only, mutates no routing state (`machine.rs:548-552, 659-661`).

Cooldown/failover walk (`machine.rs:884-993` `cooldown_and_recover` + `modelErrorEvent`): on a relevant error the failed ref is cooled `now + cooldown_ms` (240 s, pruned lazily at `machine.rs:243-257`); then it re-picks — first a **group-aware** pre-pick that excludes non-group rows and passes no pin, landing inside the failed member's share group if possible; else the normal available-tier walk (upward tiers first, then downward). Irrelevant errors only cool the ref, no switch. `turnSettledEvent`/`rehydrateEvent` (`machine.rs:1073-1176`) settle pending switches and rebuild state.

Allowance weighting (`allowance.rs`, `expand.rs`): per-provider snapshot `{tightestRemaining, remaining:{5h,weekly,monthly}, fetchedAt, resetsAt, status, planScale}`. Fresh = `fetchedAt` within `FRESH_WINDOW_MS=240_000` (2×120 s poll) and `resetsAt` still future (`allowance.rs:237-254`); stale = unknown, never exhausted. Exhausted (fresh only) = status `exhausted|rate_limited` OR tightest ≤ 0 (`allowance.rs:259-268`). Weight = `tightest × planScale` (chain: `providers[id].planScale` → `usage[id].planScale` → `providers[id].remaining`… → 1.0; bad scale → 1.0) (`allowance.rs:270-309`). Named Go plans (`go|go-plus|go-teams`, `allowance.rs:314-325`): per-model weight = `go_headroom × factor`, headroom = `min(1, r5h, 2.5·rweekly, 5·rmonthly)`, factor = plan-limit/go-limit ratio with defaults 4.0 / 1.1 / 1.0 (`allowance.rs:335-408`); exhausted named-plan weighs exactly 0. These weights feed `share_weights`/`share_free_refs`/`share_counters`/`share_served` on the event (`machine.rs:414-430, 447-494`), consumed only inside share groups. `expand.rs:117-264` materialises per-account twin entries (`-free` variants) into routes when the account switch is on — that is how free-first partitioning gets its members.

## 6. What lifts cleanly into a standalone crate

The sibling workspace already proves the split (`rust/Cargo.toml:1-3` workspace `core|napi|wasm`):
- `core` (`rust/core/Cargo.toml:1-12`, crate-type `rlib` only, deps serde+serde_json) is **pure**: `config.rs`, `decide.rs`, `cache.rs`, `struggle.rs`, `machine.rs`, `merged_config.rs`, `expand.rs`, `selector.rs`, `allowance.rs`, `panel_save.rs` — JSON-in/JSON-out, no clock reads (`now_ms` always supplied, `allowance.rs:1-6`), no IO, no OS calls. This is the liftable crate, as-is.
- `napi` (`rust/napi/src/lib.rs`, 509 lines) is a thin string-typed shim: 17 `#[napi]` exports, all `(String) -> Result<String>` — `decideJson, parseConfig, step, parseMergedConfig, migrateAutoBlock, exportAutoBlock, promptGuard, nextCandidate, pickPin, retryDecision, normalizeConfig, resolveRole, expandAccountsJson, validateSelectorConfig, isFallbackError, allowanceJson, panelSaveJson` (`napi/src/lib.rs:137-509`). Typed object params were deliberately avoided because napi typed conversion rejects present-but-null optionals (`core/src/lib.rs:143-150`); serde owns null/missing tolerance. CamelCase everywhere via `#[serde(rename_all="camelCase")]`.
- `wasm` (`rust/wasm/src/lib.rs`, 38 KB) re-exposes the same core to the panel.

Ties to JS (drop when porting): the whole `#[napi]` surface and `napi-derive` types (`ModelRef`, `Pin`, `Cause` in `core/src/lib.rs:18-141` — serde-only in core, napi attributes only in the repo copy); the event/state JSON envelope field names machine.rs expects (`prompt.text`, `contextTokens`, `shareTierGroups`, `shareWeights`, `shareFreeRefs`, `shareCounters`, `share_served`, `jev.{tierProbs,tierChoice,tierProbsFromServer,struggleNoul}`); status/decisions file writing (`status.mjs`, atomic tmp+rename, 5 MB decisions rotation — host side). Also note the repo copy still one crate with `crate-type=["cdylib","rlib"]` and napi in core (`DuskRouter/.opencode/plugins/autorouter/rust/Cargo.toml:6-14`) — the workspace split is newer and should be copied, not reinvented. Two `parse_ref` variants coexist: strict `parse_ref` in `lib.rs:83-111` (one `#`, errors) vs lenient config `parse_ref_string` (last `#`, silent None) — keep both behaviours distinct.

## 7. Test assets and how to run

Sibling `rust/core/tests/` — 8 files, **235 `#[test]` functions** (counted by `#[test]` lines): `decide.rs` 66 (1278 lines), `step.rs` 61 (1282 lines), `selector_vectors.rs` 52 (912 lines), `allowance_vectors.rs` 14 (495 lines), `expand.rs` 12 (268 lines), `panel_save.rs` 11 (207 lines), `merged_config.rs` 10 (164 lines), `parse_ref.rs` 9 (54 lines). No `#[cfg(test)]` unit tests inside `src/` (attribute count 0 in all 9 modules). Golden vectors: `autorouter-dev-disabled/test-vectors/allowance-vectors.json` + `allowance.schema.example.jsonc` (2026-12-22 13:32) consumed by the vector test files. Repo copy has the older subset only: `tests/decide.rs` 34 tests, `tests/step.rs` 46 tests, no allowance/selector/expand/panel/merged test files. JS-side: repo has `jev.test.mjs` (14 KB) and `shim.test.mjs` (39 KB) next to the plugin; the deployed `autorouter-merged/` ships none (tests not deployed), and `status.test.mjs` exists only in the older `plugins-local/autorouter/` (9.5 KB).

Run: `cargo test` inside `autorouter-dev-disabled/rust/` (workspace root) — builds core+napi+wasm. For the core alone: `cargo test -p autorouter-core`. JS: `node --test jev.test.mjs shim.test.mjs` in the repo plugin dir (unverified here — not run, read-only slice). Not run in this inspection; counts are static.

## 8. Unverified / open

- Binary↔source match is inferred (module path strings + file hashes + timestamps); no embedded absolute build path was found in `autorouter-0.8.0.node` strings.
- Crate versions in the sibling workspace still read `0.5.0` while the shipped addon/package say 0.8.0 — version source of truth is the `.node` filename + `package.json`, not Cargo.
- The live `index.ts` gate list (`index.ts:88`) requires 9 addon exports; `decideJson`/`retryDecision`/`normalizeConfig`/`resolveRole` are exported by napi but the gate tolerates absence — which exports the deployed 0.8.0 actually carries was not enumerated at runtime (strings only).
- `allowance.mjs` (JS original mirrored by `allowance.rs:1-6`) was not located in this slice; allowance.rs is the port, JS original may live in the panel extension (DR2b scope).
- Event envelope field coverage beyond those cited (e.g. `turnSettled`/`rehydrate` payloads) was sampled from handler signatures, not exhaustively read.
