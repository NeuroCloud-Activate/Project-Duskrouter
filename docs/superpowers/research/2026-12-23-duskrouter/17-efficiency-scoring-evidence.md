# DuskRouter efficiency scoring — evidence review

Date: 2026-12-23 (America/New_York)
Question: how to score model efficiency — output quality, tokens, and cost per
successful task across subscription plans and API prices — from real traffic,
and use it to suggest better models and auto-router settings for lead agents
and sub-agents.

Method: current primary sources only (papers, vendor docs). Vendor marketing
numbers are labelled vendor-reported and unverified for DuskRouter's workload.
Design recommendations are labelled as such; sample-size numbers are derived
arithmetic, not external claims.

## Bottom line

| Decision | Recommendation |
|---|---|
| Primary quality signal | Objective episode outcome first (tests pass, no revert/re-ask, no escalation). Judge only fills gaps where no objective check exists. |
| Judge use | Sampled, paired, order-swapped, rubric-scored, calibrated against human labels — never a single always-on scalar judge. |
| Comparison unit | Per stratum (role × task type × difficulty tier), never global per-model averages. |
| Bias fix | Log routing propensity; 2–5% randomized exploration inside a tier + shadow paired replay on a sample. No off-policy estimator until volume justifies it. |
| Cost metric | Cost-per-pass at episode level: all attempts + retries + escalations + judge/shadow cost, divided by verified successes. Report list-price $ and quota tokens side by side. |
| Suggestion gate | No suggestion below minimum samples per stratum; show Wilson 95% CI; never auto-apply. |

---

## 1. How reliable is LLM-as-judge for code and agent output?

### 1.1 What the evidence actually shows

| Claim | Evidence | Limit |
|---|---|---|
| Strong judges match human preference on open chat at >80% agreement, about human–human agreement | Zheng et al., MT-Bench/Chatbot Arena: "strong LLM judges like GPT-4 can match both controlled and crowdsourced human preferences well, achieving over 80% agreement" https://arxiv.org/abs/2306.05685 | Chat preference, not code correctness or agent task success. Extrapolation to code/agent output is **unverified**. |
| Position order alone can flip rankings | Wang et al. (FairEval): altering answer order let Vicuna-13B beat ChatGPT on 66 over 80 tested queries under a ChatGPT evaluator https://arxiv.org/abs/2305.17926 | Small benchmark; direction (position bias is real and large) is the durable finding, exact rate is not portable. |
| Judges favour their own generations, beyond quality | Panickssery et al.: LLMs recognize their own outputs above chance; fine-tuning produced a linear correlation between self-recognition and self-preference strength https://arxiv.org/abs/2404.13076 | Demonstrated on GPT-4/Llama 2 era models; magnitude per current model pair is unverified. |
| Reliability needs deliberate design, not a prompt and hope | Gu et al. survey: reliability work = improving consistency, mitigating biases, adapting to scenario; proposes methods for evaluating the judge itself https://arxiv.org/abs/2411.15594 | Survey-level guidance, not a measured code-agent result. |

Code-specific caveat (**unverified gap**): none of the sources above measures
judge-vs-human agreement on multi-step coding-agent episodes (tool calls,
diffs, test runs). A judge that rates a final answer in chat is not evidence it
can audit a 40-step trajectory. Treat any judge score on agent episodes as a
proxy to be calibrated (Section 1.3), never as ground truth.

### 1.2 Known biases and mitigations

| Bias | Mechanism | Mitigation (source) |
|---|---|---|
| Position | First/second-listed answer wins regardless of quality | Balanced Position Calibration: score both orders, aggregate https://arxiv.org/abs/2305.17926 |
| Verbosity/length | Longer answers score higher independent of correctness | Rubric that scores correctness criteria before style; penalize length explicitly in rubric; compare length-normalized. Named as "verbosity bias" in Zheng et al. https://arxiv.org/abs/2306.05685 — quantitative length-controlled figures **unverified** here. |
| Self-preference | Evaluator recognizes and up-ranks its own outputs | Judge model must differ from candidate models; blind candidate identity https://arxiv.org/abs/2404.13076 |
| Limited reasoning | Judge cannot verify hard steps, rates fluency instead | Give judge executable evidence (test output, diff stats) in the prompt; rubric items per criterion, not one holistic score https://arxiv.org/abs/2411.15594 |
| Inconsistency | Same input, different score across runs | Multiple Evidence Calibration: generate multiple evaluations and aggregate https://arxiv.org/abs/2305.17926; temperature 0 in calibration runs (Langfuse workflow) https://langfuse.com/guides/llm-as-a-judge-calibration-skill |

