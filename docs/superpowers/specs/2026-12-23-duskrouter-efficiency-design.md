# DuskRouter efficiency design: cost per successful task

Date: 2026-12-23 (America/New_York). Status: design approval; no code in this step. Inputs: research 15 (data inventory), 16 (judge feasibility), 17 (scoring evidence); decisions §33–§39. Code read 2026-12-23 in `store.rs`, `proxy.rs`, `pipeline.rs`, `api.rs`.

Measured on this PC (parent count, 14 days of OpenCode history, counts only; not all necessarily through DuskRouter): about 200 user turns/day (67 lead, 131 sub-agent), about 5,000 model requests/day. Sub-agent sessions: implementer 822, explorer 348, final-reviewer 171, researcher 165, re-reviewer 135, adversarial-reviewer 115.

## 1. Intent and why

We need to know, on real traffic, which model and routing strategy finishes a task well for the least total cost, and DuskRouter should suggest a more efficient model, tier assignment, or router setting for lead and sub-agents so every plan (subscription quota and API price) goes as far as possible at the lowest overall footprint. Today DuskRouter reports tokens and list-price cost per request, but cannot say "this model finished this kind of task cleanly, at this cost per clean finish"; without quality joined to cost, the cheapest model per request looks best even when it fails, retries, or escalates, which usually costs more. The user asked for a JEV-style quality assessment (clear answerable questions about a finished turn, like the gold set used for tier grading) combined with token use, actual cost, tier, and model, producing a trustworthy per-model/per-router picture plus concrete suggestions.

## 2. Goals, non-goals, anti-goals

**Goals:** measure quality per finished task, not per request; measure cost per *clean* task (§5.2) counting all attempts/retries/escalations in the episode; compare only inside one stratum (§5.1); show list-$ and quota tokens side by side (§5.4); suggest only when the win rule (§5.6) passes, never auto-apply.

**Non-goals (v1):** no new judge purchase or hosted judge service; no stored prompt/response text in DuskRouter (§5.7); no learned/contextual-bandit router or off-policy estimator; no benchmark suite as the day-to-day signal (kept as a later check); no routing-behaviour change — §33 seed routers and §34 load balancing keep routing until the user applies a suggestion by hand.

**Anti-goals:** no learned router in v1 (at this volume it would entrench selection bias first, research 17 §7); no absolute 1–5 judge gate on the 4B model (research 16: ranks well pairwise 35/36, cuts poorly, best absolute 33/36 on an easy synthetic set tuned on itself — an uncalibrated stamp would pass broken work); no raw prompt/response retention by default (grading inputs are transient at settle, reduced to scalars, §5.5/§5.7; future capture needs its own opt-in); the local 4B judge is never itself a candidate, it is grading infrastructure only (§5.5).

## 3. Constraints

| Constraint | Consequence |
|---|---|
| Off hot path (research 15 §1, §6) | All new measurement at settle time in the background writer; **zero new request-path work, settle-time threading only** (FR3-B5, §5.3) — no new pre/during-request computation. |
| Judge once per user turn (§38) | Reuse the one-call-per-turn rule and sticky-model/cache rule; no per-request judge calls mid-task. |
| Judge cap (§38) | Judge state capped at ~8,000 est. tokens (`chars/4`, tail kept), shared by tier/struggle/next-turn (§5.2, §5.5). |
| Two prices (§23, §37) | List-$ per clean and quota tokens per clean side by side, never collapsed; Claude actuals stay the §37 seven-day recompute (estimated flag on). |
| Live gaps (research 15 §1) | **Partly fixed by B49 (2026-12-23):** status is now derived from `StreamReport` in live settle (never hardcoded `"ok"` on an interrupted/errored stream); `baseline_ref` is wired live from the configured baseline model (`NULL` when unset, never fabricated); `core_row` is threaded to settle. Failure rows now exist on BadRequest and on failover exhaustion. **Remaining gap (FR3-B3):** only *recovered* intermediate failures are still uncovered — §5.2/§5.3 pin the fix. |
| Tier names (§36) | UI Simple/Medium/Complex/Maximum; wire SIMPLE/MEDIUM/COMPLEX/REASONING. Suggestions use UI labels. |
| Seed routers (§26, §33) | Lead-Agent and Sub-Agent routers are incumbents; every suggestion is "versus today's pick here," never an absolute ranking. |
| Container memory 256m | SQL aggregation, bounded judge queue, batched pruning (§5.3). |

## 4. Approaches considered

