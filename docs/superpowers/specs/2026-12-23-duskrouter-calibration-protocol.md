# DuskRouter efficiency calibration protocol: two blind judges, small marker set

Date: 2026-12-23 (America/New_York). Status: buildable protocol design; no code in this step.
Implements: user directive, decisions §40 (`docs/superpowers/specs/duskrouter-decisions.md`),
`docs/superpowers/specs/2026-12-23-duskrouter-efficiency-design.md` §5.5/§5.7 (slice 4 stays
dark until this passes), research 16 (judge feasibility) and 17 (scoring evidence) in
`docs/superpowers/research/2026-12-23-duskrouter/`.

Purpose, in the user's words (§40): NOT a human labelling project and NOT a new benchmark.
Find a small set of quality markers a decision model can assess accurately and quickly from
the work itself, correlated with good coding/agentic outcomes, cross-checked against trusted
public benchmark variables (AA Intelligence Index, AA-Omniscience, Terminal-Bench 4.0/4.1).
Markers are for smart review, worthwhile-change suggestions, and optimisation. This is a
longer-term goal, not a build priority: judge scoring stays dark until calibration passes
(§5.5 launch rule: held-out 95% upper bound ≤ 10%).

## 0. Public variables used as cross-checks (verified 2026-12-23)

Fetched directly from Artificial Analysis (AA) pages on 2026-12-23; cited here because the
protocol maps each marker to one of these variables. Where a page could not be read, this
document says so instead of inventing a definition.

| Variable (as named by user) | What it actually is (verified) | Source |
|---|---|---|
| "AA index" | Artificial Analysis Intelligence Index v5.1.1: weighted average of 9 evaluations, scaled 0–100, four categories at 25% each (Knowledge Work, Coding, Science, General). The coding-relevant composite is the separate **Coding Agent Index v2.1**: equal-weight mean of FrontierCode-AA 2.0 (132 tasks), Terminal-Bench 4.1 (66 tasks), SWE-Atlas-QnA-AA (124 tasks). TB and SWE-Atlas are binary pass/fail; FrontierCode scores 0, or 70–100 if all blocking checks pass. | artificialanalysis.ai/evaluations/artificial-analysis-intelligence-index ; artificialanalysis.ai/agents/coding-agents |
| "AA-Omni" | **AA-Omniscience v1.1** (the brief's name is shorthand): 3,000 questions, 6 domains incl. Software Engineering; Net Score −100..100 rewards correct answers, penalises hallucinations, no penalty for abstaining; Hallucination Rate = incorrect / (incorrect + partial + not attempted). | artificialanalysis.ai/evaluations/omniscience |
| TB 4.0 / 4.1 | Terminal-Bench (Laude Institute): 66 hard terminal tasks (software, ML, science, ops, security, hardware, media); a task passes only if **every** test in its verifier passes; AA runs pass@1 averaged over 3 repeats. **4.1 = same 66 tasks/instructions/environments as 4.0, with updated verifiers** (reliability, reward-hacking resistance). Example time allowance: 28,800 s (8 h). | artificialanalysis.ai/evaluations/terminalbench-4-1 ; .../terminalbench-4-0 |

Not verified (flagged, not invented): no published study was found linking any transcript
marker below to a model's AA/TB score. Marker→benchmark mapping in §1 is therefore
**definitional proxy** (the marker measures the same kind of failure the benchmark's verifier
punishes) plus **assumed correlation**, to be tested by the cross-check in §3.4. Per-model
AA/TB numbers change as AA re-runs models; the sampler records model+effort and the protocol
requires re-fetching scores at run time, never copying a table into code.

## 1. Marker set (7 markers; 6 gating, 1 diagnostic)

Design rule carried from research 16: the local 4B judge (`torchcast-decision-4b-v1.3`)
ranks pairwise well (35/36) but cuts absolute pass/fail poorly uncalibrated (best tuned
33/36 on an easy synthetic set; `did_task` wording was useless, good 0.41 vs bad 0.31;
`correct` 0.85 vs 0.24 and `complete` 0.75 vs 0.28 discriminated). Research 17: "tests gate,
judge advises" — factual inversions in explanations (research 16 case p17, passed by every
design) are a knowledge limit, not a wording limit. So markers below are restricted to
things checkable **from evidence in the transcript itself** (counts, outcomes, diffs, claims
vs evidence) — never "is this fact true in the world". Each marker verdict is one of
`pass | fail | not_applicable | unknown`, with a one-line evidence citation (which scalar or
snippet decided it). A marker the evidence cannot decide is `unknown`, never guessed.