### 1.3 Rubric/checklist design and calibration against humans

Design pattern supported by the sources (recommendation built from them):

1. **Decompose into checkable criteria**, each scored separately — e.g. for a
   coding episode: tests pass, scope respected (no unrelated files), no new
   lint/type errors, explanation matches diff. Braintrust's judge API maps a
   fixed choice set (A/B/C) to numeric scores per criterion, with pass
   thresholds and a Skip option for non-applicable cases
   https://docs.braintrust.dev/evaluate/llm-as-a-judge
2. **Blind + swap**: candidate model identities hidden; paired comparisons run
   in both orders and averaged (FairEval balanced position
   https://arxiv.org/abs/2305.17926).
3. **Calibrate before trusting**: build a small human-labelled set (Langfuse's
   published workflow: dataset with expected labels, run judge, report
   accuracy or full confusion matrix with precision/recall/F1/TPR/TNR, then
   iterate on disagreements) https://langfuse.com/guides/llm-as-a-judge-calibration-skill
4. **Re-calibrate on drift**: keep scoring a human-labelled sample of live
   traffic and compare judge vs human (Langfuse Score Analytics human-vs-AI
   agreement) https://langfuse.com/docs/evaluation/overview
5. **Judge selection is empirical**: Braintrust guidance — compare candidate
   judge models on representative examples with human scores, including
   ambiguous and failing cases, and measure judge cost/latency alongside
   agreement https://docs.braintrust.dev/evaluate/llm-as-a-judge

Minimum viable calibration set (recommendation): 50–100 human-labelled
episodes per stratum, oversampling failures and judge–human disagreements.
Below that, agreement percentages are noise (see Section 5).

---

## 2. Objective signals better than a judge, and how to combine them

For coding agents, executable outcomes dominate judge opinion wherever they
exist. SWE-bench defines success operationally: 2,294 real GitHub issues where
the model must edit the codebase, scored by whether the issue is resolved
against test suites https://arxiv.org/abs/2310.06770 — and the maintained
leaderboards still report "% Resolved" as the headline metric
https://www.swebench.com . No judge is involved.

Signal hierarchy for DuskRouter episodes (recommendation, ordered by trust):

| Tier | Signal | Why it outranks a judge |
|---|---|---|
| 1 — Hard outcome | Target tests pass; full suite no new failures; build/typecheck clean | Executable, reproducible, gameable only by cheating the tests |
| 2 — Hard outcome | Diff kept vs reverted; PR merged without major rework | Reveals downstream validity a judge at episode end cannot see |
| 3 — Behavioural | Retries >0, extra turns to recover, tool-error loops, escalation to a stronger model, user re-ask / correction | Each is a counted event, not an opinion; escalation is revealed preference that the cheap model failed |
| 4 — Judge | Rubric score on explanation quality, scope, style where no test exists | Only signal available for planning/review/judgement tasks |

How to combine (recommendation):

- **Tests gate, judge advises.** If Tier 1 passes, the episode is a success
  regardless of judge score. If Tier 1 fails, no judge score rescues it.
- **Behavioural penalties adjust cost, not success.** Retries and escalations
  are already inside episode cost (Section 4); count them there, do not also
  invent a penalty score.
- **Judge used only where Tiers 1–3 are silent** (e.g. design proposals,
  reviews, explanations), and even then calibrated per Section 1.3.
- **Report the frontier, not one scalar.** Harvard's cost-effective-agents
  notes give the canonical warning: a system at $120/100 tasks with 80
  successes ($1.50/success) vs $90/100 with 75 successes ($1.20/success) —
  the cheaper ratio loses 5 completions, so if policy requires ≥80% success
  the "cheaper" system is ineligible. Compare full quality–cost frontier plus
  per-task gains/losses https://cs2680.seas.harvard.edu/notes/cost-effective-agents

Kapoor et al. make the same point for agent benchmarks generally: narrow
accuracy-only focus produced needlessly complex, costly agents and mistaken
conclusions about where accuracy gains came from; cost must be a first-class
metric alongside accuracy https://arxiv.org/abs/2407.01502

---

## 3. The selection-bias trap and how to fix it

The trap: the router sends hard tasks to strong models, so the strong model's
episodes are harder (lower raw success), and the cheap model's episodes are
easy (inflated success). Raw per-model averages then "prove" the cheap model
is better and recommend downgrading exactly the tasks that need strength.
Two further twists from the sources:

- **Replay gap:** swapping a different model's answer into a logged transcript
  misprices an agent policy, because one early weak action changes later
  observations and creates retries — the trajectory the other model would
  actually generate differs https://cs2680.seas.harvard.edu/notes/cost-effective-agents
  (linked there as "The Replay Gap"; full text not independently verified here).
- **Drift confounding:** request mix and the model frontier both drift, so
  outcomes selected by the current policy are confounded with the current
  policy itself (Lee & Wong, preprint) https://arxiv.org/abs/2609.00662

Fixes, cheapest first (costs are design estimates, labelled as such):

| Method | What it fixes | Extra token cost | Weakness |
|---|---|---|---|
| Stratify by role × task type × difficulty tier (e.g. lead planning vs sub-agent execution; small fix vs multi-file feature) | Removes the largest confounder if tiers are honest | Zero — uses logged data only | Tier assignment itself can be gamed/misclassified; within-tier residual bias remains |
| Log propensity (probability the router assigned that model to that stratum) | Enables later correction; near-zero cost to start now | Zero | Propensity alone does not correct anything; needs an estimator |
| Small randomized exploration (ε = 2–5% of episodes in a tier routed to the tier's other acceptable model) | Unbiased within-tier comparison; the only method that fully breaks selection bias | ε × episode cost, plus expected quality loss on explored episodes (bounded by tier equivalence) | Slow to accumulate; needs guardrails so exploration never touches high-stakes tiers |
| Shadow paired replay: on a sample, re-run the same episode start on the alternative model in an isolated workspace, judge both blind and order-swapped | Paired comparison removes task-difficulty variance | One extra full episode per sampled task (sampling rate controls cost, e.g. 5–10%) | Replay gap for agents (above) — shadow branch may diverge from live trajectory; results are comparative, not absolute |
| Off-policy estimators (IPS / doubly robust) on logged propensities | Reweights logged data to estimate untried policies without new calls | Zero new tokens | High variance at low exploration; biased if propensities near 0/1 — i.e. exactly when the router is deterministic. Premature for a single-user router |

Recent theory supports the shadow-audit middle path: a rolling audit window
that evaluates a small fraction of prompts on several models, with
pessimistic reward / optimistic cost estimates and a window length traded
against drift https://arxiv.org/abs/2609.00662 (preprint, treat regret bounds
as unverified for DuskRouter's scale).

Recommendation: stratify + propensity logging now; ε-exploration (start 2%)
inside low-stakes tiers; shadow paired replay on a 5% sample for judge-based
tiers. Skip IPS/DR until exploration volume exists to support it.

---

## 4. Cost per successful task — retries, escalations, subscriptions

### 4.1 Definition (sourced)

Cost-of-Pass formalizes this as expected monetary cost of generating a correct
solution — i.e. spend divided by successes, not spend per attempt
https://arxiv.org/abs/2504.13359 . At episode level, Harvard's notes define
the ledger: every model call (main agent, planners, routers, compressors,
workers, verifiers), priced by actual provider rules for uncached/cached
input and output/reasoning tokens, plus tool fees, execution, memory, and
human review; offline costs (training, tuning, evaluation) kept in a separate
ledger https://cs2680.seas.harvard.edu/notes/cost-effective-agents

DuskRouter episode formula (recommendation, applying the above):

```
episode_cost  = Σ all model calls in episode (incl. retries, escalations,
                shadow/judge calls if attributable) at applicable price
cost_per_pass = Σ episode_cost over stratum / verified successes in stratum
```

Retries and escalations are therefore never "free fixes" — a cheap model that
fails twice then escalates pays for all three attempts. FrugalGPT's cascade
results are reported the same way implicitly: match the best single model's
performance at up to 98% lower cost, or beat it by 4% at equal cost — cascade
cost includes the cheap attempts that fell through
https://arxiv.org/abs/2305.05176

Vendor caution: RouteLLM reports >2× cost reduction without quality loss on
public benchmarks https://arxiv.org/abs/2406.18665 and Not Diamond reports
39–61% savings vs a fixed frontier model on Poly-SWE-bench/LongCodeQA
https://www.notdiamond.ai/blog/not-diamond-code-intelligent-model-routing-for-coding-agents
— both vendor/academic-benchmark numbers, **unverified** for DuskRouter's
traffic mix. Directionally consistent (routing saves real money); magnitudes
do not transfer automatically.

### 4.2 Subscription quota vs list price

Neither Cost-of-Pass nor the Harvard ledger prices quota directly; the
following is DuskRouter-specific reasoning (**unverified, domain logic**):

| Ledger | Price of a subscription token | When it is the right price |
|---|---|---|
| List price (API $/token) | Full API rate | Comparing ex-ante model economics; any token routed to API |
| Quota tokens (units consumed) | 0 marginal $ until quota binds | Day-to-day routing while quota is slack |
| Scarcity price (shadow) | List price of the fallback the quota exhaustion forces (or value of lost capacity) | Near/after quota cap, when one more subscription token displaces a paid or blocked call |

Practical consequence: a "free" subscription model is not free per successful
task once its quota is the binding constraint — its cost-per-pass migrates
toward the API fallback's cost-per-pass. Report all three: list-$ cost-per-pass,
quota tokens-per-pass, and current scarcity regime (slack / binding). Never
collapse them into one number.

OpenRouter's provider routing is the closest deployed analogue: it routes on
measured effective price ("what a good response would actually cost you, not
list price alone"), speed, and reliability from recent production traffic,
with weighted-random shares so improving providers get noticed
https://openrouter.ai/docs/guides/routing/provider-routing

---

## 5. How many samples before a suggestion is trustworthy?

Derived arithmetic (standard binomial intervals; these are calculations, not
cited claims):

| Goal | n per model per stratum | Note |
|---|---|---|
| Estimate success rate ±10 pts (95% CI, worst case p=0.5) | ≈ 96 | Wilson interval preferred at small n |
| Estimate success rate ±5 pts | ≈ 384 | |
| Detect 80% vs 70% success difference (80% power, unpaired) | ≈ 290/arm | Paired shadow design needs fewer (variance from task difficulty removed) |
| Judge–human agreement ±5 pts (calibration set) | ≈ 384 labelled episodes | 50–100 is a smoke test, not calibration |

Working gates (recommendation):

| Samples in stratum | Action |
|---|---|
| < 30 | Show nothing. Collect only. |
| 30–100 | Provisional hint, labelled low-confidence, CI displayed |
| ≥ 100 with CI excluding the incumbent | Suggestion eligible (still never auto-apply) |
| ≥ 300 | Confident suggestion; eligible for one-click apply |

Decay when models change (recommendation, supported in direction by
https://arxiv.org/abs/2609.00662):

- Weight episodes exponentially (half-life ~30–60 days) or use a rolling
  window; a model silently updated by its provider invalidates old evidence.
- **Hard reset on model version change** where the version is known; where a
  provider serves unversioned aliases, treat a step-change in success rate as
  a reset trigger.
- RouteLLM found transfer learning across model swaps
  https://arxiv.org/abs/2406.18665 — useful prior, but DuskRouter traffic is
  not Chatbot Arena data; treat transferred priors as weak and overwrite them
  with local evidence quickly.

---

## 6. What routers and eval tools do today — and what to borrow

| System | What it does (primary source) | Borrow for DuskRouter | Caveat |
|---|---|---|---|
| RouteLLM https://arxiv.org/abs/2406.18665 | Trained router on human preference data + augmentation; >2× cost cut at equal quality on benchmarks; transfers when strong/weak models swap | Preference-pair training idea; transfer as weak prior | Trained on chat preferences, not agent episodes |
| FrugalGPT https://arxiv.org/abs/2305.05176 | Learned cascade: try cheap, score the answer, escalate only if score is low; up to 98% cost cut at GPT-4 parity | Scorer-gated cascade (our Tier-3 escalation signal is exactly this, observed in the wild) | Scorer quality bounds everything (Section 1) |
| LiteLLM Router https://docs.litellm.ai/docs/routing | Production gateway routing: weighted shuffle (default/recommended), cost-based, latency-based, usage-based; retries, cooldowns, fallbacks; custom strategy hook | Already the likely chassis: logging, fallbacks, custom-strategy seam. Do not rebuild plumbing | Its strategies optimize deployment selection, not task success |
| OpenRouter https://openrouter.ai/docs/guides/routing/provider-routing | Routes providers on measured effective price/speed/reliability from live traffic; rolling 5-min percentile windows; shares weighted-random | Effective-price-not-list-price; short-window live measurement for latency/price; small-share exploration of providers | Provider-level (same model), not model-selection quality |
| Not Diamond https://www.notdiamond.ai/blog/not-diamond-code-intelligent-model-routing-for-coding-agents and pricing https://www.notdiamond.ai/pricing | Per-turn coding-agent routing predicting future reward/cost incl. reasoning effort; cache-aware (staying on a warm-cache model can beat switching); learns from implicit feedback and session outcomes; $0.05/M routed tokens, ~100–150 ms added latency | Session-level (not per-call) optimization; cache-switching cost in the objective; implicit feedback (reverts, re-asks) as training signal | Savings figures vendor-reported, unverified; hosted service, payload-metadata only |
| Martian / RouterBench https://arxiv.org/abs/2403.12031 (code/data https://github.com/withmartian/routerbench) | 405k+ inference outcomes across models/tasks; benchmark proving no single model is optimal across all tasks | Per-task-type outcome matrix as the data model; benchmark methodology | Static datasets, pre-agent-trajectory era |
| Braintrust https://docs.braintrust.dev/evaluate/llm-as-a-judge | Judge scorers/classifiers with choice-score mapping, pass thresholds, Skip; guidance to validate judges against human labels incl. failing cases | Rubric scorer shape; judge-selection protocol | SaaS eval platform, not a router |
| Langfuse https://langfuse.com/docs/evaluation/overview and calibration https://langfuse.com/guides/llm-as-a-judge-calibration-skill | Trace scoring, LLM-as-judge on production traffic, human-vs-AI agreement analytics; published calibration workflow with confusion matrices | Calibration workflow; human-vs-judge agreement monitoring loop | SaaS eval platform, not a router |

Convergent lesson: every serious system separates (a) plumbing (LiteLLM/
OpenRouter), (b) per-task outcome evidence (RouterBench matrix, SWE-bench
tests), and (c) a learned or scored decision policy (RouteLLM, FrugalGPT,
Not Diamond). DuskRouter needs (a) already, (b) is the ledger in Sections 2–4,
and (c) should stay a transparent rule until evidence volume justifies a
learned router.

---

## 7. Recommended smallest design

Goal: accurate enough to trust a suggestion, cheap enough for a self-hosted
single-operator router. No learned router, no always-on judge.

**Components (in build order):**

1. **Episode ledger** at the LiteLLM/router seam: per episode — stratum
   (role, task type, difficulty tier), assigned model + propensity, all calls
   (tokens in/out/cached, reasoning tokens), retries, escalations, wall time,
   list-$ cost and quota tokens. (Schema only; no new services.)
2. **Outcome join**: tests pass/fail, revert, user re-ask, escalation flag —
   attached at episode close. Success = Tier 1 pass (Section 2).
3. **Stratified cost-per-pass table** per stratum × model: successes, attempts,
   Wilson 95% CI on success rate, list-$ cost-per-pass, quota tokens-per-pass.
   Exponential decay (half-life 45 days) + reset on model-version change.
4. **Exploration**: ε = 2% randomized assignment within low-stakes tiers only,
   propensity logged. Never explore on lead-agent/planning tier initially.
5. **Shadow paired sample**: 5% of episodes replayed from episode start on the
   stratum's alternative model in an isolated workspace; blind, order-swapped
   rubric judging (Section 1.3) only where no test exists. Shadow spend is
   charged to the measurement ledger, reported separately.
6. **Judge calibration**: 50–100 human-labelled episodes to start; judge (if
   used) must be a different model from all candidates; confusion-matrix
   report before any judge score influences a suggestion.
7. **Suggestion UX**: per stratum, show incumbent vs challenger with CIs and
   both cost ledgers; gate per Section 5; one-click apply, never automatic.

**What this deliberately skips:** learned/contextual router, IPS/DR estimators,
always-on judging, cross-user transfer learning. Each is listed below with
its trigger condition.

## 8. Alternatives and trade-offs

| Alternative | Design | Accuracy | Cost/complexity | Verdict |
|---|---|---|---|---|
| A. Judge-heavy online scoring | Judge every episode with a strong model, rank models by mean judge score | Low–medium: position/length/self-preference biases (Section 1); judge cost rivals episode cost; still selection-biased without stratification | Medium build, high running $ | Reject as primary; judge only for test-less tiers, sampled |
| B. Frozen offline benchmark replay | Curated task suite (SWE-bench-style) re-run per model on demand; production ledger only for cost | High validity per task, but suite ≠ real traffic mix; drifts stale; agent replay gap | High compute per evaluation round; medium build | Adopt later as a periodic check for candidate models before adding them to a tier; not the day-to-day signal |
| C. Learned contextual bandit router (RouteLLM/Not Diamond style) | Train per-turn model/reasoning-effort predictor on logged outcomes + implicit feedback | Potentially best at scale; needs volume DuskRouter may not have; feedback loops can entrench bias | Highest: training pipeline, drift monitoring, evaluation harness — Not Diamond itself warns routing is a continuously-moving research problem https://www.notdiamond.ai/pricing (vendor statement) | Defer until ≥ several thousand stratified episodes per tier; revisit trigger |

### Explicitly unverified / open

- Judge–human agreement on multi-step coding-agent episodes (no primary
  source found measuring this; MT-Bench figure is chat-only).
- Not Diamond and RouteLLM saving magnitudes on DuskRouter-like traffic
  (vendor/benchmark-reported).
- Optimal ε, shadow sampling rate, and decay half-life — starting values
  above are judgement calls, to be tuned from observed CIs.
- Subscription shadow pricing: quota mechanics differ per provider plan;
  per-plan mapping is DuskRouter configuration work, not settled here.

## Sources

- Zheng et al., Judging LLM-as-a-Judge with MT-Bench and Chatbot Arena — https://arxiv.org/abs/2306.05685
- Wang et al., Large Language Models are not Fair Evaluators — https://arxiv.org/abs/2305.17926
- Panickssery et al., LLM Evaluators Recognize and Favor Their Own Generations — https://arxiv.org/abs/2404.13076
- Gu et al., A Survey on LLM-as-a-Judge — https://arxiv.org/abs/2411.15594
- Ong et al., RouteLLM — https://arxiv.org/abs/2406.18665
- Chen et al., FrugalGPT — https://arxiv.org/abs/2305.05176
- Erol et al., Cost-of-Pass — https://arxiv.org/abs/2504.13359
- Kapoor et al., AI Agents That Matter — https://arxiv.org/abs/2407.01502
- Jimenez et al., SWE-bench — https://arxiv.org/abs/2310.06770 ; leaderboards https://www.swebench.com
- Hu et al., RouterBench — https://arxiv.org/abs/2403.12031 ; https://github.com/withmartian/routerbench
- Lee & Wong, Drift-Aware LLM Routing (preprint) — https://arxiv.org/abs/2609.00662
- Harvard CS2680, Cost-effective agents — https://cs2680.seas.harvard.edu/notes/cost-effective-agents
- LiteLLM Router docs — https://docs.litellm.ai/docs/routing
- OpenRouter provider routing — https://openrouter.ai/docs/guides/routing/provider-routing
- Not Diamond Code announcement — https://www.notdiamond.ai/blog/not-diamond-code-intelligent-model-routing-for-coding-agents ; pricing/FAQ https://www.notdiamond.ai/pricing
- Braintrust, LLM-as-a-judge evaluators — https://docs.braintrust.dev/evaluate/llm-as-a-judge
- Langfuse evaluation overview — https://langfuse.com/docs/evaluation/overview ; judge calibration — https://langfuse.com/guides/llm-as-a-judge-calibration-skill