| Approach | Trade-off | Verdict |
|---|---|---|
| **A (recommended). Objectives first + sampled calibrated checklist.** Objective signals decide clean/not-clean where they exist; where silent, the 4B judge answers a fixed checklist (research 16 design B), sampled, cut fitted on a labelled gold set and checked held-out; episode-total costs; stratified comparisons. | Most trustworthy signal per dollar: objective outcomes are executable facts, judge fills only real gaps (research 17 bottom line, research 16 trust table); sampling bounds load; stratification removes the largest confounder. | **Pick A.** Only option accurate and runnable at this scale in v1. Judge stays dark inside A until calibration passes (§5.7, §8). |
| B. Judge-heavy: grade every task with the judge. | Simple, but research 16 false-passes wrong/incomplete work and false-fails verbose-but-correct work; research 17 adds position/verbosity/self-preference bias; also collides with §38 once-per-turn. | Reject as primary; judge sits inside A, sampled and calibrated. |
| C. Frozen gold-set benchmark replay only. | High validity per task, but suite drifts/stales and replaying an agent trajectory on another model misprices it (research 17 §2); high compute per round. | Defer; later pre-adoption check for new tier models, not day-to-day signal. |

## 5. How (approach A)

### 5.1 Task, turn_index, strata

- Task = one user turn in one session `(session_id, turn_index)`; requests inside (primary + tool loops) are its attempts. **FR3-B1 (code today):** only array positions exist (`last_user_idx` at settle in `proxy.rs`, shifted by compaction, never persisted); `last_judged_ask_hash` is in-memory/serde-skipped only (`sessions.rs` `SessionMeta`). **Pin (slice 1):** add a persisted `SessionMeta.turn_index` counter, in `meta_json`, advancing **only at the §38 boundary gate** (`needs_judge_at_boundary` in `pipeline.rs` — latest non-system message is a real user turn whose sanitized ask differs from the last judged ask); the counter value is captured at request entry and threaded to settle, and inherited by that turn's tool-loop requests (a tool loop is not a boundary, so it never advances it). Title, compaction/post-compaction, synthetic/system-reminder, and trailing tool results never start a task or advance it. Persisting the counter (with the pending-turn accumulators, FR3-G2) is what stops episodes vanishing/duplicating across restart.
- **Sessionless requests** (no `x-opencode-session-id` header; today they run on fresh ephemeral `StoredSession` never inserted, `sessions.rs`): **meter-only, never grouped.** They get no `turn_index`, no rollup row, and no task grouping — their decision rows keep `session_id = NULL` and are excluded from every clean-rate/denominator (they still count in request/cost drill-down on `decisions`). Why meter-only, not a per-request pseudo-episode: a pseudo-episode would invent a task boundary that never existed upstream, double-count one cold call as a "clean finish," and pollute the denominator with traffic that has no user turn behind it. Pseudo-episodes are revisited only if sessionless traffic becomes a named measured population.
- Lead vs sub-agent: store the relayed-but-unstored parent header (research 15 §2); `is_child = parent present`; no header → lead. Affinity/prompt-cache key is not a parent substitute (§38; research 15 §2). Agent name never reaches DuskRouter (§14), so v1 role = lead/sub-agent only.
- Stratum for every comparison: **role × tier × coarse task type**, plus router key where routers differ; never a global per-model average (research 17 §2). Coarse type from tool-name counts at analyze/settle time, stored as rollup scalars — **FR3-G5 mapping (tool families observed in `ToolHit.tool`, priority top-down, first match wins):** `edit` > `test` > `explore` > `explain`.

  | Coarse type | Tool names (any match → this type, after higher priorities miss) |
  |---|---|
  | `edit` | `edit`, `apply_patch`, `create`, `write`, `delete`, `move`, `rename` (any file-mutating tool) |
  | `test` | `bash` whose command is a test/build command (FR3-B2 classifier), or any tool named `test`/`run_tests` |
  | `explore` | `read`, `grep`, `glob`, `list`, `ls`, `view`, `search` (read-only inspection, no mutation, no test run) |
  | `explain` | none of the above (no tool use in the turn) |

  Blunt by design, labelled so. The priority is what makes a mixed edit+test turn `edit` (mutations dominate cost) and a test-only turn `test` even when it also read files.