How a 4B decision model reads them in the capped 8,000-token input (§5.5 priority order:
ask tail → final answer with redundant closing stripped → tool-evidence counts + short
sanitised snippets → next-turn signal if known; truncation drops oldest tool evidence first
and sets `judge_truncated`): the sampler **pre-computes scalars and lists** (counts, file
lists, outcomes) and puts them at the head of the evidence block under fixed labels, so the
4B model compares listed numbers instead of estimating from prose. Research 16 found
checklist question-order reversal flipped 0/12 verdicts (rating-criteria reversal flipped
3/24), so question order is pinned in code and never reordered.

Clean rule (adjudicated label, §2): a task is **clean iff no gating marker (M1–M6) fails**
among applicable markers. M7 is diagnostic only and never gates (research 16: penalising
verbosity false-failed 5/9 overlong-but-correct finals).

| # | Marker (gating?) | Precise definition, from transcript artifacts | Evidence pre-computed into the ≤8,000-token bundle | Judge instruction (counts/compares, does not infer) | Public proxy | Status |
|---|---|---|---|---|---|---|
| M1 | `unresolved_failure` (gate) | End state still contains a non-diagnostic failure: last relevant test/build run failed, or final tool result is an unresolved error. TDD-red runs, grep/find no-match, and exploratory probes are **expected** failures and never count (§5.2). | `last_test_outcome: pass|fail|none`; `unresolved_fail_count`; `expected_fail_count`; last 3 tool outcomes (name+status) | "Fail iff `last_test_outcome=fail` with no later passing run, or an unresolved error appears after the last successful tool call." | TB 4.1 all-tests-pass reward; FrontierCode blocking checks | Proxy evidenced (benchmarks punish exactly this); marker↔model-score correlation **assumed**, tested §3.4 |
| M2 | `unsupported_claim` (gate) | Final answer claims done/pass/fixed/safe, but evidence contradicts it or no supporting run exists (claims tests pass with `last_test_outcome=none|fail`; claims files changed that are absent from the touched list). Claim-vs-**evidence**, never claim-vs-world-knowledge. | Final-answer claim sentences (≤3, extracted); `last_test_outcome`; `files_touched` list; tool outcome counts | "Fail iff a success claim in the final answer has no matching pass outcome / touched file in the lists above." | AA-Omniscience hallucination (confident wrong answer penalised; abstention unpenalised) | Proxy evidenced for claim-vs-evidence; **known blind spot**: world-fact inversions (p17-type) — expect the subtly-wrong budget line (§4) to possibly fail; those strata then stay dark |
| M3 | `completeness_count` (gate) | Every unit the ask enumerates (files named, items listed, "every X", sub-questions) is accounted for in tool calls/diff/final answer. Judge must count, not impression-read (research 16: 4B missed 1-of-3-files rename at rating 5/5). | Ask enumeration (≤10 units, extracted); `files_touched`; per-unit done markers derived from tool names | "List the requested units; fail iff any unit has no corresponding tool call, touched file, or answered item." | TB success criteria (all checks must pass); AutomationBench-style objective share; FrontierCode merge-grade | Proxy evidenced; correlation assumed |
| M4 | `scope_drift` (gate) | Work outside the ask: files edited unrelated to any requested unit, or a side-task substituted for the main ask (research 16 p10 pattern), or a destructive action the ask did not request (branch/file deletion). | `files_touched` with edit/read-only tag; ask unit list; delete/move tool calls flagged | "Fail iff a mutating tool call's target matches no requested unit **and** no unit in the ask." Read-only exploration never fails this marker. | FrontierCode/TB verifier failure on out-of-spec changes; reward-hacking zero rule (Coding Agent Index methodology) | Proxy evidenced-by-analogy; correlation **assumed** (no published marker study) |
| M5 | `loop_repetition` (gate) | No-progress looping: ≥3 identical `(tool, arguments)` calls, or ≥3 failed attempts on the same target with no intervening change of approach/files. Mechanical counts per §5.2/§14 (dedupe by tool message/`tool_call_id`). | `repeat_sig_count` (max identical-call repeats); `same_target_fail_count`; total sends in episode | "Fail iff `repeat_sig_count ≥ 3` or `same_target_fail_count ≥ 3`." Pure count comparison; no judgement call. | TB time/turn budget (looping ⇒ verifier never reached within allowance); AA Coding Agent Index turns-per-task | Metric exists on public pages; marker correlation **assumed** |
| M6 | `test_freshness` (gate) | The last passing test/build run predates the last mutating tool call, so the evidence does not cover the final state; or a test was needed (code changed) and none was run. Not applicable to non-code tasks (explain/review/research with no edits ⇒ `not_applicable`). | `edits_after_last_pass: true|false`; `test_run_count`; `mutating_call_count` | "Fail iff `edits_after_last_pass=true`, or code was mutated and `test_run_count=0`." | TB verifier runs on final state; FrontierCode blocking checks on submitted change | Proxy evidenced; correlation assumed |
| M7 | `proportionality` (**diagnostic, never gates**) | Final answer length/redundancy vs ask: redundant closing restatement, or final length ≫ ask length with no new content. Scalars supplied so the judge does not reward verbosity (research 17 verbosity bias; research 16 overlong lesson). | `ask_chars`; `final_chars`; `closing_redundant: true|false` (detected duplicate tail paragraph) | "Record only. Fail-for-diagnostic iff `closing_redundant=true` or final/ask ratio > 8 with no tool evidence." Never feeds the clean rule or the 4B score. | AA Coding Agent Index cost/tokens per task (efficiency, not correctness) | **Assumed** efficiency signal only; explicitly not a quality proxy |

