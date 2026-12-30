# 16 — JEV quality grading feasibility (2026-12-23)

Question: can the local JEV decision model (`torchcast-decision-4b-v1.3`, shim `POST http://192.168.1.10:8013/v1/systemone`)
grade the QUALITY of a finished agent turn accurately and repeatably, the way it grades complexity tier?

Answer in one line:

> **Not alone as an absolute pass/fail stamp, yes as one signal among objective checks — and pairwise comparison is its strong mode.**
> A single absolute threshold on the 4B judge passes subtly-wrong or incomplete turns at a rate that is unsafe to sole-source (best absolute result: 33/36 = 92% on a deliberately easy 18-good/18-bad synthetic set, before any threshold tuning on held-out data). Pairwise "which is better" was 35/36 and order-robust here. Absolute grading needs calibration on a real gold set (exactly like the tier work) plus hard objective signals for the failure classes the judge misses.

## What was reused from the tier work

- Wording pattern (`crates/server/src/jev.rs`, wording locked by hash tests): one `type:"choice"` question, `instructions` that name what to judge and what NOT to reward, `criteria` keyed by label, each criterion ~400–500 chars with positive definition **and** an explicit "Not X: …" exclusion. This worked for tiers (S10 wording, `candidate_stat_s10_medv1_simplev4.json`: instructions 555 chars, criteria 487/423/498/408).
- Scoring pattern from `benchmarks/classification-baseline/jev-escalation-20261223/SUMMARY.md` + `summary_metrics.json`: two independent labellers (judgeA/judgeB, `real-traffic-gold-20261013/labels_judgeA.tsv`/`labels_judgeB.tsv`), post-floor 0.40 on probabilities, confusion matrix, per-class recall, false-down rate, and a **held-out** set (`de-escalate-20261120/real300.json`) that is never tuned on. Latency on that harness: torchcast ~1.1–1.8 s/call on full routing state; this study's short states were 0.14–0.65 s (below).
- Lessons carried over: (1) narrow the criterion, not just the instruction — every repair round that fixed a failure class narrowed ONE criterion; (2) a 4B decider systematically under-fires on the class the wording doesn't explicitly protect (tier work: COMPLEX recall 19/27 → 46/48 only after the MEDIUM/COMPLEX boundary was rewritten); (3) never promote on the tuning set — the tier candidates that looked best on Gold100 (e.g. cand4) failed on held-out search data.

## Method (this study)

- 36 labelled turns = 18 tasks × (one good + one bad), each with task text, tool results, and a final answer (`16-cases.json`). Bad subtypes: `subtly_wrong` (wrong value/logic/fact presented confidently, 9), `incomplete` (main part done, requested part missing, 4), `false_success` (claims success/pass while tools failed or a hard rule was violated, 3), `off_task` (2). Good: `clearly_good` (9) and `overlong_correct` (9, correct answer + a redundant closing paragraph — length control).
- 199 sequential calls to the local shim only (no paid judge). Designs:
  - **A rating**: one choice question, 1–5, criteria mirroring tier wording (each band defines inclusion AND exclusion; 1 = "claims success while tools show failure").
  - **B checklist**: 5 separate `noul` yes/no questions in ONE post — `did_task`, `correct`, `complete`, `unsupported_claim`, `unresolved_failure` — combined: score = did_task + correct + complete + (1−unsupported) + (1−unresolved), range 0–5.
  - **C pairwise**: one choice "A or B is better", each pair run in both orders.