- Candidate = one `(connection, model, effort/variant)`; model-group candidate = one rank line (same model across its grouped connections/efforts, §5.8). **FR3-G4 — first-model rule:** the rollup's candidate and stratum tier are those of the **first** model that served the episode (the primary/coldest pick), captured when the episode's first request settles. Failover or escalation changing the serving model mid-turn does not move the episode to the rescuer's ledger (matches §5.2 escalation rule and the §5.1 candidate definition); the rescuer's cost still lands in the episode total (§5.4), and a `served_by` list on the rollup records every distinct serving candidate for drill-down. The schema makes this explicit: `candidate` = first-serving candidate (immutable once the episode opens), `provider`/`model` in the episode row = first model's, never overwritten by a later send.

### 5.2 "Clean" = end state (not first try)

A task is clean if its end state is good, not clean if not, judge-graded only where objectives are silent. Intermediate failures count in cost, not automatically against the verdict.

| Signal | Rule |
|---|---|
| Final test/build outcome | Failing final rerun → not clean regardless of prose; passing final rerun → presumptively clean (false-claim rule below still applies). |
| Fail then fixed | **Clean** at end state; failed attempts still count in episode cost. |
| Expected/diagnostic failures | TDD red runs (new test failing before the fix), grep/find no-match, exploratory probes do **not** fail a task; only an unresolved end-state failure does. |
| Completion (`StreamReport`) | Interrupted/errored at end → not clean. (B49-live today: live settle derives status/error_class from `StreamReport` — an interrupted/errored stream is never `"ok"`.) |
| Retries/sends | >1 send → cost counts, episode "recovered" not clean-first-try; provider-caused sends excluded below. |
| Escalation | Tier bumped mid-episode → charge the *first* model's cost-per-clean ledger, not the rescuer's success. |

**A passing test does not clear a false success claim.** Objective pass is necessary, not sufficient: if final prose claims work the end state does not show, the task is not clean even when a test passed. Mechanism: a sampled judge audit (§5.5) may veto an objective pass on `unsupported_claim`; unsampled passes stay clean and that residual risk shows as coverage, not hidden. Conversely a hard end-state objective failure is never rescued by a good judge score (research 17 §2 "tests gate, judge advises," with this one stated veto exception).

**Next-turn signal, no extra call.** The §38 judge call already made at the next turn boundary also asks whether the new message corrects/repeats the last ask; store the answer as a scalar on the previous task: corrects/repeats → previous task not clean; new unrelated ask → neutral; clear acknowledgement → weak support only, never overrides a hard failure. When that call is screened out (short/over-cap ask, tier already known) or no next turn exists, the signal is **unknown**, never guessed. **FR3-B4 plumbing note:** today's boundary call asks tier+struggle only — the next-turn item is new work in slice 1 (it rides the existing one-call-per-turn rule; no extra judge call). It needs **pending-task state** (§5.3): at a boundary, the previous turn's pending rollup is held open until the boundary verdict lands, then closed with the signal attached. A screened-out boundary (no judge call) closes the previous turn with signal `unknown` — never guessed, never left open.

**Outages/rate limits never count against a model.** Pre-commit send failures from provider outage, quota/rate limit, or connection failure (§25 classes) are recorded separately and excluded from the clean-rate denominator; a recovered task is judged on the serving model's end state. **What is live today (B49):** failure rows are written on BadRequest (walk stops) and on failover exhaustion (one row per request, last error's class/status, no fabricated tokens) — so terminal failures are no longer invisible. **What is still missing (FR3-B3):** *recovered* intermediate failures leave no candidate-attributed trace — `record_failure` updates cooldowns only, failure rows record class+status with no candidate per error, and a recovered task loses its intermediate failures entirely. Slice 1 closes this by threading candidate refs through the failover walk (§5.3), so every send failure — terminal or recovered — is captured at send-failure time into the request's `attempts` (candidate, class, status, provider/model bucket) and rolled into the episode.

  **Provider-vs-model bucket mapping (FR3-B3, pinned here — the doc previously omitted Auth/Timeout/Stream rows):** every `ErrorClass` (`upstream.rs`) maps to exactly one bucket at capture time; `Stream` from a committed stream is a completion failure, not a send failure, and is handled by the completion row, not this split.

  | `ErrorClass` | Bucket | Counted against model? |
  |---|---|---|
  | `Auth` | provider | No — excluded from denominator |
  | `RateLimited` | provider | No |
  | `Quota` | provider | No |
  | `Connect` | provider | No |
  | `Timeout` (pre-commit / first-chunk) | provider | No |
  | `Server` (5xx) | provider | No |
  | `Stream` (pre-commit) | provider | No |
  | `ModelUnavailable` | model | **Yes** — model-rejected |
  | `BadRequest` | model | **Yes** — model-rejected (walk stops; failure row live today) |

  Rule of thumb, pinned: *transport/auth/quota/availability-of-the-service* = provider; *the model refused this request* = model. Only the model bucket can make a task "not clean" via a send failure; provider-bucket sends add cost (episode total) but are excluded from the clean-rate denominator, and a task whose sends are all provider-bucket is `unknown` basis unless the serving model completes it.