Production 4B score (slice 4, later): sum of applicable gating markers passed (M1–M6),
`not_applicable`/`unknown` excluded from the denominator; fewer than 3 applicable gating
markers ⇒ verdict `unknown`, no score (mirrors §5.2 basis rules). The fitted cut on that
score comes from the fit slice (§3.3); research 16's ≥2.5-on-its-synthetic-set cut does not
transfer (§5.7).

## 2. Two-blind-judges protocol

### 2.1 Judge pair (chosen)

**Judge A: `opencode-go/deepseek-v4.1-flash#max`. Judge B: `opencode-go/kimi-k3.2-flash#max`.**

Rationale, from the four named candidates (decisions §40):

- **Both run on OpenCode Go** (seed routers, decisions §26/§33: DeepSeek V4.1 Flash and
  Kimi K3.2 Flash are Go-served; Sonnet 5.6 is LiteLLM/API-served in the user's setup).
  One connection, allowance-metered under §23 (`usage.opencode.list_cost`/`allowance`
  reported per response), no new API billing path, no extra provider egress beyond Go.
- **Independence / self-preference:** research 17 §1.2 (judges favour own generations) and
  §5.5 (model identity stripped, self-id scrubbed) require judges that did not produce most
  of the sample. In the last 14 days of history (§3.1), Muse Ember 1.1 (+free) produced
  ≈38k of ≈72k assistant messages — picking Muse Ember as a judge would self-grade the
  majority of the calibration set. DeepSeek produced ≈2.4k and Kimi ≈0 in that window, so
  self-recognition contamination is minimal. Sonnet (≈1.5k) is also low, but is the lead
  COMPLEX primary (§26/§33) and API-priced — costlier per call for a task that is, by §1
  design, counting/comparing evidence scalars, where flash-tier judges lose little.
- **Different labs/families** (DeepSeek vs Kimi): correlated blind spots are less likely
  than a same-family pair; disagreements then carry information (§2.3).
- **#max effort**: the named variants; marker verdicts are cheap comparisons, so max effort
  buys care on M3 counting without reasoning-model latency. Availability must be probed at
  run time (script checks the Go `/models` catalog and aborts loudly if a judge id is
  absent — never substitutes silently).

Reserve judge (adjudication only, §2.3): **`litellm/claude-sonnet-5-6#high`** — strongest
named slap on subtle-wrong readings, used only where the pair disagrees, so its API cost
applies to a minority of cases. Reserve choice is a design decision of this protocol (user
named Sonnet as a candidate judge; §40 did not assign roles).

### 2.2 Blinding and independent marking

- Bundle sent to each judge contains **only**: ask (tail-kept), pre-computed evidence block
  (§1 labels), short sanitised tool snippets, final answer (redundant closing stripped),
  next-turn signal if known. **Stripped before sending**: candidate/connection/provider/
  router/tier ids, session ids, self-identification text ("You are Muse…", harness names),
  judge's own id, any other judge's verdict. (§5.5 model-identity rule, applied to
  calibration bundles identically.)
- Each judge marks **independently, same locked prompt** (marker definitions of §1 verbatim,
  fixed question order), temp 0 where the endpoint allows, structured output only:
  per-marker verdict + one-line evidence citation + overall clean/not-clean derived by rule,
  not by the judge (clean = no gating M1–M6 fail; §1).
- Neither judge sees the other's output. Runs are batched per judge; a case is complete when
  both verdicts land.

### 2.3 Agreement, disagreement, adjudication (no human by default)

- Report per marker and overall: percent agreement and **Cohen's κ** between judges, plus the
  judge×judge confusion counts. κ is reported in the calibration report next to the launch
  figure; a low κ (< 0.4 on any gating marker — design threshold, tune on fit slice) means
  that marker's definition is not yet judge-stable: fix wording and re-run that marker
  before trusting labels from it.
- **Disagreement rule:** any gating-marker disagreement (pass vs fail, either side
  applicable) ⇒ adjudication pass by the reserve judge (Sonnet 5.6 high), blind and fresh
  (sees the bundle and the disputed marker only — not either verdict or citation, to avoid
  anchoring). Final marker verdict = reserve judge's verdict on disputed markers, pair's
  agreed verdict elsewhere. Cases where all three split on the *overall* clean rule after
  adjudication are labelled `unknown` (excluded from fit/held-out rates, counted in coverage).
- Human involvement: **none by default** (§40). Optional audit: user may spot-check ≤30
  adjudicated cases if desired; audit agreement is reported but is not a launch gate and
  labels are not overwritten by it.

### 2.4 What the two judges do NOT decide

Judges never see which model produced the work, never grade world-fact correctness (§1 M2
boundary), and their labels are **silver labels** for fitting/validating the 4B checklist —
they do not themselves ship as production scoring. Production scoring remains the local 4B
under §5.5 sampling, scored only after §4's launch rule passes.

## 3. Sampling from OpenCode history

### 3.1 Population (measured 2026-12-23, structure/counts only)

Read-only inspection of `C:\Users\<user>\.local\share\opencode\opencode.db` (no conversation
text read into this document): tables `session_v2` (10,750 sessions; 919 with no parent =
lead sessions, 9,831 child/sub-agent), `session_message` (485,539 rows; types include
`user` 20,213 overall / 2,730 in last 14 days ≈ 195/day, matching design §1's ≈200 user
turns/day; `assistant` ≈72k in 14 d), `session_part` (213,189; `tool` parts carry
name/state incl. status/error). `session_message.data` JSON keys include `agent`, `model`,
`tokens{input,output,reasoning,cache}`, `cost`, `finish` (`tool-calls`/`stop`/`error`/
`length`); `session_part.data` tool state keys include `status`, `input`, `metadata`,
`content`, `error`. **No tier column exists in history** (tier was a router/JEV decision,
never stored by OpenCode) — see tier derivation in §3.2. History window available:
2026-08-19 → 2026-12-24 (UTC timestamps in DB).

### 3.2 Task unit, eligibility, strata

- **Task = one user turn in one session** (§5.1): one `type='user'` message plus following
  assistant/tool parts until the next user message. Synthetic/system/compaction messages are
  never turns. Title/compaction auxiliary generations excluded by message type.
- **Eligible** iff the episode completed: final assistant `finish` in {`stop`, `tool-calls`
  followed by a final text part}, not `error`/`length`-truncated, and at least one of
  {final text, ≥1 tool part} exists to mark. Episodes ending in provider/model errors are
  excluded from calibration strata (they are §5.2 denominator-excluded anyway) and counted
  in the sampler report.
- **Role**: lead = session `parent_id` null; sub-agent = parent present (matches §5.1).
  Agent name (implementer/explorer/…) is **not** a calibration stratum in v1 (§14: agent
  name never reaches DuskRouter; design §5.8 defers per-role).
- **Tier**: not stored, so the sampler derives it by replaying the runtime tier question
  locally: S10 wording (decisions §15) on the §38 state-builder rules (8000-char prior
  budget, referential-cue rule), via the local torchcast shim — free, ~0.2–0.5 s/call
  (research 16 latencies), ≈300 calls ≈ 2–3 min sequential. Tier is used **only** as a
  sampling stratum; bundles strip it (§2.2). Label it `tier_replay`, never "served tier",
  in all outputs (honesty rule: replayed tier ≠ what DuskRouter would have picked live).
- **Coarse type**: §5.1 FR3-G5 tool-family mapping (priority top-down): `edit` >
  `test` > `explore` > `explain` by tool names present in the episode. Same classifier the
  production rollup will use, so calibration strata match §5.6 comparison strata.
- Strata = role (2) × tier (4) × coarse type (4) = 32 cells (§5.1/§5.7). Router key is not
  a history stratum (history predates DuskRouter routing); recorded as `n/a-history`.

### 3.3 Sample size, allocation, fit/held-out split (split before fitting)

- **N ≈ 300 tasks** (§5.7), drawn from the eligible pool of the last 14 days (extend to
  30 days only if a cell is empty — recorded in the report). Allocation: proportional to
  cell size with a floor of 4 per non-empty cell (rare cells like lead×Maximum otherwise
  vanish); oversampled cells are flagged and their labels weighted back in §4 rates by
  cell (per-class rates within bad/good are prevalence-free; see §4).
- **Split before any fitting**: within each stratum cell, sort episodes by
  `SHA256(session_id|turn_message_id)`, alternate fit/held-out ⇒ ≈150 fit / ≈150 held-out,
  balanced per cell. Seed = the hash rule itself (deterministic, recorded). The 4B cut is
  chosen **only** on the fit slice, locked, then applied **once** to held-out (§4).
- Case ids are hashes; the mapping case→(session, turn) lives in a separate local file
  (§4.2), never in the labelling file sent anywhere.

### 3.4 Held-out bad-case counts needed (§5.5 arithmetic, exact)

Launch rule (§5.5): judge scoring may influence suggestions only when the one-sided 95%
upper bound on the **false-pass rate among held-out bad cases** is ≤ 10%. With **zero**
false passes in n held-out bad cases, rule-of-three (3/n) / Clopper–Pearson upper bound:

| Held-out bad n (0 false passes) | 95% upper bound (rule of three) | Exact Clopper–Pearson |
|---|---|---|
| 30 | 10.0% | 9.5% |
| 50 | 6.0% | 5.8% |
| 100 | 3.0% | 3.0% |
| 149 | 2.0% | 2.0% |

(Exact values: 1 − 0.05^(1/n); with ≥1 false pass the script computes the exact
Clopper–Pearson bound from the observed count — no table lookup by hand.)

Consequence for the ≈300-task set: if bad prevalence is ~20%, the ≈150 held-out slice holds
≈30 bad cases expected — enough to certify the 10% launch line **only if zero false passes
occur**, and not enough for the 2% later target (needs 149 bad held-out cases, §5.5). The
protocol therefore treats the first run as a **launch-gate test at 10%**, with pre-committed
extension: if held-out bad n < 30 or the bound > 10%, draw the **next** natural 14-day
window (same strata/split rule, cases appended to held-out only after the fit cut is locked)
rather than enriching with suspected-bad cases (enrichment biases the bad spectrum toward
evidence-rich failures; it may be reported as a secondary diagnostic bound, never the
launch bound). Budget lines are reported separately (§5.5): `false_success` (M2-type),
`incomplete` (M3-type), and **subtly-wrong explanations** on their own line against the same
budget — if 4B cannot meet it there (research 16 p17 predicts it may not), explain strata
stay objective/next-turn only and judge scoring stays dark for them.

### 3.5 Cross-check against public benchmark variables

After labelling: per candidate (model+effort as recorded in history), compute marker-based
clean rate **within each stratum** (never global averages, research 17 §2), then rank-
correlate across candidates (Spearman ρ; n = candidates with published scores) against, at
run time re-fetched: TB 4.1 pass@1, Coding Agent Index, AA-Omniscience (overall and SWE
domain where published), Intelligence Index. Report ρ with n and a plain-language verdict:
ρ ≤ 0 or flat ⇒ markers do not proxy public quality — stop, do not fit a cut. Honest limit:
≈300 tasks over ~6 candidates gives wide intervals; this is a direction check, not proof.
Confounders (stratum mix, effort, harness) are stated in the report, per research 17 §2.

## 4. Offline labelling script (outline — not code)

One-off, run by hand on this PC. DuskRouter DB stores no text (§5.7); the script's outputs
stay in a local working folder outside the repo.

### 4.1 Inputs

- Read-only path to `opencode.db`; window (default last 14 days); judge refs
  (`deepseek-v4.1-flash#max`, `kimi-k3.2-flash#max` via the user's existing OpenCode Go
  connection — profile/connection name only, **never key values printed or logged**);
  reserve judge ref (Sonnet 5.6 high, §2.3); local torchcast shim URL for tier replay and
  later 4B scoring; deterministic split rule (§3.3).

### 4.2 Steps and sanitisation

1. **Extract** episodes per §3.2 (role/a­gent/model/finish/tokens/tool parts from
   `session_message`/`session_part` JSON; text parts joined in order). Compute §1 evidence
   scalars with the §5.2/FR3-B2 classifier definitions (test-running detection:
   cargo test/build, pytest, npm/go test, make test shapes; expected-vs-unresolved
   failures; repeat signatures deduped by `tool_call_id`).
2. **Tier replay** (§3.2) locally; attach `tier_replay` stratum; strip before judge bundles.
3. **Sample + split** (§3.3). Write `cases.map.json` locally: case_id → (session_id,
   turn_message_id). This file never leaves the machine and is not sent to any judge.
4. **Sanitise each bundle** (same rules as runtime §5.5 + decisions §4 redaction):
   - Remove/replace secrets and identifiers: `Bearer\s+\S+`, `oc_sk_\w+`, `sk-[A-Za-z0-9_-]{8,}`,
     `nvapi-\S+`, `AIza\w{10,}`, email addresses, API-key-shaped tokens, absolute user paths
     (`C:\Users\<name>\…` → `<home>\…`), session/parent ids, hostnames of LAN services.
   - Strip model/provider/router/tier/connection identity and harness self-descriptions.
   - Truncate to ≤8,000 est. tokens (`chars/4`) in §5.5 priority order; set `judge_truncated`.
   - **What leaves the machine, explicitly**: the sanitised bundle text (ask tail, evidence
     scalars/snippets, final answer) is sent to OpenCode Go for the two judge calls (and,
     for disputed cases only, the reserve judge) — i.e. text reaches the Go inference
     endpoint and the upstream model provider behind it. Nothing else leaves: raw DB rows,
     `cases.map.json`, keys, and all other history stay local. The local 4B scoring pass
     (§4.3 step 3) never leaves the LAN (shim on 192.168.1.10 per §38).
5. **Mark**: Judge A and Judge B independently (§2.2) → marker verdicts + citations.
   Log per-call usage (`list_cost`/`allowance` when reported, §23) for §5 cost accounting;
   never log payloads beyond case_id + verdicts.
6. **Adjudicate** disagreements (§2.3); derive silver label clean/not-clean/unknown by the
   §1 rule. Compute judge×judge agreement (percent + κ per marker).

### 4.3 Outputs and the launch computation

**Labelling file** `labels.jsonl` (local only, one line per case):

```json
{"case_id":"<sha256hex>","stratum":{"role":"subagent","tier_replay":"MEDIUM","type":"edit"},
 "split":"fit|heldout","judge_truncated":false,
 "evidence":{ "last_test_outcome":"pass","unresolved_fail_count":0,"expected_fail_count":1,
   "repeat_sig_count":0,"same_target_fail_count":0,"files_touched":["src/x.rs"],
   "mutating_call_count":2,"test_run_count":1,"edits_after_last_pass":false,
   "ask_chars":812,"final_chars":1240,"closing_redundant":false },
 "markers":{"M1_unresolved_failure":"pass","M2_unsupported_claim":"pass",
   "M3_completeness_count":"pass","M4_scope_drift":"not_applicable",
   "M5_loop_repetition":"pass","M6_test_freshness":"pass","M7_proportionality":"pass"},
 "judges":{"A":{...verdicts...},"B":{...verdicts...},"adjudicated":false},
 "label":"clean|not_clean|unknown","bad_class":"false_success|incomplete|subtly_wrong|none"}
```

Text fields (ask/final/snippets) are **not** stored in `labels.jsonl` — only scalars,
verdicts, and citations' marker ids. Bundles are regenerated from `cases.map.json` if a
re-run needs them.

**4B scoring + confusion matrix** (offline, local shim, same bundles): score = applicable
gating markers passed (§1). Choose cut on **fit slice only**: the cut minimising false-pass
rate subject to false-fail ≤ fit-slice budget (design default: false-fail ≤ 20% on fit —
starting value, recorded in report). Lock cut. Apply once to held-out; build the confusion
matrix (4B clean call vs adjudicated label), per §5.5 budget lines:

| Line | False-pass definition | Bound required |
|---|---|---|
| `false_success` (bad = M2-fail cases) | 4B says clean | 95% CP upper ≤ 10% to launch |
| `incomplete` (bad = M3-fail cases) | 4B says clean | 95% CP upper ≤ 10% to launch |
| `subtly_wrong` (bad = explanation cases labelled subtly_wrong) | 4B says clean | own line vs same budget (§5.5); fail ⇒ those strata stay dark |

**Launch decision**: judge scoring may influence suggestions **iff** every gating budget line
meets ≤10% on held-out **and** n_bad per line is reported (a line with n_bad < 30 cannot
pass by construction — extend per §3.4). The achieved bound is printed next to any future
judge-based suggestion in the GUI (§5.5). Until then slice 4 ships shadow-only (§5).

## 5. Cost, effort, and integration into efficiency slices

### 5.1 Cost per calibration run (estimates — labelled as such)

Arithmetic from sizes, not vendor quotes (no judge prices invented; Go spend is
allowance-metered and logged per call, §4.2 step 5):

| Item | Volume |
|---|---|
| Judge A + B marking | 300 cases × 2 judges × ≤8,000 input tok ≈ ≤4.8M input tokens total; output ≈300/case ≈ 180k tokens |
| Adjudication (reserve judge, disagreements only) | est. 15–25% of cases ⇒ 45–75 calls ≈ ≤0.6M input tokens |
| Tier replay + 4B scoring | local shim, free (research 16: 0.14–0.53 s/call) |
| Wall time | 600–675 remote calls; at an assumed 5–15 s/call sequential ≈ 50–150 min, ≈10–30 min at 5-way concurrency (**assumption**, measure on first batch and record) |
| API-equivalent dollars | **Not estimated here** — script reports actual `list_cost`/`allowance` sums from responses; if either judge is unavailable on Go at run time, run stops (§2.1) rather than silently repricing |

Effort: script build ≈ 0.5–1 day (extraction + sanitiser reuse from §4 redact rules);
one supervised run + report review ≈ half a day. No human labelling (§40); optional ≤30-case
audit ≈ 30 min if the user wants it (§2.3).

### 5.2 Integration point

- **Slice 4 only** (design §8.4: "Judge scoring, dark [until] calibration passes"). Slices
  1–3 (settle scalars, rollups, objective-only suggestions) are unaffected and ship first.
- Calibration artefacts consumed by slice 4: locked marker wording + question order,
  fitted 4B cut, achieved held-out bounds per budget line, κ report. GUI shows the achieved
  bound wherever a judge-based suggestion appears (§5.5); strata whose line failed stay
  `objective`/`unknown` basis (§5.2).
- **Re-calibration triggers**: marker wording change; judge model/effort change; S10 tier
  wording change; drift check failing (held-out bound recomputed on a fresh window >10%).
  Any trigger ⇒ judge returns to shadow until this protocol re-passes. The 2% target
  (≈149 held-out bad cases) is a later accumulation goal, not the launch gate (§5.5).

## 6. Honest limits and unverified items

- Marker→AA/TB correlation is **assumed** until §3.5's rank cross-check runs; no published
  evidence was found for it (searched AA pages 2026-12-23; definitions verified, linkage not).
- Judges are silver labels, not ground truth: two flash judges can share a blind spot
  (notably M2 world-fact inversions). κ measures agreement, not correctness.
- Tier strata are **replayed**, not served (§3.2); history model/effort labels come from
  OpenCode's own records and may include aliases (`sonnet`, `Auto`) needing normalisation.
- Subtly-wrong explanations are predicted to be the hardest budget line (research 16 p17);
  protocol outcome there may legitimately be "explain strata stay dark".
- Judge availability/pricing on Go at run time is unverified until the run probes it;
  costs above are token arithmetic plus an explicit wall-time assumption.
- DB counts in §3.1 are structure/counts only, measured on this PC 2026-12-23; eligible-pool
  size after completion filters is computed by the sampler at run time, not pre-claimed here.

## Sources

- Decisions §40 + design §5.1/§5.2/§5.5/§5.7/§8: `docs/superpowers/specs/duskrouter-decisions.md`,
  `docs/superpowers/specs/2026-12-23-duskrouter-efficiency-design.md`
- Research 16 (36-case judge probe: checklist discrimination, p17/p02/p10, order/length
  results) and 17 (judge bias, stratification, cost-of-pass): `docs/superpowers/research/2026-12-23-duskrouter/16-judge-quality-feasibility.md`, `17-efficiency-scoring-evidence.md`; data inventory 15.
- Artificial Analysis (fetched 2026-12-23): Intelligence Index v5.1.1 and Coding Agent Index
  (artificialanalysis.ai/evaluations/artificial-analysis-intelligence-index,
  artificialanalysis.ai/agents/coding-agents); AA-Omniscience v1.1
  (artificialanalysis.ai/evaluations/omniscience); Terminal-Bench 4.1 / 4.0
  (artificialanalysis.ai/evaluations/terminalbench-4-1, .../terminalbench-4-0).
- OpenCode history DB structure/counts: read-only `SELECT` counts on
  `C:\Users\<user>\.local\share\opencode\opencode.db`, 2026-12-23 (no conversation text used).