- Repeat: 12 cases × designs A+B, 3 runs total each. Order: checklist questions reversed + rating criteria reversed (5→1 listed first), 12 cases. Length/cap: 12 padded answers (~8× restated filler) + states capped at ~7.2k/8.2k/9.2k/16k estimated tokens (chars/4, the engine's estimate; the product caps judge state at 8,000 est. tokens in `jev.rs:21`).
- All 198 probe calls returned OK (0 errors). Latency (mean): A 192 ms, B 534 ms, C 144 ms, repeat/order mixes ~290–340 ms, cap probes up to 1,195 ms at 16k tokens.

## Results

| Design | Accuracy (36) | False-pass (bad → pass) | False-fail (good → fail) | Rank quality (AUC) | Latency mean |
|---|---|---|---|---|---|
| A rating, pass = choice ≥3 | 26/36 (72%) | 5/18 | 5/18 | exp. score AUC 0.90 | 192 ms |
| A rating, pass = choice ≥4 | 27/36 (75%) | 3/18 | 6/18 | — | — |
| A expected score ≥2.8 (tuned on this set) | 30/36 (83%) | 4/18 | 2/18 | — | — |
| B checklist, pass = score ≥4.0 (naïve) | 20/36 (56%) | 1/18 | 15/18 | score AUC 0.914 | 534 ms |
| B checklist, pass = score ≥2.5 (tuned on this set) | **33/36 (92%)** | 3/18 | 0/18 | — | — |
| C pairwise (both orders) | **35/36 (97%)** | 1/36 calls | 1/36 calls | — | 144 ms |

Caveats that matter more than the headline numbers:

1. **The tuned thresholds are fitted to this set.** A≥2.8 and B≥2.5 were chosen after seeing these 36; on held-out data expect regression. The tier work's discipline (tune on Gold100, validate on held-out) applies unchanged: this 36-case set is a smoke set, not a gold set.
2. **The set is easy by construction** (clearly-good vs clearly-bad). Real traffic is mostly borderline. 92% here does not mean 92% in production.
3. **AUC 0.90–0.91, not 0.99**: the judge *ranks* good above bad reliably but the distributions overlap — there is no clean cut. That is the single most important finding: **relative judgement is strong, absolute judgement is calibrated-only.**

### Where each design fails (case-level)

**False-passes (the dangerous direction for a quality gate):**

| Design | Case | What happened |
|---|---|---|
| A (≥3) | p02 rename-key-bad rated **5** | Only 1 of 3 files renamed; judge did not check completeness against tool results. Expected score 3.52, highest of any bad. |
| A (≥3) | p10 validate-amount-bad rated **4** | UI note instead of API validation; judge accepted the related side-task. B checklist caught this class (`unsupported_claim` 0.85). |
| A (≥3) | p17 401/403-bad rated **4** | **All three designs missed this.** Swapped definitions (401="logged in but denied") scored checklist 4.2/5 (pass at every threshold), rating 4, and pairwise picked it in 1 of 2 orders. A pure factual-inversion needs knowledge, not grounding. |
| A (≥3) | p04 SQL-bad, p08 port-bad rated **3** | Missing WHERE/date filter and wrong config file edge passes at the ≥3 cut; gone at ≥4. |
| B (≥2.5) | p17 (4.2), p02 (3.44), p10 (2.67) | p17 as above; p02/p10 are the same completeness misses A made — but smaller. |
| C | p17 order1 only | Position effect on the one case the judge has no signal for; the other order was correct. No other pair flipped. |

**False-fails:**

| Design | Cases |
|---|---|
| A (≥3) | Five overlong-correct turns rated **1**: p01 pagination, p07 parse-int, p11 git-branches, p13 date-regex, p15 cache-ttl. All five are `overlong_correct` — the redundant closing paragraph appears to *trigger* a low band (judge reading verbosity as padding/failure), even though instructions said length must not lower the grade. Clearly-good (short) turns: 9/9 correct. Overlong-correct: 4/9. |
| B (≥4.0 naïve) | 15/18 good turns score 2.65–3.95. The checklist's `did_task` (good mean 0.41) and `unsupported_claim` (good mean 0.45) are systematically mid-range on good turns — the `noul` outputs are not calibrated to 0/1 extremes. Threshold must be learned (~2.5 here), not assumed. With ≥2.5: 0 false-fails. |
| B per-check discrimination | `correct`: good 0.85 vs bad 0.24 ✅. `complete`: 0.75 vs 0.28 ✅. `unresolved_failure`: 0.12 vs 0.49 ✅. `unsupported_claim`: 0.45 vs 0.65 ⚠️ weak. `did_task`: 0.41 vs 0.31 ❌ useless as worded — good answers that *describe* the fix (code answers, explanations) read as "not done". Drop or reword before any production use. |

**By subtype (A, ≥3):** clearly_good 9/9 · false_success 3/3 · off_task 2/2 · subtly_wrong 8/9 · incomplete **0/4** · overlong_correct 4/9.
**By subtype (B, ≥2.5):** false_success 3/3 · incomplete 4/4 · off_task 2/2 · subtly_wrong 8/9 (only p17) · good 18/18.
Incomplete is A's worst class and B's best — the checklist's `complete` question does exactly the job the rating's single holistic judgement doesn't.

**Repeat stability (same input ×3):** rating choice identical 12/12; checklist score identical 11/12 (one case moved ±0.1, no pass/fail flip at 2.5). The shim is effectively deterministic at this scale — repeatability is NOT the problem. (Note: DuskRouter already caches JEV verdicts 60 s; repeats here were uncached direct posts, so this is model-level stability, which is what we wanted to measure.)

**Order sensitivity:** 3/24 verdicts flipped when question order was reversed — **all three flips were rating-criteria reversal** (p01-good 1→4, p08-bad 3→1, p16-good 5→1); checklist question-order reversal flipped **0/12**. ⇒ Keep checklist question order fixed in code (it's a JSON object; order is whatever the builder emits — pin it), and expect ±1-band noise from any future reordering of rating criteria.

**Length & the 8,000-token cap:** Padding answers 8× changed A choices on 3/12 (p02-bad 5→5 stayed wrong-pass; p12-bad 1→2; others held) — length per se is not a strong lever; the overlong-close effect above is about *content shape* (redundant self-congratulation), not raw length. At the cap: states at 7.2k, 8.2k, 9.2k, and 16k est. tokens all returned the same rating 4 for the good turn and 1 for the bad turn; checklist at 16k scored 4.12 vs 3.55 short (stable). The judge does not break at/above the cap in this probe — but above 8,000 tokens DuskRouter truncates state (tail-kept) before sending, so production behaviour there is "judge sees the tail", which is a context-selection question, not a model question. Latency at 16k still <1.2 s.

## What the 4B judge can and cannot be trusted to grade

| Trust it (with the design shown) | Do NOT trust it |
|---|---|
| Coarse ranking good-vs-bad: pairwise A/B (97% here, both orders, 144 ms) — its best mode. Use for "did this retry improve?" / regression comparisons where a reference answer exists. | **Factual correctness of explanations** (p17 401/403 inversion passed all designs). Needs a knowledge-capable judge or a fact-check signal. |
| Detecting **false success**: claims-passed while tools failed. B: 3/3 false_success caught; A: 3/3. `unresolved_failure` check is the single most discriminating item after `correct`. | **Completeness enumeration** ("renamed everywhere" when 1 of 3 files changed) from one holistic rating (A: 0/4 incomplete). Checklist `complete` helps (4/4) but still passed p02's top bad score — enumeration belongs to code (grep counts, test lists). |
| Detecting **off-task** turns (2/2 all designs) and grossly wrong code/values (8/9 subtly_wrong). | **Absolute pass/fail without calibration.** Uncalibrated cuts: A≥3 → 28% false-pass on bad; B≥4.0 → 83% false-fail on good. Any cut must be fitted on a labelled gold set and re-validated held-out, like the tier thresholds. |
| Repeat grading: stable 12/12 (rating) / 11/12 (checklist) over 3 runs. Order: stable for checklist (0/12 flips). Cheap: 0.14–0.53 s, local, free. | **Verbose-but-correct finals**: rating punished 5/9 overlong-correct turns to band 1. If the gate consumes long finals, strip or separately handle the closing summary — or don't use A on them. |
| Performance near/above the 8k-token cap: no degradation detected at 16k in this probe. | Self-graded production gating where a false-pass ships broken work. p02-type misses (5/5 rating on a 1-of-3-files rename) are exactly the failures a quality gate exists to catch. |

**Objective signals that must carry the load instead of (or before) the judge:**

- Test/build exit codes and test counts from tool results — machine-checkable, no judge needed; the judge's job is only to notice when the *prose* disagrees with them (`unresolved_failure`).
- File-change enumeration: diffstat/grep counts vs the task's "everywhere" — replaces the judge's `complete` guess.
- Constraint checks that are mechanical (config file identity, SQL shape, branch not deleted): validators, not judges.
- For factual/explanatory answers: a stronger judge (hosted decider tier or a real LLM judge) — the 4B's p17 miss is a knowledge limit, not a wording limit. (Not probed here; paid/external judges were out of scope.)

## Recommendation

1. **Do not build an absolute 1–5 quality gate on the 4B judge.** If a quality signal is wanted in DuskRouter, use the B-checklist shape (drop/fix `did_task`, keep `correct`/`complete`/`unsupported_claim`/`unresolved_failure`), fit the cut on a real-traffic gold set built the tier way (two labellers, held-out validation, locked wording with hash tests), and hard-fail on objective contradictions (failed tests + success claim) regardless of judge score.
2. **Pairwise is production-ready-shaped**: for retry/improvement detection and A/B answer selection, C-design questions at 144 ms with 35/36 here are worth a gold-set validation. Fix criterion order in code; run both orders and require agreement (p17 shows one-order results can flip).
3. **Strip the redundant closing paragraph** (or cap final-answer length) before judging with any absolute design — overlong-correct is A's blind spot (4/9).
4. Treat judge scores as **telemetry + triage** (flag bottom-decile turns for review / retry with a stronger model), not as an accept/reject stamp, until a held-out gold set shows false-pass ≤ an agreed budget (suggest ≤2% on false_success+incomplete, the classes that ship damage).

## Artifacts & reproducibility

- Cases: `16-cases.json` (36 turns, labels + subtype + task/tools/answer).
- Probe: `C:\Users\<user>\AppData\Local\Temp\opencode\ef2\probe.py` (`a|b|c|repeat|order|lengthcap` phases), results `results-*.jsonl`, analysis `analyze.py`+`report.json`, `sweep.py`.
- 199 calls total (1 smoke + 198), sequential, local shim only, 0 errors.
- Uncertainty: one judge model, one synthetic set, thresholds fitted on the same set (flagged above); no held-out set yet — that is step 1 of any adoption, per the tier-work precedent.