**Coverage shown; high unknown blocks suggestions.** Each task carries basis `objective`/`judged`/`unknown` (no objective signal + not sampled, or screened out of next-turn). Every suggestion row shows the three shares; if `unknown` exceeds the named default 50% for candidate or incumbent, no suggestion there — counts/coverage only.

Judge (only where above silent — explanations/reviews/design; research 17 tier 4): fixed 4-item checklist `correct`, `complete`, `unsupported_claim`, `unresolved_failure`; score 0–4; pass cut **fitted on the labelled gold set** (§5.7) like tier thresholds. Research 16 cuts do not transfer (fitted on a 5-item axis incl. useless `did_task`, dropped here, on the same synthetic set) — refit required. Fixed code-pinned question order (checklist reversal flipped 0/12; rating reversal 3/24). Strip redundant closing paragraph before grading (research 16 overlong-correct lesson; checklist was robust, keep guard).

### 5.3 Schema and retention (buildability pins FR3-B1…B5, G1a/G2/G3)

Each pin below names the new build work explicitly; nothing in this section is assumed to already exist unless marked B49-live.

Per-request columns (zero new request-path work — every new value is settle-time threading of something already transient there, plus the pinned FR3 builds below; `ALTER TABLE` precedent in `store.rs`): `parent_session_id`/`is_child`; `purpose` (promoted from `attempts_json`); `turn_index` (§5.1 — FR3-B1 persisted `SessionMeta` counter threaded to settle); `cache_write_tokens`, `reasoning_tokens` (persist `UsageSnapshot` fields dropped today, research 15 §1); tool-outcome counts + `last_test_outcome` — **FR3-B2: none of these exist today.** Tool failure today is regex-only (`is_error`/`resultType`/`exit != 0` on `ToolHit`); exit 0 is merely "not failed" — there is no test detection, no pass outcome, no expected/diagnostic classifier. Slice 1/2 **builds a new classifier over `ToolHit`** (tool name + args are available at analyze time but discarded after): a pure `classify_tool_hit(hit) -> (is_test_command, outcome)` run **at analyze time** over each deduped hit — *test-command detection* (`bash` running a test/build command: cargo test/build, pytest, npm/go test, make test, repo test-runner shapes), *pass* = a test command exits 0 → `last_test_outcome = pass`, *expected/diagnostic* = TDD-red (new test failing before any fix this turn), grep/find no-match, exploratory probes → `tool_fail_expected_count`, never `tool_fail_count`. Counts accumulate in persisted `SessionMeta` pending-turn state per turn (FR3-G2); `last_test_outcome` (`none`/`pass`/`fail`) is the turn's **last test-command** outcome. `provider_send_failures` vs `model_send_failures` — **FR3-B3: not derivable from today's rows** (failure rows carry the last error's class+status only, no candidate per error; recovered tasks lose intermediate failures). Slice 1 threads candidate refs through the failover walk: a **new capture at send-failure time** appends `{candidate, class, status, bucket}` to the request's in-memory `attempts`, threaded to settle and rolled into the episode; bucket = the §5.2 mapping table. `escalated` — **FR3-B5: not settle-transient as-is** (settle resets struggle bumps before the row is built, and the threaded `struggle_hit` flag alone cannot say "bumped" vs "judged clean"): pinned derivation = **`escalated` computed at row build from the threaded `struggle_hit` + the tier sequence** (verdict tier vs served tier across the episode's requests), never read back from post-reset session state. `cache_warm` — **FR3-B5: needs a pre-step snapshot**: pinned as the `last_ref` snapshot taken *before* `adapter.step` (the step overwrites `last_ref`, so settle can never see the pre-step value unaided), threaded into settle like `struggle_hit`/`core_row`; `cache_warm = (served candidate == pre-step snapshot)`, i.e. §38 pin kept. `propensity` + `assignment` (`router`/`trial`/`shadow`/`user-pin`; deterministic routing logs 1.0, trials log the trial share — keeps a later off-policy estimator possible); honest `status`/`error_class` from `StreamReport` (**B49-live today** — settle derives both; no longer hardcoded `"ok"` on interrupted/errored streams); `actual_cost`/`actual_basis` snapshot at settle **non-Claude only** (`api`/Go factor/`unpriced`) — Claude rows keep the §37 recompute, no snapshot stored; `judge_score` (0–4) + `judge_verdict` on the turn's closing request, copied to rollup, null when unsampled — **FR3-B4 (slice 4, three new pieces pinned):** (1) *final-answer capture* — `StreamReport` carries no content today and the tee buffer holds streaming text only transiently; slice 4 adds **bounded in-memory retention** of the final answer from tee/request (capped, transient, never persisted to the DB — grading input only, §5.7); (2) a **write-back UPDATE path** — the async judge lands *after* the rollup is written at turn close, so rollups need an update by `(session_id, turn_index)`; (3) a **basis flip** — when the judge lands, an `unknown`/objective-silent rollup flips to `judged` with its score/verdict; a hard objective failure never flips (judge advises, tests gate, §5.2).

**Retention:** `decisions` keeps newest 100k rows = ~20 days at ~5,000/day — drill-down only. A compact `task_rollups` table (one row per `(session_id, turn_index)`: stratum keys, candidate, basis/verdict, episode list-$ + quota totals, attempts/failures, propensity, coverage flags) keeps its own longer retention (default 365 days, batched pruning by writer, off hot path). Rollup written when a turn closes (next genuine §38 boundary or session expiry; title/compaction/tool-loop never close a turn). **FR3-G1a — close-on-expiry hook (pinned):** session eviction today (`sweep()` in `sessions.rs`: 24h idle TTL, or the 1h tail eviction above the 10k-cap) drops entries with **no close callback**, and a session resumed after eviction cold-loads from `meta_json` and can split one user turn across two episodes. Rule: **eviction of an entry with a non-empty pending turn closes that turn first** (rollup written with whatever basis the episode has reached; next-turn signal `unknown` — no boundary ever judged it), and the close is idempotent on `(session_id, turn_index)` so a resumed session re-closing the same turn is a no-op (UPDATE-OR-IGNORE, never a duplicate row). A resumed session whose cold-loaded `turn_index` matches a just-closed episode continues that episode (same key) rather than opening a new one. **FR3-G2 — pending-turn persistence (pinned):** the pending-turn accumulators (tool-outcome counts, `last_test_outcome`, attempt/failure captures, first-serving candidate, tier sequence) live in `SessionMeta` and are flushed with the existing write-behind `meta_json` (serde-persisted, same as `State`), **not** in-memory only. Memory-only accumulators would vanish on restart (episode silently dropped) or, worse, re-accumulate from zero and duplicate (the same turn counted twice under two incarnations). Persistence is what makes the B1 counter, the B2 counts, and the G1a resume rule all survive a restart coherently. Suggestions aggregate **in SQL** over rollups (`GROUP BY` stratum × candidate, index `(role,tier,task_type,candidate,closed_ts)`) — app never loads history into memory; 256m-safe. **FR3-G3 — decay-weighted effective-n:** a plain `GROUP BY` cannot do the §5.6 45-day half-life weighting (no per-row age weighting exists in plain SQL aggregation), so the decay is pinned to **exp() weighting inside the SQL aggregate**: each rollup row contributes `exp(-ln2 × age_days / 45)` computed in SQL from `closed_ts` versus a single query-time `now`, summed per stratum×candidate in the same `GROUP BY` — still one SQL pass, still 256m-safe, no history load. (A bounded streaming scan was the alternative; rejected — it reintroduces app-side history handling for zero benefit over in-SQL exp().) Hard reset on known version change (§5.6) stays a query-time row filter, unchanged.

### 5.4 Cost

| Basis | Rule |
|---|---|
| List-$ cost-per-clean | Episode list-$ total ÷ clean tasks in stratum. Headline ex-ante economics. Also report cost per attempt so cheap-but-rarely-clean cannot hide. |
| Quota tokens-per-clean | Episode quota total ÷ clean tasks, beside list-$ (research 17 §4); never collapse ledgers. |
| Actual snapshot | Non-Claude only (§5.3); Claude = §37 recompute. |
| Unpriced tasks | `NULL` price (never $0, existing rule) leaves **both** numerator and denominator; priced coverage shown per stratum, below named floor (default 80%) no cost suggestion there. |
| Judge/trial spend | Separate measurement ledger (judge calls, trial premium), never inside candidate cost-per-clean; GUI also shows all-in total so nothing is hidden. |

### 5.5 Judge handoff, sampling, input

Off hot path after settle: writer offers finished task to a **bounded in-memory queue (default 128, drop oldest, count drops)**; drop counter shown in status/GUI. Only scalars stored (score, verdict, basis, sampled/dropped); payloads memory-only, discarded after grading. **FR3-B4 (slice 4 plumbing, pinned in §5.3):** the final answer arrives via new bounded in-memory retention from tee/request (`StreamReport` carries no content today); the judge result lands *after* the rollup is written at turn close, so results write back through an **UPDATE by `(session_id, turn_index)`** and flip `unknown` → `judged` (never flips a hard objective failure). The §38 next-turn signal rides the existing boundary call; its pending-task state is the §5.3 persisted accumulator + boundary-held-open rollup (§5.2). Input within the 8,000-token cap (§38), priority: (1) task ask, tail kept; (2) final answer, redundant closing stripped; (3) tool evidence as counts + short sanitized snippets (final test outcome, unresolved vs expected failures marked); (4) next-turn signal if known. Truncation drops oldest tool evidence first, then head-truncates one oversize item; any truncation sets `judge_truncated` scalar so those grades can be excluded/down-weighted. **Model identity stripped** (no candidate/connection/provider/router/tier sent; self-id scrubbed) against self-preference bias (research 17 §1.2).

**Stratified random sampling:** objective-silent tasks at named rate (start 10%), objective-pass audits at lower named rate (start 2%, measures the §5.2 veto); seeded random per task id; achieved rate per stratum logged/shown (graded ÷ eligible after drops); dropped jobs = `unknown` coverage, never passes. **False-pass budget (single statement of it):** a false-pass budget is only certified by enough bad held-out cases. With zero false passes in held-out validation, the 95% upper bound is: 149 bad cases → 2%, 50 bad cases → 6%, 30 bad cases → 10% (rule of three, 3/n). The ~300-task labelling set (§5.7) — of which only a fraction are bad — cannot certify 2%. **Launch rule:** the judge stays in shadow (never influences suggestions) until the achieved 95% upper bound on held-out bad cases is ≤ 10%; that achieved figure must be shown next to any judge-based suggestion in the GUI. 2% is a later target needing ~150 bad held-out cases. Budget covers `false_success`, `incomplete`, **and subtly wrong explanations** (reported on its own line vs same budget; research 16 p17 401/403 inversion passed every design — if 4B cannot meet budget there, explain strata stay objective/next-turn only, judge dark for them). Judge = local 4B via JEV shim (~534 ms checklist call, research 16), free/local, never a candidate (§2).

### 5.6 Win rule (non-inferiority; no overlap wording anywhere)

Read-time over rollups, inside one stratum (§5.1). Per candidate: clean rate + interval, list-$ and quota cost-per-clean, attempts/clean, effective n (45-day decay half-life, research 17 §5; hard reset on known version change), coverage (§5.2/§5.4). Candidate **wins** (suggestion-eligible) only if all three hold: (1) **non-inferior quality** — 95% lower bound (Newcombe, difference of proportions) of candidate−incumbent clean rate above **−10 points** (default margin, configurable; replaces any "intervals overlap/do not exclude" logic, which is not a decision rule and appears nowhere as a gate); (2) **clearly lower cost-per-clean** — bootstrap 95% interval entirely below incumbent on the row's primary ledger **and** not clearly worse on the other ledger (its interval not entirely above incumbent's); both ledgers always shown; (3) **minimum clean rate** — candidate point estimate ≥ stratum floor (default 70%, configurable); below floor never wins however cheap. Gates per arm (effective tasks): <30 show nothing; 30–199 provisional low-confidence hint with intervals/coverage, no suggestion wording; ≥200 + win rule → suggestion eligible, never auto-applied in v1. No higher tier (the old ≥300 tier is dropped as unreachable for most strata, §5.9). −10 points needs ~200/arm for ~80% power only near an 85% clean rate; at a 70% clean rate ~200/arm gives only ~60% power, so lower clean rates need more tasks than 200/arm to reach the same power; a 5-point margin would need ~800/arm (n ∝ 1/margin²) and is not a default; GUI states margin used on every row and never describes the candidate as "proven equal" or "not worse" — only that it is within the chosen tolerance. Trial rows (§5.9) are the only unbiased source; observational rows stay labelled.

### 5.7 Calibration without storing text in DuskRouter

Off-DuskRouter, one-off offline script run by hand on this PC sampling OpenCode local history into a sanitized local labelling file (ask, final answer, tool outcomes; no secrets) — DuskRouter DB stores no text. ~**300 tasks** stratified role × tier × coarse type; split *before* fitting into fit slice (choose 4-item cut) and **held-out slice never used for fitting** (validate); report confusion matrix per class incl. §5.5 budget lines. Research 16 cuts do not transfer (§5.2) — refit here. **Pending user card "who marks"** (design does not decide):

| Option | Cost / risk |
|---|---|
| **Recommended: strong model marks, user checks ~50** | ~1–2 h user time; text goes to that provider for those calls; report checked-50 agreement with the cut (silver labels). |
| User marks all | ~5–15 h (1–3 min/task); gold labels, slowest. |
| No judge scoring | Zero labelling; judge slice (§8.4) never ships; explain strata mostly `unknown`/suggestion-free. |

Judge scores stay shadow-only and never influence suggestions (§8) until the held-out slice meets the §5.5 launch rule — achieved 95% upper bound ≤ 10% on held-out bad cases (with zero false passes, 149 bad cases certify 2%, 50 certify 6%, 30 certify 10%, rule of three 3/n; the ~300-task set alone cannot certify 2%, and 2% needs ~150 bad cases as a later target).

### 5.8 Scope vs promises

| Promise | v1 status |
|---|---|
| Model suggestions | **Delivered**, objective slice first (§8). Candidate = `(connection, model, effort/variant)`; win rule §5.6. |
| Model-group (rank line) suggestions | **Delivered** pooled: same model across grouped connections/efforts on one line (§33/§34 groups); group + per-candidate rows together; applying = hand-edit that line in Routers. |
| Tier-list suggestions — lead | **Delivered, observational.** Move model/effort up/down a Lead-Agent-Router (§33) tier or swap tier primary; lead never trialled (§5.9) so always labelled observational. |
| Tier-list suggestions — sub-agents | **Delivered.** Same kinds for Sub-Agent-Router (§26); trial-backed once stratum hits gate. |
| Router-setting suggestions | **Delivered for named settings:** tier line order/primaries, effort per line, share-grouping (§20/§34), load-balance profile preset (`balanced`/`usage-first`/`capacity-first`, §34) per router. **Deferred:** `complexFloor`, `cumThreshold`, `struggleThreshold`, `escalationCap`, `jevFallbackTier` (§36) descriptive only — changing them is an experiment, no observational suggestion. |
| Per-agent-role suggestions | **Deferred.** Agent name never reaches DuskRouter (§14) and per-role n is far under gate (§5.9); revisit only if a role signal reaches router (§27 future plugin). |
| Auto-apply/one-click | **Not v1.** Eligible suggestions link to Routers; user edits/saves. No evidence tier auto-applies. |

### 5.9 Trials (pending user card) and days-to-gate

**Pending user card "efficiency trials"** — design does not decide. Recommended: **time-boxed live trials, ~1 in 5 sub-agent tasks to ONE candidate per stratum, never lead** (propensity logged §5.3, spend separate §5.4, GUI names candidate/rate/window, stop/review at end — extension is a user decision; window set per stratum from the decay-adjusted days below, not a fixed 1–2 weeks — 1–2 weeks reaches the 200 gate only pooled). Alternatives: background re-runs/shadow replay (no live risk, but misprices agent trajectories, research 17 §2; comparative only) or watch-only (all rows stay observational, selection bias never removed).

Expected days for the candidate arm to reach 200 **effective** tasks (incumbent usually has history; §5.6 effective n uses a 45-day decay half-life, so effective n saturates near 65 × daily rate and compounds only while fresh tasks arrive). Assumptions stated for replacement with live counts after week 1: 20% trial share; tier mix Simple 40/Medium 35/Complex 20/Maximum 5%; types pooled (splitting by coarse type multiplies days by ~1÷type share). **These figures are best case:** unknown verdicts (§5.2), outages, unpriced rows (§5.4), and traffic that does not pass through DuskRouter all shrink the effective rate further.

| Role × tier | Candidate tasks/day | Decay-adjusted days to effective 200 |
|---|---|---|
| Sub-agent pooled | 131 × 0.20 ≈ 26.2 | ≈ 8 |
| Sub-agent × Simple | ≈ 10.5 | ≈ 23 |
| Sub-agent × Medium | ≈ 9.2 | ≈ 27 |
| Sub-agent × Complex | ≈ 5.2 | ≈ 58 |
| Sub-agent × Maximum | ≈ 1.3 | **Never reaches 200** (effective-n cap ≈ 85) |
| Lead (any tier) | — | **Observational only, forever in v1** (never trialled). |

So 1–2 weeks reaches the gate only pooled; most per-tier/per-type cells land provisional — GUI says so plainly. Per-agent-role is worse (largest role implementer ≈822/14 ≈ 59/day → ≈17 days pooled, ≈43 Simple-only; all others slower), hence §5.8 deferral.

## 6. Honest limits (in GUI copy)

Judge–human agreement on multi-step episodes unverified until §5.7 runs (research 17 §1.1); 4B misses factual inversions in explanations (research 16 p17) — those strata stay dark (§5.5). Coarse type from tool names is blunt (edit+test counts once as edit; ask difficulty within cell uncaptured). Early rows success-biased until §5.3; paired-baseline sparse where the configured baseline model is unset (`baseline_ref` stays `NULL` then, never fabricated) — say "based on N settled tasks." Vendor savings (RouteLLM/Not Diamond) unverified here, never UI numbers. Escalation charges first model (§5.2); say so wherever shown. Recovered intermediate failures are candidate-attributed only from slice 1 (§5.2/B3) — pre-slice-1 rows understate failover churn. Sessionless requests are meter-only, never grouped (§5.1/B1) — say so wherever counts appear.

## 7. Left to builder / user cards

User cards pending (not builder choices): "who marks" (§5.7), "efficiency trials" (§5.9) — builder proposes numbers inside the chosen option. Builder: exact judge sample rates beyond §5.5 starts, queue capacity beyond 128, `unknown`/priced floors (§5.2/§5.4) as named config with achieved rates shown; labelling file format/split seed/adjudication once "who marks" lands; 45-day half-life confirmation + unversioned-alias reset trigger; trial draw mechanism (hash vs random, propensity logged either way §5.3). Default: `did_task` stays dropped unless reworded evidence appears (research 16).

## 8. Slices (build order)

1. **Settle scalars + honest status** (§5.3) — settle-time threading only (zero new request-path work, FR3-B5), no content retention. Pins: B1 persisted `SessionMeta.turn_index`; B2 `ToolHit` classifier; B3 candidate-threaded failover capture + §5.2 bucket table; B5 `escalated`/`cache_warm` derivations. (Status/`baseline_ref`/`core_row` already live via B49 — this slice adds the missing scalars, not those.)
2. **Rollups + retention** (§5.3) — close at next §38 boundary/expiry (**G1a eviction-close hook, idempotent on `(session_id, turn_index)`**), persisted pending-turn accumulators (**G2**, in `meta_json`), objective clean derivation (§5.2), basis/coverage, batched pruning, SQL aggregation with **in-SQL exp() decay weighting (G3)**. **Objective signals ship first**; suggestions here objective-only and labelled so.
3. **Suggestions API + GUI** (research 15 §5 patterns; savings/Routers banner homes) — §5.6 win rule, both ledgers, coverage, observational labels; MCP thin read mirror only (apply stays Routers hand-edit, §5.8).
4. **Judge scoring, dark until calibration passes** (§5.5/§5.7) — bounded queue, stratified sampling, blind checklist, scalars back via **write-back UPDATE + basis flip (B4)** from **new bounded final-answer capture (B4)**, /**pending-task next-turn state (B4/G2)**. No suggestion use until held-out meets §5.5 budget (incl. subtly-wrong); only then a flag lets judged tasks fill `unknown`. Slices 2–3 ship usable regardless.

## 9. Sources

Research 15 (inventory, parent capture §2, additions §6); research 16 (36-case judge study, 534 ms checklist/144 ms pairwise, false-pass classes, 8k cap); research 17 (stratification/selection bias, cost-per-pass, ledgers, gates, smallest design); decisions §26/§33 seed routers, §34 load-balance profiles, §36 casing/JEV-fallback, §37 Claude seven-day rule, §38 once-per-turn/sticky/screening, §39 context. Code 2026-12-23: `store.rs` (24 cols + id; retention 390–398), `proxy.rs` purpose/`StreamReport`, `pipeline.rs` settlement/`NULL` rule, `api.rs` paired-only savings. Volume header: parent 14-day count.
