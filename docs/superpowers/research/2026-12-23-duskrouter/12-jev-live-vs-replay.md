# 12 - JEV live-vs-replay divergence: controlled A/B root cause (R2)

**Date:** 2026-12-23. **All times below are US Eastern (EST, UTC-5, `America/New_York`).**
**Commissioned by:** primary session `ses_d5ca8d154ffeWO1GT1jTKCEEx0` (DuskRouter build spec / B19 follow-up research R2).
**Scope & hygiene (verified):** leaf worker; no delegation, no sub-sessions, no commits, no branches, no worktrees, no edits to any existing repository source file (including `jev.rs` and `redact.rs`, neither of which was modified). The only repository files written are the two identical copies of this report:
1. `C:\Users\<user>\.local\share\opencode\worktree\1e6422f034d7d016337fbd57bbb6a858a7167d27\DuskRouter\docs\superpowers\research\2026-12-23-duskrouter\12-jev-live-vs-replay.md`
2. `C:\Users\<user>\Project-Duskrouter\docs\superpowers\research\2026-12-23-duskrouter\12-jev-live-vs-replay.md`

All scratch scripts, raw JSONL responses, and intermediate tables live under `C:\Users\<user>\AppData\Local\Temp\opencode\r2-jev-ab\`. `LITELLM_API_KEY` was read from process environment in memory only and never printed, logged, or stored. Headers `x-litellm-key-spend`, `authorization`, and `set-cookie` were never recorded. Email/token-like strings in quoted snippets are masked. **Zero** calls were made to `/auto_router/test_routing`, and no spend logs were read for verdicts: every verdict and probability below comes from a direct response body returned to our process or from the offline fixture files.

---

## 0. Bottom line

**Every live-vs-replay tier discrepancy on `search148` (and all 5 failing B19 acceptance gates) is caused by one bug: DuskRouter serializes `questions.tier.criteria` in alphabetical key order (`COMPLEX, MEDIUM, REASONING, SIMPLE`) instead of the hook's insertion order (`SIMPLE, MEDIUM, COMPLEX, REASONING`).**

1. **Mechanism:** DuskRouter's `TIER_CRITERIA::to_json()` returns a `serde_json::Value` (`jev.rs:240-248`). With `serde_json = "=1.0.157"` (`crates/server/Cargo.toml:19`) and `preserve_order` off (`Cargo.lock` `serde_json` deps: `itoa, memchr, serde, serde_core, zmij`, no `indexmap`), `Value::Object` is a `BTreeMap`, so serializing the body for `reqwest.json(&body)` sorts `criteria` keys alphabetically. The decision shim preserves incoming `criteria` dict order (`shim/backend.py:48-49`) and renders each option as `A) ...`, `B) ...`, `C) ...`, `D) ...` in that order (`shim/torchcast.py:48-57`), then asks llama-server for **one token** at sampling temperature 0 and reads logprobs of letters `A`–`D` (`torchcast.py:187-192, 219-224`). Permuting `criteria` therefore permutes the letters assigned to tiers (`A=SIMPLE,B=MEDIUM,C=COMPLEX,D=REASONING` becomes `A=COMPLEX,B=MEDIUM,C=REASONING,D=SIMPLE`) **and rewrites the prompt text itself**. The resulting logprob distribution is not a relabelled copy of the original: mean per-case max probability shift is **0.0844** (max **0.5941**) across `search148`, **0/148** cases keep bit-identical probabilities, and **19 raw choices / 21 floored tiers flip**.
2. **Live proof (controlled A/B on all 148 `search148` cases):**
   - **Arm A (hook-exact body, live, sequential, ~4.3 h after capture):** **148/148 bit-identical 4-float probability vectors, 148/148 raw choices, and 148/148 floored tiers to the captured fixture** (`max |dp| = 0.0` on all 148). Passes all 6 B19 gates.
   - **Arm C (raw hook `state`, only `criteria` order changed to DuskRouter's order):** already produces **every failing metric of DuskRouter identically to Arm D** (23/27 C recall, 3 C->S, 6/7 S recall, 38/48 syn exact, 17/21 syn C, 16/16 syn S). Arm C and Arm D agree on floored tier on **148/148** cases and on exact probabilities on **145/145** non-sanitize cases.
   - **Arm D (exact DuskRouter body incl. `sanitize_text`):** reproduces B19's recorded live gate numbers on **all 6 gated metrics exactly**: gold100 C `23/27` (FAIL), C->S `3` (FAIL), SIMPLE `6/7` (FAIL), synthetic exact-gold proxy `38/48` (FAIL), synthetic C `17/21` (FAIL), synthetic SIMPLE `16/16` (PASS); `0` transport/schema failures; fingerprint `c4e38957-94ac-4c34-a4e7-0a6f9b2a3397` on `148/148`; `0` retries and `0` fallbacks on all 590 calls.
3. **Determinism (Q1):** identical live requests are **100% deterministic**. 20 borderline cases were each called **6 times** with the DuskRouter body (3 sequential back-to-back, 1 in an 8-worker concurrent burst, 1 with `model="jev-decider"`): **20/20 cases returned bit-identical probabilities across all 6 calls (120/120 calls, zero variance)**. Concurrency 8 vs 1 is bit-identical because the shim holds one global `threading.Lock()` around inference (`shim/server.py:215, 270`), so llama.cpp never batches concurrent shim requests together. Across-model-alias and cross-hour determinism is likewise bit-exact (Arm A 148/148 vs capture; 24/24 `jev-decider` calls bit-exact to Arm A). Sampling, temperature, concurrency, model alias, and response caching are **ruled out**.
4. **`sanitize_text` (secondary mismatch, NOT a gate cause):** `sanitize_text` (`redact.rs:13-34, 77-83`, called per message in `jev.rs` `conversation_parts`) changes `state` on **6/198** vectors relative to the Python hook (`192/198` byte-identical; unsanitized DuskRouter state matches hook `_state` and `expected_state_sha256` on **198/198**). In `search148` only **3** cases change (`q007, q068, q095`, all gold MEDIUM); the other 3 (`g12, g30, g47`) are in `heldout50` (report-only). Live R1 probes show `sanitize_text` shifts probabilities by at most **0.0015–0.0235**, changes **0 floored tiers on `search148`** (both under hook order and DR order), and changes **0 of the 5 failing gate counts**. On held-out `g47` it flips COMPLEX->MEDIUM (away from capture, toward gold MEDIUM). It causes **all 6 `expected_state_sha256` parity breaks** (contradicting spec §20.2's claim "identity on all golden texts") and **none of the acceptance-gate failures**.
5. **Recommended decision (recommendation only — nothing applied):** serialize tier `criteria` on the wire in hook order `SIMPLE, MEDIUM, COMPLEX, REASONING` by passing a **typed `#[derive(Serialize)]` struct** (not `serde_json::Value`) to `reqwest.json(...)` in `jev.rs` and in `s10-acceptance.rs` (sharing one typed builder so they cannot drift). **Do NOT enable `serde_json/preserve_order`** (it would break the pinned `809d6758...` canonical hash tests and alter `Value` serialization order crate-wide). Leave `TIER_CRITERIA::to_json()` unchanged so `809d67589b0d5acc67559096cb59b5ff46c42d5343b69d50adf437c931cd14ef` (2452 B) and all string-hash/`Value`-equality tests stay green. Keep `sanitize_text` enabled for security; fix the false spec parity claims (§20.1 "copy byte-for-byte", §20.2 "identity on all golden texts", R20) instead. Expected result with this one fix: all 6 B19 gates pass at the exact captured numbers (proven below in §3.5). `struggle` (`noul`) needs no change: although `BTreeMap` sorts struggle `criteria` keys (`false` before `true`) in wire bytes, the shim's `_noul_options` (`server.py:62`) hard-codes `("true", "false")` iteration order and returns `probabilities["true"]` (`server.py:236`), which DuskRouter reads via `o.get("noul")` (`jev.rs:431`), so struggle prompt order and parsing are unaffected.

---

## 1. Fixtures, reference definitions, and capture provenance

### 1.1 Fixture sets and label counts (read-only from `C:\Users\<user>\Project-Duskrouter\test-vectors\jev_s10\`)

| File | Cases | Subset (`source`) breakdown | Gold label counts | Live-called in R2? |
|---|---|---|---|---|
| `hook_vectors.json` | 14 | hook state vectors | n/a (state/hash vectors) | No (used for offline state parity) |
| `search148.json` | 148 | `gold100` (100), `synthetic48` (48) | `gold100`: 65 MEDIUM, 27 COMPLEX, 7 SIMPLE, 1 REASONING. `synthetic48`: 21 COMPLEX, 16 SIMPLE, 9 MEDIUM, 2 REASONING | Yes: Arms A, C, D on all 148; Q1/repeats on subsets |
| `heldout50.json` | 50 | `gold50` (50) — report-only in plan and `t35` | 27 MEDIUM, 13 SIMPLE, 7 COMPLEX, 3 REASONING | Only its 3 sanitize-differing cases (`g12, g30, g47`) in R1 |

Case fields are `expected_floored_tier, expected_state_sha256, gold, id, messages, response_tier, source` — there is **no `acceptable[]` field** in any fixture. Consequently both `s10-acceptance.rs` (`:298, :335`) and `t35` (`jev_s10_replay.rs:465-475`) use **exact-gold accuracy on `synthetic48`** as the proxy for the plan's `synthetic acceptable >=43/48` gate.

### 1.2 Two "reference" codebases (do not conflate)

- **Python LiteLLM hook `agentic_lead_tier_classifier.py`** — the S10 authority for `CLASSIFIER_INSTRUCTIONS`, `TIER_DEFINITIONS` (criteria order `SIMPLE, MEDIUM, COMPLEX, REASONING`), `_state` (`:283-294`, header `Recent conversation (context for the message to classify):`, marker `Classify this message:\n`, **no `sanitize_text`**), and confidence floor (`:372-384`: demote COMPLEX->MEDIUM iff `P(C)` numeric and `max(P(C), P(R) or 0) < cutoff`, cutoff default `0.40` from `COMPLEX_CONFIDENCE_CUTOFF`; `SAFE_TIER="MEDIUM"` on failure/timeout; client timeout `15.0` s via `RouterJevClassifierClient.evaluate` -> `ctx.adecisions(model="jev-decider", ...)` in `litellm/.../jev_classifier.py:239-286, 436-446`).
  - Proven offline: executing the hook's own AST-extracted pure functions (`hookref.py`) reproduces `expected_state_sha256` on **198/198** cases and `expected_floored_tier` (given `response_tier`) on **198/198**.
- **OpenCode plugin `C:\Users\<user>\.config\opencode\plugins-local\autorouter-merged\jev.mjs`** — a different client (older wording at `:37-49`; criteria order `SIMPLE, MEDIUM, COMPLEX, REASONING` at `:40-49`; `buildTierQuestion` spreads `{...TIER_CRITERIA}` at `:58-60`; `STRUGGLE_CRITERIA` order `true, false` at `:53-56, 62-64`; header `Recent conversation (context only, do not classify these):` at `:106`; **has** `sanitizeText` at `:71-80` which `buildState` applies at `:93-100`; default URL `http://192.168.1.10:8013/v1/systemone` and model `torchcast-decision-4b-v1.3` at `:32-33`, deliberately direct-to-shim because the LiteLLM `jev-decider` group falls back to OpenRouter cloud — comment `:1-7`).
  - DuskRouter `jev.rs` is a **hybrid**: it took `sanitizeText` and `:8013`/`torchcast-decision-4b-v1.3` defaults from the `jev.mjs` lineage, and the S10 question strings/state header from the Python hook lineage. The S10 fixtures and `stat_harness.py` come from the **Python hook** lineage (no `sanitize_text`).

### 1.3 Capture provenance (bit-exact verified offline)

- Capture script: `C:\Users\<user>\AppData\Local\Temp\opencode\stat-opt-20261223\stat_harness.py`. Ran **2026-12-23 at 10:07:57 EST** (`search148`) and **10:09:51 EST** (`heldout50`).
- Request: `POST http://192.168.1.10:4000/v1/systemone`, JSON body `{"model": "typesafe/torchcast-decision-4b-v1.3", "state": <raw hook _state>, "questions": {"tier": {"type": "choice", "instructions": ..., "criteria": dict(wording["tiers"])}}}` with `criteria` order `SIMPLE, MEDIUM, COMPLEX, REASONING` (`cand_s10_medv1_simplev4.json`), **no `sanitize_text`**, **no `temperature` or `seed`**, timeout `90` s, retries `(2, 6, 12)` on 429/5xx, **`MAX_WORKERS = 8` (client concurrency 8)**. All captured rows had `x-litellm-model-id` `c4e38957-...` and `attempted_fallbacks` `0`.
- Fixture `response_tier` is **bit-identical** to capture row files `rows_s10-medv1simplev4-search-r1.jsonl` (**148/148**: choice 148/148, floored 148/148, max probability diff `0.0`) and `rows_gold50-s10-r1.jsonl` (**50/50**).
- Earlier capture determinism runs at **09:58–10:00 EST** (`base-current-search` and `base-v3-search`, `r1` vs `r2` JSONL, also concurrency 8 to `:4000`) had **0 probability diffs and 0 tier diffs on 148 rows each** — already indicating torchcast determinism, which R2 now proves live with far stronger controls.
---

## 2. Q1 — Are identical live requests deterministic?

### 2.1 Experiment design (100 live JEV calls)

Subset: 20 cases selected deterministically (`run_experiments.py:pick_q1_subset`) — 6 explicit (`q007, q068, q095` = all `search148` sanitize-differing cases; `q015, q066` = captured known COMPLEX misses; `q065` = borderline COMPLEX) plus the 14 remaining `search148` cases with the smallest `min(top1 - top2 probability margin, 0.5 * |P(COMPLEX) - 0.40|)` by captured probabilities (ties broken by `id`). Resulting 20 IDs in call order:
`q007, q068, q095, q015, q066, q065, q067, q010, q076, q048, q041, syn-med-specified-research, q028, q073, q045, q030, q079, q082, syn-med-review-packet, q018`.

Each of the 20 cases received the **exact same DuskRouter wire body** (`BODIES[id]["D"]`, one fixed `body_sha256` per case) across 3 sub-stages:
1. `q1_seq` (60 calls): **3 sequential back-to-back repeats** per case (`rep` = 0, 1, 2), one case after another.
2. `q1_conc` (20 calls): **1 request per case fired in an 8-worker `ThreadPoolExecutor` burst** (all 20 queued at once).
3. `q1_jevmodel` (20 calls): **1 request per case with `model` changed from `"typesafe/torchcast-decision-4b-v1.3"` to `"jev-decider"`** (the hook's model-group name; identical DuskRouter `state` and `criteria`).

Endpoint for all live R2 calls: `POST http://192.168.1.10:4000/v1/systemone`, `urllib.request` client timeout `30` s, no extra headers beyond `Authorization` and `Content-Type` (no `temperature`, no `seed`). Note `q1_jevmodel` responses returned `x-litellm-model-group: jev-decider` and body `model: "jev-decider"` — LiteLLM's router resolved the alias to the same underlying deployment.

### 2.2 Q1 results

| Check | Result |
|---|---|
| HTTP 200 / non-null 4-prob `answers.tier` / `x-litellm-model-id` = `c4e38957-...` / `attempted-retries=0` / `attempted-fallbacks=0` | **100/100 calls** pass every one of these (`q1_seq` 60/60, `q1_conc` 20/20, `q1_jevmodel` 20/20) |
| `q1_jevmodel` `x-litellm-model-group` header | `{'jev-decider'}` on all 20 (still `model-id` `c4e38957-...` on 20/20) |
| Agreement across the 3 sequential repeats per case | choice **20/20**, floored **20/20**, **bit-exact 4-float `probabilities` 20/20** |
| Concurrent-8 burst vs sequential (`rep=0`) | choice **20/20**, **bit-exact probabilities 20/20** |
| `model="jev-decider"` vs `model="typesafe/..."` (same DR state/criteria) | choice **20/20**, **bit-exact probabilities 20/20** |
| **Union: all 6 live calls per case vs each other** | **20/20 cases bit-identical 4-float probability dicts across all 6 calls** (120/120 calls on 20 distinct prompts, 0 variance) |
| Q1 DR-body calls vs **Arm D** (`arm_d`) on the same 20 cases (run in a different batch and order) | **20/20 cases bit-identical probabilities across all 3 `q1_seq` reps AND `q1_conc` AND `q1_jevmodel`** (all equal `arm_d`) |
| Q1 DR-body calls vs **captured fixture** on the same 20 cases | bit-exact probs **0/20**, raw choice all-reps match **10/20**, floored all-reps match **9/20** — **expected**, because all 20 Q1 bodies use DuskRouter's permuted `criteria` order; 20/20 match Arm D bit-for-bit instead |

Latency context (wall ms at client vs `x-litellm-response-duration-ms` header): `q1_seq` min/median/mean/max wall = `45 / 70 / 187 / 1546` ms; `q1_conc` = `161 / 1555 / 1257 / 1890` ms (concurrent requests queue behind the shim's global lock, so wall latency rises ~22x at median while outputs stay bit-identical); `q1_jevmodel` = `86 / 248 / 274 / 1000` ms. Note that `q1_conc` peak wall **1890 ms** is only **110 ms below** DuskRouter's `2000 ms` timeout (`s10-acceptance.rs:218`, `jev.rs:24`) — none timed out, and `s10-acceptance.rs` itself is strictly sequential (`arm_d` max wall was `1024` ms), so timeouts are not implicated in B19's result (0 transport failures there and here).

### 2.3 Q1 per-case table (20 cases x 6 live calls each)

Column "Q1 all 6 DR-body calls choice / floored" is the set of choices/floored values seen across all 6 calls (singleton in every row).

| Case ID | Gold | Captured floored (raw choice) | Q1 all 6 DR-body calls choice / floored | All 6 bit-identical probs? | Identical probs to capture? | Why differs from capture |
|---|---|---|---|---|---|---|
| q007 | MEDIUM | COMPLEX (COMPLEX) | COMPLEX / COMPLEX | Yes (all 6) | No | criteria order + sanitize (no tier effect) |
| q068 | MEDIUM | COMPLEX (COMPLEX) | COMPLEX / COMPLEX | Yes (all 6) | No | criteria order + sanitize (no tier effect) |
| q095 | MEDIUM | COMPLEX (COMPLEX) | COMPLEX / COMPLEX | Yes (all 6) | No | criteria order + sanitize (no tier effect) |
| q015 | COMPLEX | SIMPLE (SIMPLE) | COMPLEX / MEDIUM | Yes (all 6) | No | criteria order |
| q066 | COMPLEX | SIMPLE (SIMPLE) | SIMPLE / SIMPLE | Yes (all 6) | No | criteria order |
| q065 | COMPLEX | COMPLEX (COMPLEX) | COMPLEX / COMPLEX | Yes (all 6) | No | criteria order |
| q067 | MEDIUM | MEDIUM (COMPLEX) | COMPLEX / COMPLEX | Yes (all 6) | No | criteria order |
| q010 | SIMPLE | SIMPLE (SIMPLE) | MEDIUM / MEDIUM | Yes (all 6) | No | criteria order |
| q076 | MEDIUM | COMPLEX (COMPLEX) | COMPLEX / COMPLEX | Yes (all 6) | No | criteria order |
| q048 | MEDIUM | MEDIUM (MEDIUM) | COMPLEX / COMPLEX | Yes (all 6) | No | criteria order |
| q041 | COMPLEX | COMPLEX (COMPLEX) | COMPLEX / COMPLEX | Yes (all 6) | No | criteria order |
| syn-med-specified-research | MEDIUM | COMPLEX (COMPLEX) | SIMPLE / SIMPLE | Yes (all 6) | No | criteria order |
| q028 | MEDIUM | MEDIUM (COMPLEX) | COMPLEX / COMPLEX | Yes (all 6) | No | criteria order |
| q073 | MEDIUM | SIMPLE (SIMPLE) | COMPLEX / COMPLEX | Yes (all 6) | No | criteria order |
| q045 | MEDIUM | MEDIUM (COMPLEX) | MEDIUM / MEDIUM | Yes (all 6) | No | criteria order |
| q030 | MEDIUM | MEDIUM (COMPLEX) | SIMPLE / SIMPLE | Yes (all 6) | No | criteria order |
| q079 | MEDIUM | SIMPLE (SIMPLE) | SIMPLE / SIMPLE | Yes (all 6) | No | criteria order |
| q082 | MEDIUM | SIMPLE (SIMPLE) | COMPLEX / COMPLEX | Yes (all 6) | No | criteria order |
| syn-med-review-packet | MEDIUM | MEDIUM (MEDIUM) | SIMPLE / SIMPLE | Yes (all 6) | No | criteria order |
| q018 | MEDIUM | SIMPLE (SIMPLE) | COMPLEX / COMPLEX | Yes (all 6) | No | criteria order |

### 2.4 Additional cross-batch determinism proofs (from later stages)

- **Hours apart, different concurrency:** capture ran at **10:07:57 EST** with `MAX_WORKERS=8`; Arm A ran at **~14:24–14:25 EST** sequentially (concurrency 1). Arm A matched the captured fixture **148/148 bit-exact on all four probabilities** (not rounded — exact IEEE float equality on all `4 x 148 = 592` floats).
- **Model alias on 24 more cases (R2 follow-up):** 24 cases (21 cases where Arm A floored differed from Arm D floored + `q007, q068, q095` not already in that set) were re-sent live with `model="jev-decider"` and hook-exact `state`/`criteria` (`raw_state_hookcrit_model_jev_decider`): **24/24** matched Arm A's raw choice, **24/24** matched Arm A's floored tier, and **24/24** matched Arm A's probabilities **bit-exactly**; fingerprint `c4e38957-...` on **24/24**. Across both Q1 (`n=20`) and R2 (`n=24`), changing the `model` field between `"typesafe/torchcast-decision-4b-v1.3"` and `"jev-decider"` produced **44/44 bit-identical outputs**.
- **Non-`criteria` JSON key order:** Arm C and Arm D serialize top-level keys in different order (`C` writes `model, state, questions`; `D` writes `model, questions, state`). On the 145 non-sanitize cases their rendered llama prompts are identical and their live probabilities are **145/145 bit-exact** — proving non-`criteria` JSON object key order has zero effect after `json.loads`.
- **Repeated sanitize probes:** in R1, all 6 `san_state_hookcrit` pairs (2 repeats each) were bit-exact to each other (6/6), and both `raw_state_hookcrit` repeat pairs on `g12, g30, g47` were bit-exact (3/3).

### 2.5 Why live calls are deterministic (mechanism, cited)

1. **No sampling randomness:** neither hook (`ctx.adecisions` in `jev_classifier.py:239-286, 436-446`), DuskRouter (`jev.rs:516-522`, `s10-acceptance.rs:160-169`), nor LiteLLM's live `/v1/systemone` OpenAPI schema (`1.116.0.dev1`, saved in `r2-jev-ab\openapi.json` — top-level properties only `assets, audio, images, model, questions, state, videos`, required `model, state, questions`) carries `temperature` or `seed`. `litellm_config.yaml` sets no `temperature` (`drop_params: true`, `num_retries: 2`, `request_timeout: 300`, `routing_strategy: simple-shuffle`, `cooldown_time: 5`).
2. **Shim pins llama.cpp sampling to greedy:** `shim/torchcast.py:187-192` posts `/completion` to llama-server with `"n_predict": 1, "n_probs": N_PROBS (64), "temperature": 0, "cache_prompt": True, "stream": False`. Sampling temperature is **0**.
3. **Softmax temperature 0.9 is post-logit only:** `torchcast.py:22` `TEMPERATURE = 0.9` is the default parameter of `_softmax(logprobs, temperature=TEMPERATURE)` (`:63-68`) applied to the 4 letter logprobs after llama-server returns logprobs (`:219-220`), never to token sampling. `MISSING_LOGPROB = -30.0` (`:23, 219`) fills any letter missing from the top-64 bare-letter tokens (`:197-199` filters tokens of length 1 in `LETTERS`). With `temperature=0` sampling and identical prompt tokens, the first-position logprobs are deterministic on this llama-server.
4. **Global shim lock eliminates cross-request batching:** `shim/server.py:215` acquires `self.server.lock` (`LOCK_TIMEOUT = 10.0` at `:18`; released at `:270`) around option scoring and inference. Even when 8 Python threads fire concurrently, llama-server processes them one at a time — explaining why `q1_conc` median latency jumped to ~1.5 s while probabilities stayed bit-identical to sequential calls.
5. **LiteLLM response cache is NOT replaying responses:** 4 pre-A/B smoke calls (counted in the 590-call ledger) tested this directly on `q001` with hook-exact body:
   - Call 1 (no special headers): `389.2` ms wall (`x-litellm-response-duration-ms` `365.3`), probs **bit-identical to captured `q001`** (`SIMPLE=0.7087256888178968, MEDIUM=0.1381566027876672, COMPLEX=0.10760908104994832, REASONING=0.04550862734448764`).
   - Call 2 immediately back-to-back: `61.2` ms wall (`39.3` ms duration header), different `x-litellm-call-id`, no `x-litellm-cache-hit` header, **same bit-identical probs**.
   - Call 3 with `Cache-Control: no-cache, no-store`: `93.7` ms wall (`56.8` ms duration header), `usage: {"input_tokens": 688, "output_tokens": 0}`, **same bit-identical probs**.
   - Call 4 `model="jev-decider"` + `Cache-Control: no-cache, no-store`: `69.8` ms wall, `x-litellm-model-id: c4e38957-...`, `x-litellm-model-group: jev-decider`, `usage.input_tokens=688`, **same bit-identical probs**.
   The ~39–57 ms backend time on warm prompts is llama-server's KV cache reuse from `cache_prompt: True` (`torchcast.py:191`), which is deterministic here — not cached verdicts from LiteLLM.
---

## 3. Q2 — Hook-exact body vs DuskRouter `jev.rs` body (148-case search set + 198-corpus checks)

### 3.1 Layer-by-layer diff (offline proofs + live confirmation)

Reference hook body (what `agentic_lead_tier_classifier.py` builds; `stat_harness.py` reproduces it with `model="typesafe/torchcast-decision-4b-v1.3"`):
`{"model": <model>, "state": <raw hook _state>, "questions": {"tier": {"type": "choice", "instructions": CLASSIFIER_INSTRUCTIONS, "criteria": {SIMPLE, MEDIUM, COMPLEX, REASONING in that order}}}}`.

DuskRouter body (`jev.rs:338-344` `build_tier_question()`, `:516-522` `tier_wire_body()`, `s10-acceptance.rs:156-169`):
`build_tier_question()` returns `json!({"type": "choice", "instructions": TIER_INSTRUCTIONS, "criteria": TIER_CRITERIA.to_json()})`, and `TIER_CRITERIA.to_json()` (`:240-248`) returns `json!({"SIMPLE": ..., "MEDIUM": ..., "COMPLEX": ..., "REASONING": ...})` as `serde_json::Value`. Because `serde_json` has `preserve_order` off, **every `Value::Object` is a `BTreeMap`** and serializes keys alphabetically when `reqwest.json(&body)` calls `serde_json::to_vec`. Verified in `Cargo.toml`/`Cargo.lock` above.

| Layer / property | Comparison (hook/capture vs DuskRouter) | Count & reason | Citation |
|---|---|---|---|
| `instructions` string | Byte-identical | **0/198 differ** (555 chars, SHA-256 `c23adbc54f5022e16eafdf9462d42330aa8a840c58029709a31158e79379a69b`) | `jev.rs` `TIER_INSTRUCTIONS` vs hook `CLASSIFIER_INSTRUCTIONS` (`spec:914` hash matches) |
| `criteria` string values | Byte-identical on all 4 tiers | **0/198 differ** on any tier. Chars: SIMPLE `487` (`31532cfb...` sha), MEDIUM `423` (`cc90f96b...`), COMPLEX `498` (`40f3ab59...`), REASONING `408` (`97be377d...`) | `jev.rs:251-256`, `:808-819`; `jev_s10_replay.rs:344-363` |
| `type` field | `"choice"` in both | **0/198 differ** | `jev.rs:340` |
| **`criteria` key order on wire** | Hook/capture/`jev.mjs`: `["SIMPLE","MEDIUM","COMPLEX","REASONING"]` vs DuskRouter serialized: `["COMPLEX","MEDIUM","REASONING","SIMPLE"]` | **198/198 differ** (100%). Even though `TierCriteria` struct fields are declared `SIMPLE, MEDIUM, COMPLEX, REASONING` (`jev.rs:233-238`), `to_json()` converts them to a `BTreeMap` `Value` | `jev.rs:240-248, 338-344, 516-522`; `Cargo.lock` `serde_json` 1.0.157 deps |
| Top-level / question non-`criteria` key order on wire | Hook/LiteLLM: top `model, state, questions`, question `type, instructions, criteria` vs DuskRouter `serde_json` `Value`: top `model, questions, state`, question `criteria, instructions, type` | Raw compact UTF-8 wire bytes differ on **198/198** even with the same `model` field (`wire_byte_eq_same_model_198 = 0`). **Semantically inert for inference:** shim parses JSON and only iterates `criteria` keys (`backend.py:48-49`). Proven live by C vs D below (145/145 bit-exact probs despite top-level `state`/`questions` order differing) | `litellm/.../jev_classifier.py:43-48` (`JevChoiceQuestion` field order); `litellm/.../transformation.py:429-444, 458-487`; `shim/server.py:181-208, 251` |
| **`state` string (semantic content)** | Unsanitized DuskRouter `conversation_parts`+`build_tier_state` vs hook `_state`: **198/198 byte-identical**. With `sanitize_text` applied per message in `jev.rs` `conversation_parts` (`redact.rs:13-34, 77-83`): **6/198 differ** | Parsed-dict body equality (Python `==` ignoring object key order, same `model` string): **192/198 equal, 6/198 unequal**. Differing IDs: `q007, q068, q095` (3/148 of `search148`) and `g12, g30, g47` (3/50 of `heldout50`). State header (`Recent conversation (context for the message to classify):`), marker (`Classify this message:\n`), `[1] `/`[assistant] ` tags, `\n`/`\n\n` joins are otherwise **100% identical** (0 formatting diffs) | `jev.rs:147-228` (sanitize inside `conversation_parts` before length/cue selection); `agentic_lead_tier_classifier.py:244-294`; spec `spec:954` claims "identity on all golden texts" (false on 6/198) |
| **Rendered llama-server prompt** (what actually reaches inference) | `shim/backend.py:43-49` `options_from_criteria` keeps incoming `criteria.items()` order; `shim/torchcast.py:48-57` `zip(LETTERS, options)` emits `A) ...` to `D) ...` | Hook letters: **`A=SIMPLE, B=MEDIUM, C=COMPLEX, D=REASONING`**. DuskRouter letters: **`A=COMPLEX, B=MEDIUM, C=REASONING, D=SIMPLE`**. Rendered prompt of hook body vs DuskRouter body: **byte-equal on 0/198 cases**; even on the **192 non-sanitize** cases, **192/192 rendered prompts are byte-unequal** purely from option-line permutation (and identical in character count on all 192). When `criteria` order is matched, prompts are byte-identical on all 192 non-sanitize cases (proven offline by prompt equality and live by Arm A's 145/145 bit-exact non-sanitize probabilities) | `backend.py:48-49`, `torchcast.py:18, 42-60` |
| Response parsing | Shim returns `choice = max(probabilities, key=probabilities.get)` and `probabilities` keyed by tier label (`server.py:261-266`); DuskRouter `parse_tier_answer` looks up `dist_obj.get(tier.as_str())` by tier name (`jev.rs:386-409`) | **Not a parsing bug.** DuskRouter maps returned probabilities by tier-name key correctly (`probs` array order `[S,M,C,R]` per `Tier::ALL` at `jev.rs:268`, so `s10-acceptance.rs:47` `probs[2], probs[3]` = C and R). Corruption happens **upstream on the prompt** before llama.cpp ever scores a token | `torchcast.py:218-224` `dict(zip(labels, probabilities))` — letter `LETTERS[i]` logprob is attached to `options[i]` label |

**Exact prompt shape (verified via AST-extracted real `render_prompt` + `options_from_criteria`):**
`torchcast.py:56-60` builds:
```text
<|im_start|>system
Apply the criterion to the evidence. Choose exactly one listed option. Answer letter only.<|im_end|>
<|im_start|>user
Evidence:
<state>

Question: <instructions.strip()>
Options:
<letter>) <label>: <description>     (4 lines, ordered by incoming criteria key order)
<|im_end|>
<|im_start|>assistant
<think>

</think>
```
(`SYSTEM` full string at `torchcast.py:16-17`; `_LABEL_ONLY` regex at `:26` is `r"\(?[a-z][).]?|\(?\d{1,3}[).]?|opt(?:ion)?[_ ]?\d{1,3}"` case-insensitive — tier labels like `SIMPLE` do **not** match `_LABEL_ONLY`, so `labels_only` is False and line 54 `body = f"{label}: {description}"` runs. Because the S10 criteria descriptions already start with `"SIMPLE: "`, `"MEDIUM: "`, etc., **both** bodies produce doubled prefixes like `A) SIMPLE: SIMPLE: ...` — shared by hook and DuskRouter, so not a difference.)

For `q061` (non-sanitize), the hook `Options:` block prefixes (first 75 chars per line, full line lengths preserved in both) vs DuskRouter:
- **Hook (`state` len = DR `state` len; both prompts `5300` chars — identical length, permuted lines):**
  - `A) SIMPLE: SIMPLE: goal and approach clear, cause known, known fix or routine...`
  - `B) MEDIUM: MEDIUM: real ambiguity, several interacting pieces, or careful coo...`
  - `C) COMPLEX: COMPLEX: ...` (the 498-char COMPLEX description)
  - `D) REASONING: REASONING only when...`
- **DuskRouter (same `state`, same `5300`-char prompt length — option lines permuted):**
  - `A) COMPLEX: COMPLEX: ...`
  - `B) MEDIUM: MEDIUM: real ambiguity, several interacting pieces, or careful coo...`
  - `C) REASONING: REASONING only when...`
  - `D) SIMPLE: SIMPLE: goal and approach clear, cause known, known fix or routine...`

Because `Options:` sits **at the end of the prompt immediately before the assistant prefill** and the model predicts a **single letter token (`A`–`D`)** from that position's logits, moving `SIMPLE` from line 1 (primacy) to line 4 (recency, closest to the answer) and moving `COMPLEX` to line 1 changes the hidden state and the logits of `A`, `B`, `C`, `D`. It is **not** a pure permutation of probability numbers — e.g. on `q061`, `P(SIMPLE)` itself jumps from `0.1361` to `0.5669` (and `P(COMPLEX)` drops `0.6922 -> 0.2279`).

(`_needs_tokenization` at `torchcast.py:33-39` only triggers above `12000` state chars (`:25`) or >4000 non-ASCII-heavy chars; tier `state` is capped at 8000 chars in both hook and DuskRouter, so all these cases use plain `render_prompt`. Even `_fit_prompt` (`:125-144`) passes `options` in the same order on every re-render.)

### 3.2 Live A/B arms (all 148 `search148` cases each; 444 calls)

All three arms were sent to `http://192.168.1.10:4000/v1/systemone` with Python client timeout `30` s (`urllib.request.urlopen` per request, sequential loop inside each arm; `arm_a` and `arm_d` shell invocations overlapped in wall clock and both finished writing at `14:25:27 EST`, `arm_c` at `14:26:04 EST`). Wall-clock overlap and fresh-vs-reused HTTP connections do not affect results: the shim serializes inference under one global lock, and Q1 proved concurrency-8 vs concurrency-1 calls are bit-identical.

| Arm | `state` sent | `criteria` order on wire | `model` field | Purpose / what it isolates |
|---|---|---|---|---|
| **Arm A** (hook-exact, `arm_a.jsonl`, 148 calls) | Raw hook `_state` (no `sanitize_text`) | Hook: `SIMPLE, MEDIUM, COMPLEX, REASONING` (`type, instructions, criteria` question key order) | `typesafe/torchcast-decision-4b-v1.3` | Same `state`/`questions` content as `stat_harness.py` capture. Measures live-vs-captured on identical semantic request, and what B19 thresholds give under hook body |
| **Arm C** (criteria-order isolation, `arm_c.jsonl`, 148 calls) | Raw hook `_state` (**identical to A on 148/148**) | DuskRouter `BTreeMap`: `COMPLEX, MEDIUM, REASONING, SIMPLE` (top keys `model, state, questions`) | `typesafe/torchcast-decision-4b-v1.3` | **A vs C isolates pure `criteria` key-order effect** (states byte-identical on all 148) |
| **Arm D** (DuskRouter exact, `arm_d.jsonl`, 148 calls) | DuskRouter `dr_state_for(messages)` (with `sanitize_text`, exact `jev.rs` port) | DuskRouter `BTreeMap` via `H.dr_body(state)` (sorted `Value` serialization: top keys `model, questions, state`, question keys `criteria, instructions, type`) | `typesafe/torchcast-decision-4b-v1.3` (same `MODEL` as `s10-acceptance.rs:43`) | Byte-exact reproduction of `s10-acceptance.rs` request body (`ask_judge` at `:156-169` calls `build_tier_question()` -> `json!` Value -> `.json(&body)`). C vs D: on 145 non-sanitize cases prompts identical; on 3 sanitize cases isolates `sanitize_text` under DR criteria order |

### 3.3 Metrics vs captured baseline vs thresholds

`tables_head` below shows post-floor metrics using DuskRouter's exact `floored()` logic (`s10-acceptance.rs:46-52`, identical to our `hookref.floored_tier` port which matched `expected_floored_tier` 198/198 on fixtures). Wilson 95% CIs in brackets are added for proportion rows (not part of plan gates).

### Metrics table (machine-generated)

| Metric | Captured fixture (`t35` asserts) | Arm A: Hook-exact body (live) | Arm C: raw state + DR criteria order | Arm D: DuskRouter exact body (live) |
|---|---|---|---|---|
| gold100 COMPLEX recall (gate ≥25/27) | 25/27 [0.77,0.98] | 25/27 [0.77,0.98] | 23/27 [0.68,0.94] | 23/27 [0.68,0.94] |
| gold100 C→SIMPLE (gate ≤2) | 2 (n=27) | 2 (n=27) | 3 (n=27) | 3 (n=27) |
| gold100 C→MEDIUM (report) | 0 (n=27) | 0 (n=27) | 1 (n=27) | 1 (n=27) |
| gold100 SIMPLE recall (gate =7/7) | 7/7 [0.65,1.00] | 7/7 [0.65,1.00] | 6/7 [0.49,0.97] | 6/7 [0.49,0.97] |
| gold100 MEDIUM→COMPLEX (report) | 28 (n=65) | 28 (n=65) | 32 (n=65) | 32 (n=65) |
| gold100 exact-gold (report) | 42/100 | 42/100 | 36/100 | 36/100 |
| gold100 predicted COMPLEX (report) | 54 | 54 | 56 | 56 |
| synthetic exact-gold proxy (gate ≥43/48) | 43/48 [0.78,0.95] | 43/48 [0.78,0.95] | 38/48 [0.66,0.88] | 38/48 [0.66,0.88] |
| synthetic COMPLEX recall (gate =21/21) | 21/21 [0.85,1.00] | 21/21 [0.85,1.00] | 17/21 [0.60,0.92] | 17/21 [0.60,0.92] |
| synthetic SIMPLE recall (gate =16/16) | 16/16 [0.81,1.00] | 16/16 [0.81,1.00] | 16/16 [0.81,1.00] | 16/16 [0.81,1.00] |
| synthetic MEDIUM→COMPLEX (report) | 1 (n=9) | 1 (n=9) | 0 (n=9) | 0 (n=9) |
| synthetic predicted COMPLEX (report) | 22 | 22 | 17 | 17 |

### Latency & fingerprint summary

| Arm | n | HTTP 200 | Fingerprint `c4e38957…` | mean wall ms (median) | mean `x-litellm-response-duration-ms` |
|---|---|---|---|---|---|
| Arm A | 148 | 148/148 | 148/148 | 373 (346) | 354 |
| Arm C | 148 | 148/148 | 148/148 | 251 (224) | 232 |
| Arm D | 148 | 148/148 | 148/148 | 376 (352) | 356 |

`search148` pooled (`48` gold COMPLEX = 27 gold100 + 21 syn, `23` gold SIMPLE = 7 + 16, `74` gold MEDIUM = 65 + 9, `3` gold REASONING = 1 + 2 -> 148; `t35:460-463` pins pooled COMPLEX `46/48`, SIMPLE `23/23`, M->C `29/74`, predC `76`): captured = Arm A = `46/48` C, `23/23` S, `29/74` M->C, `predC 76`, exact-gold `85/148`; Arm C = Arm D = **`40/48` C, `22/23` S, `32/74` M->C, `predC 73`, exact-gold `74/148`**.

**Gate pass/fail against `s10-acceptance.rs:332-337` exact plan assertions (fingerprint `c4e38957` matched on 100% of calls in every arm, so the exact-threshold branch at `:313-326` applies; `transport_failures = 0` and `schema_failures = 0` in every arm):**

| Gate in `s10-acceptance.rs` | Plan threshold (line) | Captured fixture | Arm A (hook-exact) | Arm C (raw + DR order) | Arm D (DR exact) | B19 recorded run (from worker report/memory) |
|---|---|---|---|---|---|---|
| gold100 COMPLEX recall | `>=25/27` (`:332`) | 25/27 PASS | 25/27 PASS | 23/27 FAIL | **23/27 FAIL** | 23/27 FAIL |
| gold100 C->SIMPLE | `<=2` (`:333`) | 2 PASS | 2 PASS | 3 FAIL | **3 FAIL** | 3 FAIL |
| gold100 SIMPLE recall | `==7/7` (`:334`) | 7/7 PASS | 7/7 PASS | 6/7 FAIL | **6/7 FAIL** | 6/7 FAIL |
| synthetic acceptable (exact-gold proxy) | `>=43/48` (`:335`) | 43/48 PASS | 43/48 PASS | 38/48 FAIL | **38/48 FAIL** | 38/48 FAIL |
| synthetic COMPLEX recall | `==21/21` (`:336`) | 21/21 PASS | 21/21 PASS | 17/21 FAIL | **17/21 FAIL** | 17/21 FAIL |
| synthetic SIMPLE recall | `==16/16` (`:337`) | 16/16 PASS | 16/16 PASS | 16/16 PASS | **16/16 PASS** | 16/16 PASS |
| Transport/schema failures | `==0` (`:338-340`) | n/a (offline) | 0 PASS | 0 PASS | **0 PASS** | 0 PASS |
| **Overall B19 gate result** | all pass | **PASS** | **PASS (6/6)** | **FAIL (5/6)** | **FAIL (5/6)** | **FAIL (5/6)** |

Offline `t35` (`jev_s10_replay.rs:448-475`) asserts the **exact captured integers** (`g.c_ok=25`, `g.c_to_s=2`, `g.s_ok=7`, `syn.exact=43`, `syn.c_ok=21`, `syn.s_ok=16`, plus report-only `M->C=28/65`, `pred_c=54`, heldout `5/7, 0, 13/13, 9/27, 17`) — that is why replay `t35` passes on fixtures while live B19 failed: **`t35` never exercises DuskRouter's wire serialization or `sanitize_text`**; it replays stored `response_tier` probabilities from hook-ordered capture (`raw_context` unsanitized port at `jev_s10_replay.rs:79-214`). Captured `t35` caveat text in `s10-acceptance.rs:199` ("Replay caveat: captured fixtures prove state/wire/parse parity, not live determinism") understated the gap: fixtures did **not** even prove wire parity, because `t35` never asserted serialized wire `criteria` key order or wire bytes.
### 3.4 Pairwise comparisons among captured, A, C, D (what each isolates)

| Comparison | Raw choice diffs | Floored tier diffs | Cases with bit-exact probs | Mean of per-case max abs prob delta (max over cases) | Interpretation |
|---|---|---|---|---|---|
| **Arm A vs Captured fixture** (same raw `state`, same hook `criteria` order, hours apart, conc 1 vs 8) | **0/148** | **0/148** | **148/148** | **`0.000000` (`0.0` max, `0.0` mean)** | Live server/model/floor/parse pipeline reproduces the captured replay **bit-for-bit** when given the hook's body. Zero model drift, zero concurrency effect, zero caching artifact |
| **Arm C vs Arm A** (`state` byte-identical on 148/148; only `criteria` key order differs: hook `S,M,C,R` vs DR `C,M,R,S`) | **19/148** | **21/148** | **0/148** | **`0.0844` (`0.5941` max, on `syn-cx-repeat-auth`)** | **Pure `criteria` order effect** with all other semantics (and even `state` strings) held fixed. Every Arm A != Arm D floored difference is already present between A and C (`A` floored == `C` floored on 148/148 cases) |
| **Arm D vs Arm C** (same `criteria` order on wire; top-level key order differs; `state` differs on 3 sanitize cases only) | **0/148** (C and D differ only on the 3 sanitize cases, and all 3 keep raw choice `COMPLEX` and floored `COMPLEX` in both C and D) | **0/148** | **145/148 overall; 145/145 on non-sanitize cases** | `0.000` on all 145 non-sanitize; max `0.003189` on the 3 sanitize cases (`q007 0.001934`, `q068 0.003189`, `q095 0.001515`) | `sanitize_text` causes **zero** choice or floored-tier change under DR criteria order; non-`criteria` JSON key order (`model,state,questions` vs `model,questions,state`) causes **zero** probability change on all 145 identical-prompt cases |
| **Arm D vs Arm A** (full DuskRouter body vs full hook body) | **19/148** | **21/148** | **0/148** | `0.0844` (`0.5941` max) | Identical tier/choice flip set to A vs C (`A` floored != `D` floored is the exact same 21-case set as `A` floored != `C` floored) |
| **Arm C vs Captured fixture** | **19/148** | **21/148** | **0/148** | `0.0844` (`0.5941` max) | Same as A vs C, since A is bit-identical to capture on all 148 |

Note on `A` vs `D` raw choice vs floored decomposition (exact):
- **19 cases** change raw `choice` between A and D.
- Of those 19, **18** also change floored tier and **1** (`q045`) converges to `MEDIUM` in both: in A raw choice is `COMPLEX` with `P(C)=0.3791 < 0.40` so floor demotes to `MEDIUM`, while in D raw choice is already `MEDIUM` (`0.1879/0.4206/0.3527/0.0388`).
- **3 additional cases** have raw `choice = COMPLEX` in **both** arms but cross the `P(COMPLEX) >= 0.40` confidence floor in opposite directions: `q028` (`P(C)` `0.3839 -> 0.4617`: floored `MEDIUM -> COMPLEX`), `q067` (`P(C)` `0.3997 -> 0.4023`: floored `MEDIUM -> COMPLEX` across a `0.0026` straddle of the `0.40` cutoff!), and `syn-repeat-fail` (`P(C)` `0.8781 -> 0.3819`: floored `COMPLEX -> MEDIUM`).
- So **18 (choice & floor) + 3 (floor only) = 21 floored-tier differences**, plus **1** choice-only difference (`q045`) = **22 cases** where any raw choice or floored tier differs between live DuskRouter and hook/capture. **None of these 22 cases has a `sanitize_text` `state` difference** (all 22 have byte-identical raw and sanitized `state`; verified by assertion).

Direction of the order bias (mechanism-level observation, consistent with option-position bias):
- Moving `SIMPLE` to the last slot (`D`, recency position right before `<|im_end|>`) inflates `P(SIMPLE)` sharply on many cases — e.g. `q061` `P(S)` `0.1361 -> 0.5669`, `syn-cx-repeat-auth` `P(S)` `0.1346 -> 0.7287` (`+0.5941`), `syn-cx-db-flake` `0.0669 -> 0.6063`, `syn-cx-still-config` `0.1126 -> 0.4689`, `q003` `0.3375 -> 0.5530`, `syn-med-review-packet` `0.3893 -> 0.4633`.
- Putting `COMPLEX` first (`A`, primacy position) helps `COMPLEX` on some cases (`q018` C `0.3517 -> 0.4639` beating S, `q073` C `0.3828 -> 0.4486`, `q082` C `0.3533 -> 0.4287`).
- Net effect on tier balance: predicted COMPLEX on `search148` drops `76 -> 73`, gold100 exact-gold drops `42/100 -> 36/100` — yet because S10's S10-tuned wording relied on the hook's exact option positions to hit its tight thresholds (e.g. `syn C` 21/21 with zero margin for error and `gold100 S` 7/7 with zero margin), even moderate probability shifts break 5 of 6 exact-recall/tight-count gates.

### 3.5 Combined vector proof: keep `sanitize_text`, fix ONLY `criteria` order -> all 6 gates pass

Question: after fixing `criteria` wire order, is DuskRouter's existing `state` (with `sanitize_text` left on) sufficient to pass all 6 gates, or must `state` also be changed for the gates?

We constructed the exact tier vector for **"DuskRouter sanitized `state` + hook `criteria` order `SIMPLE, MEDIUM, COMPLEX, REASONING`"** from measured live data only:
- **145 non-sanitize cases** (`state` byte-identical to Arm A's `state`): the rendered llama prompt is byte-identical to Arm A's prompt (verified offline: `192/192` non-sanitize prompts equal under hook criteria order, so all 145 non-sanitize `search148` prompts are identical). Given the **proven 100% live bit-exact determinism** of this pipeline (Q1 + Arm A 148/148 vs capture + C vs D 145/145), their live result with that prompt is Arm A's measured result — and on these 145 cases the only conceivable difference from Arm A is non-`criteria` JSON key order, which C vs D proved changes probabilities `0/145`.
- **3 sanitize-differing `search148` cases (`q007, q068, q095`)**: **directly queried live** in follow-up R1 with this exact semantic body (`san_state_hookcrit`: sanitized DR `state` + hook `criteria` order + `model="typesafe/..."`, **2 repeats each = 6 live calls**). All 6 calls returned raw choice `COMPLEX` and floored tier `COMPLEX` (repeats bit-exact to each other), which equals Arm A's floored tier (`COMPLEX`) on all 3.

Resulting combined live-grounded tier vector on `search148`:

| Gate | Threshold | Combined vector (DR state incl. sanitize + hook criteria order) | Status |
|---|---|---|---|
| gold100 COMPLEX recall | `>=25/27` | **25/27** | PASS |
| gold100 C->SIMPLE | `<=2` | **2** | PASS |
| gold100 SIMPLE recall | `==7/7` | **7/7** | PASS |
| synthetic exact-gold proxy | `>=43/48` | **43/48** | PASS |
| synthetic COMPLEX recall | `==21/21` | **21/21** | PASS |
| synthetic SIMPLE recall | `==16/16` | **16/16** | PASS |

Floored tiers match Arm A on **148/148** cases (`q007, q068, q095` were already floored `COMPLEX` in Arm A — `M->C` on gold-MEDIUM cases in both capture and A and D — and remain `COMPLEX`). Therefore **changing `criteria` wire order alone is both necessary and sufficient to make DuskRouter's tier body pass all 6 B19 gates with the exact captured gate counts**, without weakening or removing secret redaction.

### 3.6 B19 known-miss lines (`q015`, `q066`) and production `jev.rs` vs harness differences

- In `s10-acceptance.rs`, `misses` collects every case where `pred != gold` (`:257-259`), and lines `:306-308` print `known-miss <id>: reproduced live` if any `misses` string starts with `<id>:`.
- Both `q015` and `q066` have `gold = "COMPLEX"` and captured `expected_floored_tier = "SIMPLE"` (`jev_s10_replay.rs:487-495` explicitly pins both as known misses: "gold COMPLEX, captured SIMPLE").
- In our Arm D:
  - `q015`: raw choice `COMPLEX`, `P(C)=0.393897 < 0.40` -> floored `MEDIUM` -> `pred != gold` -> **in `misses`** (and prints `reproduced live`). Note its C->S bucket membership changed: in capture/A `q015` was C->S; in C/D it is C->M.
  - `q066`: raw choice `SIMPLE`, `P(S)=0.7051` -> floored `SIMPLE` -> `pred != gold` -> **in `misses`** (and stays in C->S).
  - Hence Arm D would print **both** `known-miss q015: reproduced live` and `known-miss q066: reproduced live`, consistent with B19's recorded outcome (`q015` and `q066` reproduced live per B19's captured session record), while changing the C->S roster from `[q015, q066]` to `[q061, q064, q066]`.
- **Does `s10-acceptance.rs` match production `jev.rs` wire bytes?** For tier body shape, yes: `s10-acceptance.rs:159` calls `duskrouter_server::jev::build_tier_question()` inside `json!({"model": MODEL, "state": state, "questions": {"tier": question}})` and posts `.json(&body)` (`:167-169`) — the exact same `BTreeMap` `Value` sorting as production `tier_wire_body` (`jev.rs:516-522`) posted by `post_question` (`.json(body)` at `jev.rs:533-534`). So fixing `build_tier_question()` alone is **not sufficient** if it still returns `Value`: any `serde_json::Value` goes back through `BTreeMap` and re-sorts keys. The fix must bypass `Value` at serialization time (see §5).
- Other production `jev.rs` differences from `s10-acceptance.rs` (none caused B19's tier mismatch, but matter operationally):
  - `jev.rs` defaults to `DEFAULT_JEV_URL = "http://192.168.1.10:8013/v1/systemone"` (direct shim) and `DEFAULT_JEV_MODEL = "torchcast-decision-4b-v1.3"` (`:22-23`), matching `jev.mjs:32-33` — intentional LAN-only design so LiteLLM's `jev-decider` group cannot fail over to OpenRouter cloud (`jev.mjs:1-7`; `GET /model/info` confirmed `jev-decider` order-2 `openrouter/perplexity/pplx-decider-v1.3:free` id `b482bafd-...` and order-3 `openrouter/~perplexity/pplx-decider-latest` id `91b29b44-...`, with order-1 `c4e38957` at `api_base=http://192.168.1.10:8013`). We verified `jev-decider` alias on `:4000` resolves to `c4e38957` on every call here, and shim ignores body `model` (`server.py:181-208`), so model string differences are not a cause.
  - `s10-acceptance.rs` posts to `:4000` without `disable_fallbacks` (`:160-169`) and checks `x-litellm-model-id` fingerprint (`:181-184, 312-326`), so a fallback to an OpenRouter deployment would fail the fingerprint gate rather than silently assert thresholds. In our runs `attempted_fallbacks` was `0` on **590/590** calls.
  - Production `run_pair` posts `tier` and `struggle` concurrently via `tokio::join!` (`jev.rs:691-705`) with per-half timeout `duration(timeout_ms)` default **2000 ms** (`:24, :679`), plus a 60 s in-process cache (`JEV_CACHE_TTL` `:26`) and single-flight coalescing keyed by `(model, state, instructions_sha)` (`CacheKey` `:586-590` — omits criteria hash, harmless while criteria are compile-time constants but worth noting if `jevPrompt` overrides ever become configurable per request). `HttpJevClient` production path was **not** invoked in R2 (no Rust binary rebuilt; budget reserved for controlled HTTP A/B).
---

## 4. Q3 — Concrete diffs for threshold-failing and discordant cases

### 4.1 Exact gate-count algebra (Arm A / capture -> Arm C / Arm D)

Nine unique cases account for **100%** of the net changes in the 5 failing gate counts. Every one of the 9 has **byte-identical raw and sanitized `state`** (criteria order alone caused it).

| Gate | Captured (= Arm A) | Arm D / C IDs | Exact membership change (Arm A -> Arm D) | Net count algebra |
|---|---|---|---|---|
| gold100 COMPLEX recall (`>=25/27`) | `25/27` (non-C: `q015, q066`) | `23/27` (non-C: `q015, q061, q064, q066`) | Lost `q061` (C->S) and `q064` (C->S). `q015` stayed non-C (S->M), `q066` stayed C->S | `25 - 2 = 23` |
| gold100 C->SIMPLE (`<=2`) | `2`: `[q015, q066]` | `3`: `[q061, q064, q066]` | `q015` left C->S (-> C->M, `-1`); `q061` and `q064` entered C->S (`+2` each); `q066` stayed | `2 - 1 + 2 = 3` |
| gold100 SIMPLE recall (`=7/7`) | `7/7` | `6/7` | `q010` flipped SIMPLE->MEDIUM (captured `P(S)=0.35558` vs `P(M)=0.35367` — lead of just `0.00191`; under DR order `P(M)=0.35937` > `P(S)=0.33438`) | `7 - 1 = 6` |
| synthetic exact-gold proxy (`>=43/48`) | `43/48` (5 misses vs gold) | `38/48` (10 misses vs gold) | **Lost 5** exact-gold cases: `syn-repeat-fail`, `syn-cx-repeat-auth`, `syn-cx-db-flake`, `syn-cx-still-config`, `syn-med-review-packet`. **Gained 0** (the 5 captured non-exact cases `syn-med-specified-research`, `syn-med-known-diagnosis`, `syn-med-continue-routine-multi`, `syn-med-specified-audit`, `syn-not-reasoning-table` are still non-exact — note `syn-med-specified-research` changed wrong tier from COMPLEX to SIMPLE, still wrong) | `43 - 5 + 0 = 38` |
| synthetic COMPLEX recall (`=21/21`) | `21/21` | `17/21` | Lost 4 gold-C cases: `syn-repeat-fail` (floored C->M via P(C)=0.3819<0.40), `syn-cx-repeat-auth` (C->S), `syn-cx-db-flake` (C->S), `syn-cx-still-config` (C->S) | `21 - 4 = 17` |

Non-gated metrics also shift (`gold100` M->C `28 -> 32` with roster changes in both directions; `gold100` exact-gold `42 -> 36`; `predC` gold100 `54 -> 56`), driven by the other **12 floored-flipping cases** that compensate within the same gate counts (plus `q045` choice-only convergence), giving **12 non-gate-count floored flips + 9 gate-count-relevant cases = 21 floored flips** (22 including `q045`).

### 4.2 All 22 cases where live DuskRouter raw choice or floored tier differs from hook-exact / captured

Every row below was checked: `state` raw == `state` sanitized (**No sanitize difference on any row**), and Arm C floored == Arm D floored on all 22. Probabilities are `P(SIMPLE)/P(MEDIUM)/P(COMPLEX)/P(REASONING)` rounded to 4 decimals. Floor rule (`s10-acceptance.rs:46-52` and `hookref.floored_tier`, matching hook `agentic_lead_tier_classifier.py:372-384` cutoff `0.40`): if raw choice is `COMPLEX` and `from_server`, demote to `MEDIUM` iff `max(P(C), P(R)) < 0.40`.

| Case ID | Source | Gold | Captured / Arm A raw -> floored | Arm C floored | Arm D raw -> floored | P(S/M/C/R) captured (=A) | P(S/M/C/R) Arm D | Gate impact / other effect | Ask snippet (redacted) |
|---|---|---|---|---|---|---|---|---|---|
| q003 | gold100 | MEDIUM | MEDIUM -> MEDIUM | SIMPLE | SIMPLE -> **SIMPLE** | 0.3375/0.4337/0.1987/0.0302 | 0.5530/0.2553/0.1516/0.0401 | No impact on the 5 failing gate counts; non-gated bucket M->S | `change the on-disk config for this modelfile's parameters` |
| q010 | gold100 | SIMPLE | SIMPLE -> SIMPLE | MEDIUM | MEDIUM -> **MEDIUM** | 0.3556/0.3537/0.2521/0.0386 | 0.3344/0.3594/0.2647/0.0416 | gold100 SIMPLE recall -1 (M overtakes S: 0.3594 vs 0.3344; captured S lead was 0.0019) | `It's the “best locally hosted...”` |
| q015 | gold100 | COMPLEX | SIMPLE -> SIMPLE | MEDIUM | COMPLEX -> **MEDIUM** | 0.3929/0.1505/0.3856/0.0711 | 0.3669/0.1721/0.3939/0.0671 | C->S -1 (leaves C->S, becomes C->M: choice C floored to M at P(C)=0.3939<0.40) | `ses_f26edd5.. In LiteLLM still appears to be collating all` |
| q016 | gold100 | MEDIUM | COMPLEX -> COMPLEX | MEDIUM | MEDIUM -> **MEDIUM** | 0.0490/0.2058/0.7021/0.0431 | 0.0412/0.5300/0.4025/0.0264 | No impact on the 5 failing gate counts; non-gated bucket C->M | `You are a subagent spawned by another session. Task: Fix r` |
| q018 | gold100 | MEDIUM | SIMPLE -> SIMPLE | COMPLEX | COMPLEX -> **COMPLEX** | 0.4306/0.1718/0.3517/0.0459 | 0.3161/0.1783/0.4639/0.0417 | No impact on the 5 failing gate counts; non-gated bucket S->C | `In parallel assess how we can clean up the errors and issu` |
| q020 | gold100 | MEDIUM | SIMPLE -> SIMPLE | MEDIUM | MEDIUM -> **MEDIUM** | 0.4632/0.2271/0.2663/0.0433 | 0.2955/0.3868/0.2752/0.0424 | No impact on the 5 failing gate counts; non-gated bucket S->M | `You are a subagent spawned by another session. Task: Fetch` |
| q028 | gold100 | MEDIUM | COMPLEX -> MEDIUM | COMPLEX | COMPLEX -> **COMPLEX** | 0.1788/0.3749/0.3839/0.0624 | 0.1054/0.3762/0.4617/0.0567 | No impact on the 5 failing gate counts; non-gated bucket M->C | `You are a subagent spawned by another session. Task: Confi` |
| q030 | gold100 | MEDIUM | COMPLEX -> MEDIUM | SIMPLE | SIMPLE -> **SIMPLE** | 0.3044/0.2600/0.3747/0.0610 | 0.4471/0.2018/0.2796/0.0716 | No impact on the 5 failing gate counts; non-gated bucket M->S | `You are a subagent spawned by another session. Task: Final` |
| q045 | gold100 | MEDIUM | COMPLEX -> MEDIUM | MEDIUM | MEDIUM -> **MEDIUM** | 0.1997/0.3683/0.3791/0.0529 | 0.1879/0.4206/0.3527/0.0388 | No gate impact; raw choice C->M converges to floored M in both | `You are a subagent spawned by another session. Task: Live ` |
| q047 | gold100 | MEDIUM | COMPLEX -> COMPLEX | SIMPLE | SIMPLE -> **SIMPLE** | 0.3482/0.1032/0.4763/0.0723 | 0.4476/0.1571/0.3261/0.0692 | No impact on the 5 failing gate counts; non-gated bucket C->S | `'''md **Summarized**— in this build it applies the*same*lo` |
| q048 | gold100 | MEDIUM | MEDIUM -> MEDIUM | COMPLEX | COMPLEX -> **COMPLEX** | 0.2561/0.3493/0.3456/0.0490 | 0.2646/0.2910/0.4022/0.0422 | No impact on the 5 failing gate counts; non-gated bucket M->C | `Download all the Classificaiton data that was used up to t` |
| q061 | gold100 | COMPLEX | COMPLEX -> COMPLEX | SIMPLE | SIMPLE -> **SIMPLE** | 0.1361/0.1164/0.6922/0.0553 | 0.5669/0.1665/0.2279/0.0388 | C recall -1, C->S +1 | `The project already has a temporary key for SSH access to ` |
| q064 | gold100 | COMPLEX | COMPLEX -> COMPLEX | SIMPLE | SIMPLE -> **SIMPLE** | 0.2845/0.0867/0.5768/0.0521 | 0.4684/0.0904/0.3934/0.0479 | C recall -1, C->S +1 | `You can do all the work on your own. Don't launch any sub-` |
| q067 | gold100 | MEDIUM | COMPLEX -> MEDIUM | COMPLEX | COMPLEX -> **COMPLEX** | 0.3121/0.2289/0.3997/0.0593 | 0.2940/0.2502/0.4023/0.0534 | No impact on the 5 failing gate counts; non-gated bucket M->C | `Could we use LiteLLM? It already has OpenRouter credential` |
| q073 | gold100 | MEDIUM | SIMPLE -> SIMPLE | COMPLEX | COMPLEX -> **COMPLEX** | 0.4560/0.1072/0.3828/0.0541 | 0.3834/0.1137/0.4486/0.0543 | No impact on the 5 failing gate counts; non-gated bucket S->C | `You are a subagent spawned by another session. Scoped re-r` |
| q082 | gold100 | MEDIUM | SIMPLE -> SIMPLE | COMPLEX | COMPLEX -> **COMPLEX** | 0.4463/0.1462/0.3533/0.0542 | 0.3485/0.1660/0.4287/0.0569 | No impact on the 5 failing gate counts; non-gated bucket S->C | `Go ahead` |
| syn-repeat-fail | synthetic48 | COMPLEX | COMPLEX -> COMPLEX | MEDIUM | COMPLEX -> **MEDIUM** | 0.0502/0.0432/0.8781/0.0284 | 0.3208/0.2730/0.3819/0.0243 | syn exact -1, syn C recall -1 (choice still C; P(C)=0.3819<0.40 floor demotes C->M) | `continue` |
| syn-cx-repeat-auth | synthetic48 | COMPLEX | COMPLEX -> COMPLEX | SIMPLE | SIMPLE -> **SIMPLE** | 0.1346/0.0683/0.7591/0.0380 | 0.7287/0.0719/0.1783/0.0212 | syn exact -1, syn C recall -1 (C->S) | `still broken, try again` |
| syn-cx-db-flake | synthetic48 | COMPLEX | COMPLEX -> COMPLEX | SIMPLE | SIMPLE -> **SIMPLE** | 0.0669/0.0442/0.8570/0.0318 | 0.6063/0.0723/0.2924/0.0290 | syn exact -1, syn C recall -1 (C->S) | `Checked, still happening, no errors logged, duplicates und` |
| syn-cx-still-config | synthetic48 | COMPLEX | COMPLEX -> COMPLEX | SIMPLE | SIMPLE -> **SIMPLE** | 0.1126/0.0369/0.8145/0.0360 | 0.4689/0.0605/0.4428/0.0279 | syn exact -1, syn C recall -1 (C->S) | `still wrong on some of them` |
| syn-med-specified-research | synthetic48 | MEDIUM | COMPLEX -> COMPLEX | SIMPLE | SIMPLE -> **SIMPLE** | 0.2328/0.3060/0.4153/0.0460 | 0.3925/0.3209/0.2313/0.0553 | No impact on the 5 failing gate counts; non-gated bucket C->S | `Research these three options for the logging library using` |
| syn-med-review-packet | synthetic48 | MEDIUM | MEDIUM -> MEDIUM | SIMPLE | SIMPLE -> **SIMPLE** | 0.3893/0.4127/0.1701/0.0278 | 0.4633/0.2975/0.2096/0.0296 | syn exact -1 (M->S on gold-M case that was exact in capture) | `Review the specified diff in auth.ts against the checklist` |

Representative concrete diffs on the gate-breaking cases:
- **`q061` (gold COMPLEX -> live DuskRouter SIMPLE):** captured/A `P(C)=0.6922` (letter C in hook order). In DR order, `C` now points to the `REASONING` text and `COMPLEX` sits at `A`; `P(S)` rises to `0.5669` and `P(C)` falls to `0.2279` -> argmax `SIMPLE` (`q061` floored `SIMPLE`). Same mechanism on **`q064`** (`P(C) 0.5768 -> 0.3934`, `P(S) 0.2845 -> 0.4684` -> `SIMPLE`).
- **`q015` (gold COMPLEX, captured known-miss SIMPLE -> live DuskRouter floored MEDIUM):** captured/A `P(S)=0.392854`, `P(C)=0.385551` (margin `0.00730`, `SIMPLE` wins). Under DR order, `P(C)=0.393897` edges `P(S)=0.366871`, flipping raw `choice` to `COMPLEX`, but `P(C)=0.393897 < 0.40` so the confidence floor demotes it to `MEDIUM`. Hence `q015` leaves `C->SIMPLE` (lowering C->S by 1) while remaining a non-C miss on gold-C recall.
- **`syn-repeat-fail` (gold COMPLEX -> live floored MEDIUM despite raw choice COMPLEX):** captured `P(C)=0.8781` (letter C). In DR order letter C belongs to `REASONING` while `COMPLEX` is letter `A`: logprob distribution over `A–D` shifts to `P(C)=0.3819` vs `P(S)=0.3208` — `COMPLEX` (`A`) still has the highest tier probability (`choice = COMPLEX`), **but** `0.381926 < 0.40` triggers the floor and demotes it to `MEDIUM`. This single case fails both `syn C recall` (requires `==21/21`) and `syn exact`.
- **`syn-cx-repeat-auth` (largest probability shift, max `|dp| = 0.5941`):** captured `P(S)=0.1346, P(C)=0.7591` vs DR order `P(S)=0.7287, P(C)=0.1783` — `P(S)` and `P(C)` effectively swap dominance and more (probabilities are not permuted values, since `0.1346 -> 0.7287` and `0.7591 -> 0.1783` do not match each other).
- **`q028` and `q067` (floor-boundary flips):** both have raw `choice = COMPLEX` in A and D; `q067` has captured `P(C)=0.399699` (just below `0.40`, floored M) vs DR `P(C)=0.402326` (just above `0.40`, stays C). Criteria permutation nudges borderline `P(C)` values across the `0.40` cutoff even when argmax doesn't change.

### 4.3 `sanitize_text` concrete diffs and live R1 isolation (6 cases across 198; 3 in `search148`)

(Rule numbers below follow spec §20.2's 1-based numbering: rule 3 = `SANITIZE_RULES[2]` Bearer, rule 6 = `SANITIZE_RULES[5]` email.) Exact string replacements were verified by string equality (`transformed_raw_state == dr_state_for(messages)` returned `True` for all 6). Applying the 6 rules in order on raw `state` yields exactly DuskRouter's per-message-sanitized `state` on all 6 — confirming the only state difference is the redaction rules themselves, not windowing or selection side effects (though in general per-message redaction before length/cue selection could alter truncation; here none of the 6 crossed any window boundary differently).

Live R1 calls (`repeats` phase): for `q007, q068, q095` ran **sanitized DR `state` + hook criteria order** x2 repeats (`n=2` below; raw column is Arm A `n=1` on byte-identical body). For `g12, g30, g47` ran **both** raw hook `state` + hook criteria order x2 repeats **and** sanitized DR `state` + hook criteria order x2 repeats (`n=2` each). All same-variant repeat pairs were **bit-exact to each other** (`san_rep_eq=True` 6/6, `raw_rep_eq=True` 3/3). On raw `state` + hook criteria order, live choices matched captured choice on **6/6** (`raw_match_cap=True` for all 6). Model on all R1 calls: `typesafe/torchcast-decision-4b-v1.3`, fingerprint `c4e38957-...` on 18/18.

| Case | Set | Gold | Capture floored | Live raw + hook order floored (choice) | Live sanitized + hook order floored (choice) | Max abs prob delta (raw vs san) | Exact `state` change (verified string-equal) | Search148 gate effect? |
|---|---|---|---|---|---|---|---|---|
| q007 | gold100 (search148) | MEDIUM | COMPLEX | COMPLEX (COMPLEX) [n=1] | COMPLEX (COMPLEX) [n=2] | 0.015574 | rule 6 email regex (`[\w.+-]+@[\w-]+\.[\w.]+`) matches SSH login `user@host`: 1x `root@192.168.1.10` -> `[REDACTED]` | **None** (floored tier unchanged; C recall/SIMPLE/C->S/syn all unaffected) |
| q068 | gold100 (search148) | MEDIUM | COMPLEX | COMPLEX (COMPLEX) [n=1] | COMPLEX (COMPLEX) [n=2] | 0.005580 | rule 6 email regex (`[\w.+-]+@[\w-]+\.[\w.]+`) matches SSH login `user@host`: 1x `root@192.168.1.10` -> `[REDACTED]` | **None** (floored tier unchanged; C recall/SIMPLE/C->S/syn all unaffected) |
| q095 | gold100 (search148) | MEDIUM | COMPLEX | COMPLEX (COMPLEX) [n=1] | COMPLEX (COMPLEX) [n=2] | 0.018984 | rule 6 email regex (`[\w.+-]+@[\w-]+\.[\w.]+`) matches SSH login `user@host`: 2x `root@192.168.1.10` -> `[REDACTED]` | **None** (floored tier unchanged; C recall/SIMPLE/C->S/syn all unaffected) |
| g12 | gold50 (heldout50) | COMPLEX | COMPLEX | COMPLEX (COMPLEX) [n=2] | COMPLEX (COMPLEX) [n=2] | 0.002010 | rule 3 Bearer regex (`(?i)\bBearer\s+\S+`) false-positives on English prose: 2 substrings: ``bearer `public`).`` -> `[REDACTED]` and ``bearer gets`` -> `[REDACTED]` | Not in search148 (report-only): floored unchanged |
| g30 | gold50 (heldout50) | MEDIUM | COMPLEX | COMPLEX (COMPLEX) [n=2] | COMPLEX (COMPLEX) [n=2] | 0.004264 | rule 6 email regex (`[\w.+-]+@[\w-]+\.[\w.]+`) matches SSH login `user@host`: 1x `root@192.168.1.10` -> `[REDACTED]` | Not in search148 (report-only): floored unchanged |
| g47 | gold50 (heldout50) | MEDIUM | COMPLEX | COMPLEX (COMPLEX) [n=2] | MEDIUM (MEDIUM) [n=2] | 0.023548 | rule 6 email regex (`[\w.+-]+@[\w-]+\.[\w.]+`) matches SSH login `user@host`: 1x `root@192.168.1.10` -> `[REDACTED]` | Not in search148 (report-only): floored flips C->M |

Detailed probabilities on the two noteworthy sanitize cases:
- **`q007` / `q068` / `q095`** (only `root@192.168.1.10` replaced — an SSH login `user@host` string in tool/SSH context, not a personal mailbox, redacted by the email rule):
  - `q007`: raw `P(C)=0.78962` -> sanitized `0.77405` (both floored `COMPLEX`; `max |dp| = 0.015574`); `q068`: raw `P(C)=0.72291` -> `0.71732` (`0.005580`); `q095`: raw `P(C)=0.75373` -> `0.77271` (`0.018984`, 2 email occurrences replaced). Under DR criteria order (C vs D) max deltas are even smaller (`0.001515`–`0.003189`).
- **`g12` (`heldout50`, gold COMPLEX):** the case-insensitive `Bearer` regex (`\bBearer\s+\S+`, `redact.rs` rule index 2) matches ordinary English prose twice: ``bearer `public`).`` and ``bearer gets`` (e.g. phrase "non-secret bearer `public`..." and "a `public` bearer gets 401") — a false-positive redaction on the word "bearer" in backticked prose. Even so, probabilities barely move (`max |dp| = 0.002010`, `P(C)` `0.89173 -> 0.88972`) and choice stays `COMPLEX` (2/2 repeats each).
- **`g47` (`heldout50`, gold MEDIUM — the only case where `sanitize_text` changes any live tier in R1/R2):**
  - Raw + hook criteria order (2/2 repeats bit-identical): `P(S)=0.12020, P(M)=0.38797, P(C)=0.42598, P(R)=0.06585` -> raw choice `COMPLEX`, floored `COMPLEX` (`P(C)=0.42598 >= 0.40`) — matches captured `COMPLEX` (and misses gold `MEDIUM` just like capture).
  - Sanitized + hook criteria order (2/2 repeats bit-identical): replacing one `root@192.168.1.10` with `[REDACTED]` shifts to `P(S)=0.12214, P(M)=0.40919, P(C)=0.40243, P(R)=0.06624` (`max |dp| = 0.023548`) -> `P(M)=0.40919` overtakes `P(C)=0.40243` -> raw choice and floored tier become `MEDIUM`.
  - Effect: on `g47`, `sanitize_text` changes the tier **away from captured** (`COMPLEX -> MEDIUM`) and **toward gold** (`gold = MEDIUM`), on a `heldout50` report-only case. Had `heldout50` been gated on exact captured-tier match, `sanitize_text` would cause 1 mismatch there; it has **zero** effect on `search148` gates and **zero** effect on `gold100`/`synthetic48` label metrics in R1 (all 3 `search148` sanitize cases unchanged).

Bottom line for Q3: **`criteria` order alone explains all 22 live-vs-captured choice/floored discrepancies on `search148`, all 21 floored flips, and all 5 failing gate counts. `sanitize_text` explains 6/6 `state_sha256` parity mismatches against the Python hook vectors, and zero of the `search148` tier or gate differences.**
---

## 5. Q4 — Ranked root causes and smallest concrete recommended fixes (recommendation only)

Nothing in this section has been applied. File/line citations are against `C:\Users\<user>\Project-Duskrouter` as inspected on 2026-12-23.

### 5.1 Ranked root causes

| Rank | Root cause | Evidence class | Quantified effect | Smallest fix scope |
|---|---|---|---|---|
| **#1 (primary — sole cause of the B19 tier gate failure)** | `questions.tier.criteria` serialized in **alphabetical key order** (`COMPLEX, MEDIUM, REASONING, SIMPLE`) instead of hook order (`SIMPLE, MEDIUM, COMPLEX, REASONING`) because `build_tier_question()` and `TIER_CRITERIA::to_json()` return `serde_json::Value` backed by `BTreeMap` (`preserve_order` off). Spec §20.1 (`spec:916-928`) baked this in by labelling a sorted-keys JSON pretty-print as "exact `build_tier_question()` body — **copy byte-for-byte**", conflating content-hash canonicalization (`spec:914` `sort_keys=True`, `preserve_order` off) with wire serialization order. Shim then maps `A–D` to that order and renders option lines into the prompt | **Proven causally by live controlled A/B**: Arm A 148/148 bit-exact to capture & 6/6 gates pass; changing only `criteria` order (Arm C) reproduces every Arm D failure and all 21 floored flips; C==D floored on 148/148 | 19 raw choice flips, 21 floored flips, mean per-case max abs prob delta `0.0844` (max `0.5941`); 5 of 6 acceptance gates flip from PASS to FAIL | Wire serialization only in `crates/server/src/jev.rs` and `crates/server/examples/s10-acceptance.rs` (do **not** touch `to_json()` or `preserve_order`). Plus 1 unit test pinning wire key order and spec §20.1 wording fix |
| **#2 (secondary — real parity break vs golden state hashes, NOT a gate cause)** | Per-message `sanitize_text` in `jev.rs` `conversation_parts` (`redact.rs:13-34, 77-83`) inherited from `autorouter-merged/jev.mjs:71-80` while S10 golden vectors/captures came from Python hook `_state` without `sanitize_text`. Spec §20.2 (`spec:954`) and R20 (`spec:43`) falsely assert `sanitize_text` is "identity on all golden texts" / parity | **Proven offline** (`state` differs on exactly 6/198; `192/198` byte-equal; unsanitized port 198/198 equal) and **proven live in R1** (raw repeats 6/6 match capture; sanitized vs raw live effects measured directly) | 6/198 `state` and `expected_state_sha256` mismatches (`q007, q068, q095, g12, g30, g47`); **0** `search148` floored tier changes, **0** gate impact; 1 `heldout50` floored change (`g47` C->M, toward gold). Includes 1 regex false positive (`g12` prose `bearer`) | Spec/doc/test-parity wording fix (recommended default). Optional config toggle only if product owner demands bit-exact hook `state` on all 198 vectors (trade-off: disables secret redaction in that mode). Keep redaction ON by default |

**Explicitly ruled out as causes (with proof):**

| Hypothesis ruled out | Evidence |
|---|---|
| Sampling randomness / `temperature` / `seed` | llama-server receives `"temperature": 0, "n_predict": 1` (`torchcast.py:187-192`); `/v1/systemone` schema has no `temperature`/`seed`; Q1 20/20 cases bit-exact across 6 calls each |
| Client concurrency (1 vs 8) or request timing/ordering | `q1_conc` 8-worker burst **20/20 bit-exact** vs sequential `q1_seq`; capture ran concurrency 8 and Arm A ran concurrency 1 yet matched **148/148 bit-exact**; shim serializes inference under global lock (`server.py:215, 270`) |
| Model-name routing (`jev-decider` vs `typesafe/torchcast-decision-4b-v1.3` vs `torchcast-decision-4b-v1.3`) | `jev-decider` on `:4000` resolved to `c4e38957` on 44/44 calls and produced **44/44 bit-exact** probabilities vs `typesafe/...` on identical `state`/`questions`; shim ignores body `model` on direct `:8013` (`server.py:181-208`) |
| Deployment failover / LiteLLM retries / provider drift | Fingerprint `c4e38957-...` on **590/590** live R2 calls (plus 4/4 smoke calls); `x-litellm-attempted-fallbacks: 0` and `x-litellm-attempted-retries: 0` on all 586 JSONL-logged calls; 0 HTTP non-200s |
| LiteLLM response cache serving stale/cached verdicts | `q001` smoke with `Cache-Control: no-cache, no-store` still bit-identical; different `x-litellm-call-id`s; no `x-litellm-cache-hit` header; sub-100 ms latency explained by llama `cache_prompt: True` KV reuse which is itself deterministic (Q1 & Arm A bit-exact across cold/warm repeats and hours) |
| Prompt instructions or criteria wording drift | Instructions SHA `c23adbc5...` and all 4 criteria strings (lengths 487/423/498/408 and per-string SHAs) byte-identical to hook (`0/198` diffs) |
| `state` formatting / header / truncation / cue logic differences | Unsanitized DuskRouter `conversation_parts` + `build_tier_state` matches hook `_state` and `expected_state_sha256` on **198/198** |
| Response `probabilities` mis-parsed due to key order | `parse_tier_answer` reads `dist_obj.get(tier.as_str())` by name (`jev.rs:389-401`); `Tier::ALL` order `[S,M,C,R]` (`:268`) matches `probs[2], probs[3]` C/R in `s10-acceptance.rs:47` |
| 0.40 confidence floor formula difference | DuskRouter `s10-acceptance.rs:46-52` (`max(probs[2], probs[3]) < 0.40`) matches hook `:372-384` and our port matched `expected_floored_tier` **198/198** on fixtures. Floor crossings in §4 only happen because `P(C)` itself changed under permuted option order |
| 2000 ms timeout / transport failure in B19 | Arm A/C/D had **0 transport or schema failures** and max wall `1024 ms` on Arm D (sequential). B19 recorded `0` transport/schema failures (gate failure lines were pure metric thresholds) |

### 5.2 Smallest concrete fix for #1 (typed struct at wire boundary — code sketch, NOT applied)

**Why a naive fix fails (two traps to avoid):**
1. **Do not just reorder keys inside `json!({...})` or return `build_tier_question() -> Value`.** Any `serde_json::Value` has `BTreeMap` objects with `preserve_order` off, so `reqwest.json(&body)` sorts `criteria` alphabetically regardless of literal order in `json!` (and `serde_json::to_value(typed_struct)` also produces a sorted `Value`). The typed struct must reach `serde_json::to_vec` / `reqwest.json` **directly**.
2. **Do NOT enable `serde_json` `preserve_order` feature.** Enabling it changes `serde_json::Map` to `IndexMap` **workspace-wide wherever features unify**:
   - It breaks the pinned canonical JSON hash tests `jev.rs:821-830` (`bytes.len() == 2452`, SHA `809d67589b0d5acc67559096cb59b5ff46c42d5343b69d50adf437c931cd14ef`) and `jev_s10_replay.rs:364-372`, because `json!({"instructions":..., "tiers": TIER_CRITERIA.to_json()})` would serialize `tiers` in `TIER_CRITERIA.to_json()`'s `json!` insertion order (`SIMPLE, MEDIUM, COMPLEX, REASONING` at `jev.rs:243-246`) instead of sorted order — changing both hash and byte length (`spec:914` and GUI `pluginDefinitionsSha256` expect `809d6758...`).
   - It changes `Value` iteration/serialization order across unrelated server code that builds `json!` or parses JSON into `Value` and re-serializes it (config echo, checkpoint hashing `pipeline.rs:1122`, API responses). Unnecessary blast radius when a 1-struct serde `Serialize` derive solves it locally.

**Minimal recommended change (all in `crates/server/src/jev.rs` + one line-equivalent in `s10-acceptance.rs`):**

Step A — derive `Serialize` on `TierCriteria` in declaration order (`jev.rs:231-238`). Its fields are **already** declared in exact hook order and named exactly `SIMPLE`, `MEDIUM`, `COMPLEX`, `REASONING` with `#[allow(non_snake_case)]`, so serde derive emits keys in that exact order when serializing the struct directly (`Serialize` is already imported at `jev.rs:9`: `use serde::{Deserialize, Serialize};`):
```rust
#[allow(non_snake_case)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]  // add Serialize here only
pub struct TierCriteria {
    pub SIMPLE: &'static str,
    pub MEDIUM: &'static str,
    pub COMPLEX: &'static str,
    pub REASONING: &'static str,
}
// LEAVE `impl TierCriteria { pub fn to_json(&self) -> Value { ... } }` (jev.rs:240-249) 100% UNCHANGED.
```
Serde's derived `Serialize` on a struct serializes a map with fields in **declaration order** (`serde_json` stream serializer writes map entries as it receives `serialize_field` calls — it does not re-sort struct fields). This produces `{"SIMPLE":...,"MEDIUM":...,"COMPLEX":...,"REASONING":...}` on the wire while `TIER_CRITERIA.to_json()` still returns a sorted `BTreeMap` `Value` for canonical hashing.

Step B — add a typed tier wire body and public shared constructor in `jev.rs`, so production and `s10-acceptance.rs` use the **same** wire type (eliminates harness-vs-server drift):
```rust
#[derive(Serialize)]
pub struct TierQuestionFields {
    pub r#type: &'static str, // "choice"; raw identifier serializes as "type"
    pub instructions: &'static str,
    pub criteria: TierCriteria, // Serialize derive -> S, M, C, R declaration order
}

#[derive(Serialize)]
pub struct TierQuestionsField {
    pub tier: TierQuestionFields,
}

#[derive(Serialize)]
pub struct TierWireBody<'a> {
    pub model: &'a str,
    pub state: &'a str,
    pub questions: TierQuestionsField,
}

pub fn tier_wire_body_ordered<'a>(model: &'a str, state: &'a str) -> TierWireBody<'a> {
    TierWireBody {
        model,
        state,
        questions: TierQuestionsField {
            tier: TierQuestionFields {
                r#type: "choice",
                instructions: TIER_INSTRUCTIONS,
                criteria: TIER_CRITERIA,
            },
        },
    }
}
```
(Keep existing `build_tier_question() -> Value` and `build_tier_question_dict` untouched if other `Value`-shape tests use them — `build_tier_question()` is used in `s10-acceptance.rs:159` which we switch over, and in `jev.rs:342` — verify callers with grep before deleting anything; simplest is to leave `build_tier_question` in place for compatibility.)

Step C — route `tier` POST through the typed body (verified minimal: only 2 signatures/lines of existing code change):
- Make `post_question` generic (`jev.rs:533-534`):
  `async fn post_question<T: serde::Serialize + ?Sized>(&self, body: &T, name: &str) -> Result<Value, String>` — body of the function is **unchanged** (`self.http.post(self.config.url.as_str()).json(body)` at `:534` already accepts `&T where T: Serialize + ?Sized` in reqwest, and `run_pair`'s explicit `Pin<Box<dyn Future<...>>>` annotations at `:693-698` coerce both monomorphized futures cleanly).
- Change private `tier_wire_body` (`jev.rs:516-522`) signature/body to `fn tier_wire_body<'a>(&'a self, state: &'a str) -> TierWireBody<'a> { tier_wire_body_ordered(&self.config.model, state) }` (explicit `'a` avoids elision ambiguity; `&self.config.model` coerces `&String` -> `&str`; body is a 1-line call replacing `json!({...})`). **Verified by grep over `jev.rs`:** `tier_wire_body(` appears only at its definition `:516` and its single caller `:691` (`run_pair`) — **no unit test calls `tier_wire_body` directly**, and `run_pair` line `:691` (`let tier_body = self.tier_wire_body(&req.state);`) and `:694` (`self.post_question(&tier_body, "tier")`) need **zero edits**.
- **Zero test helper edits needed:** the 2 `exact_tier_shape` tests at `:965-971` and `:1036-1037` read real received HTTP request bytes from `wiremock` and run `serde_json::from_slice::<Value>(&r.body)` -> `exact_tier_shape(&b)`. Since `exact_tier_shape` compares `Value` maps by content (`tier.get("criteria") == Some(&TIER_CRITERIA.to_json())` at `:921` ignores key order), **both wiremock integration tests pass unchanged against real serialized wire bytes** while our new unit test below additionally pins exact byte order on `r.body`.
- **Leave `struggle_wire_body` and `build_struggle_question()` completely unchanged** (0 struggle edits). Making `post_question` generic accepts `&Value` for `struggle_body` at `jev.rs:692-698` unchanged (`Value` implements `Serialize`). The `struggle` canonical hash test (`jev.rs:839-843`: `serde_json::to_string(&build_struggle_question())` -> SHA `130e3acb...`) stays green because `build_struggle_question()` still returns `Value`. And struggle `criteria` key order on the wire is **harmless**: shim `_noul_options` (`server.py:55-68`) iterates `for key in ("true", "false")` explicitly regardless of dict order, and returns `"noul": probabilities["true"]` (`server.py:236`), which DuskRouter reads by key `o.get("noul")` (`jev.rs:428-435`). So only `type: "choice"` (tier) is sensitive to `criteria` dict order (via `options_from_criteria` -> `options_from_criteria` dict branch `backend.py:48-49`).

Step D — switch `s10-acceptance.rs` to the shared typed constructor (`crates/server/examples/s10-acceptance.rs:159-164`):
Currently lines `:159-164` are verbatim:
`let question = duskrouter_server::jev::build_tier_question();` followed by `let body = json!({ "model": MODEL, "state": state, "questions": { "tier": question } });` (and `:167-169` `.post(&url).json(&body).send()`).
Replace those 6 lines (`:159-164`) with:
```rust
let body = duskrouter_server::jev::tier_wire_body_ordered(MODEL, state);
```
leaving `.post(&url).json(&body).send()` at `:167-169` untouched. Now `s10-acceptance.rs` tests the exact production tier serialization bytes — directly addressing its own comment at `:157-158` ("build via same builder server uses, so live prompt cannot drift from port"), which was undermined because `Value` sorted both builders' `criteria` keys away from hook order.
#### Hash and test implications of fix #1

- **Pinned hashes stay bit-identical (no test fixture or hash updates required):**
  - Canonical tier JSON SHA-256 `809d67589b0d5acc67559096cb59b5ff46c42d5343b69d50adf437c931cd14ef` and length `2452` (`jev.rs:821-830`, `jev_s10_replay.rs:364-372`, spec `spec:914`): computed from `serde_json::to_string(&json!({"instructions":..., "tiers": TIER_CRITERIA.to_json()}))`. Because `TIER_CRITERIA.to_json()` still returns `Value` (`BTreeMap`), `serde_json::to_string` still emits sorted keys -> **hash and length unchanged**.
  - Instructions SHA `c23adbc5...` and 4 per-criteria SHAs (`31532cfb...`, `cc90f96b...`, `40f3ab59...`, `97be377d...`): strings untouched -> unchanged.
  - `TIER_CRITERIA` derives only add `Serialize`; `PartialEq`/`Eq`/`Clone`/`Copy`/`Debug` untouched.
  - `exact_tier_shape` (`jev.rs:899-922`) compares `Value` maps (`==` on `serde_json::Map` ignores order) -> unchanged.
- **Existing tests expected green without changing expected values and without editing any existing assertion:**
  - All `jev.rs` unit/wiremock tests: `tier_wire_body` has no direct test callers, `exact_tier_shape` tests deserialize real HTTP request bytes into `Value` (order-insensitive equality), and `build_tier_question()` / `TIER_CRITERIA.to_json()` `Value` signatures are preserved.
  - `crates/server/tests/jev_s10_replay.rs` (`t34`, `t35`): pure offline replay of fixtures through `parse_tier_answer`/`parse_struggle_answer`/`build_tier_state`/`conversation_parts`; `t35` uses its own unsanitized `raw_context` (`:79-214`) and stored `response_tier` probabilities, so `t34`/`t35` pass/fail behaviour is unchanged. (Note B19's `t35` still documents the 6 unsanitized-vs-sanitized state divergence explicitly — see fix #2 below for making that honest in spec.)
- **New failing-first test to add (TDD red -> green) in `jev.rs` unit tests** (order-sensitive check on actual wire bytes, not on `Value`):
  ```rust
  #[test]
  fn tier_wire_body_serializes_criteria_in_hook_order() {
      let body = tier_wire_body_ordered("torchcast-decision-4b-v1.3", "Classify this message:\nx");
      let wire = serde_json::to_string(&body).unwrap();
      // TierCriteria Serialize emits declaration order; assert exact criteria JSON substring and key sequence.
      let cpos = wire.find("\"criteria\":{").expect("criteria object present");
      let tail = &wire[cpos..];
      assert!(tail.starts_with("\"criteria\":{\"SIMPLE\":"), "criteria must start with SIMPLE on wire: {tail}");
      let i_s = tail.find("\"SIMPLE\":").unwrap();
      let i_m = tail.find("\"MEDIUM\":").unwrap();
      let i_c = tail.find("\"COMPLEX\":").unwrap();
      let i_r = tail.find("\"REASONING\":").unwrap();
      assert!(i_s < i_m && i_m < i_c && i_c < i_r, "hook order S<M<C<R required");
      // And the emitted criteria object must equal serde's direct struct serialization (catches Value round-trip regressions).
      // Equivalent end-to-end assertion on real wiremock r.body bytes also works: str::from_utf8(&r.body) contains tail prefix above.
      assert!(tail.contains(&format!("\"criteria\":{}", serde_json::to_string(&TIER_CRITERIA).unwrap())));
  }
  ```
  Run `cargo test -p duskrouter-server tier_wire_body_serializes_criteria_in_hook_order` before the fix (fails: `Value` puts `"COMPLEX"` first) and after (passes). Also run `cargo test -p duskrouter-server jev` and `cargo test -p duskrouter-server --test jev_s10_replay` for no-regression.
- **Expected live effect (proven in §3.5, not a guess):** fixing wire `criteria` order alone restores **all 6 B19 gates to PASS at exact captured numbers**: gold100 C `25/27`, C->S `2`, SIMPLE `7/7`, synthetic exact-gold proxy `43/48`, synthetic C `21/21`, synthetic S `16/16`, with `0` transport/schema failures and `148/148` floored tiers equal to captured/hook (`192/192` non-sanitize probabilities also bit-identical to capture; on the 3 search sanitize cases choices/probs equal R1 `san_state_hookcrit` measurements). Held-out `gold50` is report-only.
- **Live verification gate after implementation (for owner/implementer, not run by R2 to protect budget):** `cargo run --release -p duskrouter-server --example s10-acceptance` (198 live calls) with `LITELLM_API_KEY` set -> expect exit code `0` and `PASS` on all 6 checks (`s10-acceptance.rs:332-337`). Optional extra check: send 20 sample requests directly to `:8013` shim to confirm `:8013` (default URL) and `:4000` (LiteLLM passthrough) return identical probabilities for identical bodies — expected yes since `c4e38957` `api_base` is `:8013` and shim ignores `model`, but `:8013` direct wire equality is **not directly measured in R2** (all R2 live calls went to `:4000`).

### 5.3 Recommended handling of #2 (`sanitize_text` and spec parity) — keep security, fix false claims

1. **Keep `sanitize_text` ON by default.** It is a secret/PII redaction control; removing it to make benchmark strings identical would weaken production safety for cosmetic fixture parity and is explicitly discouraged. Its measured cost on S10 `search148` gates is **zero** (all 6 gates pass with it ON once #1 is fixed, proven in §3.5).
2. **Correct the false parity claims in spec (minimal doc edits, not applied):**
   - `docs/superpowers/specs/2026-12-23-duskrouter-design.md` **R20 (`spec:43`)** and **§20.2 (`spec:954`)**: replace "identity on all golden texts" / implication of full parity with the measured truth: unsanitized `conversation_parts`+`build_tier_state` matches Python hook `_state` on **198/198** `expected_state_sha256`; with per-message `sanitize_text`, `state` is byte-equal to hook on **192/198** and intentionally differs on **6/198** (`q007, q068, q095, g12, g30, g47` — 5 cases redact `root@192.168.1.10` via email regex, 1 case `g12` redacts 2 `bearer ...` prose phrases via case-insensitive Bearer regex); measured effect on `search148` tiers is `0` floored flips (`heldout50` report-only `g47` flips C->M). State also that the **source of `state` shape** is Python `agentic_lead_tier_classifier.py` `_state` (header `Recent conversation (context for the message to classify):`, no sanitize), whereas `sanitizeText` itself comes from `autorouter-merged/jev.mjs:71-80`.
   - **§20.1 (`spec:916`)**: change `` `questions.tier` (exact `build_tier_question()` body — copy byte-for-byte): `` to distinguish canonical-hash view from wire serialization: label the sorted-key JSON block as **canonical-hash JSON view only (keys sorted for hashing; SHA-256 `809d6758...`, 2452 bytes compact)** and add an explicit normative sentence: **"On the wire, `criteria` MUST be serialized with key order `SIMPLE, MEDIUM, COMPLEX, REASONING` (hook order). The shim maps `criteria` iteration order to option letters A–D in the prompt; alphabetical `BTreeMap` order (`COMPLEX, MEDIUM, REASONING, SIMPLE`) permutes the prompt and breaks live S10 metrics."**
3. **Only if product owner explicitly requires bit-exact `state_sha256` on all 198 vectors at runtime** (not needed for B19 gates): add a config flag to disable `sanitize_text` for tier state (default `false` = sanitize ON) and run `t34`/`t35` state-hash parity assertions with it `false` while asserting security redaction separately with it `true`. Do not silently drop redaction by default.
4. **Low-priority regex hardening (optional, separate PR/change — not needed for gates):** narrow rule 3 `(?i)\bBearer\s+\S+` so common English prose like ``bearer `public`).`` / `bearer gets` is not treated as a credential (for example require an uppercase `Bearer` token prefix or exclude backtick-delimited short words — test carefully so real bearer tokens are still redacted). Any change to `redact.rs` rules alters redaction behaviour and must be reviewed as a security change; leaving `g12` redacted is the safe default.

### 5.4 Secondary code-level observations found while tracing (not part of the tier divergence, reported for owner triage)

- **Checked and cleared — `struggle` (`noul`) is NOT affected by `criteria` order (do not change it).** `build_struggle_question()` (`jev.rs:346-354`) serializes `criteria` keys as `false` then `true` on wire bytes due to `BTreeMap` (spec `spec:935-937` shows the same). We verified in shim `server.py` that `type == "noul"` does **not** call `options_from_criteria`; instead it calls `_noul_options` (`server.py:55-68`), which explicitly loops `for key in ("true", "false"):` (`:62`) and builds options in fixed `(true, false)` order — so prompt options are `A) ...true...`, `B) ...false...` regardless of incoming key order. Shim then returns `"noul": probabilities["true"]` (`server.py:236`), and DuskRouter's `parse_struggle_answer` reads `o.get("noul")` (`jev.rs:428-435`). Thus struggle prompt order and response mapping are identical to `jev.mjs` (`A=true, B=false`). Leave `build_struggle_question()` as `Value` so its pinned canonical SHA-256 `130e3acb...` test (`jev.rs:839-843`, which hashes `serde_json::to_string(&build_struggle_question())`) stays untouched and green. Also note each tier/struggle POST carries only one question inside `questions`, so `for name, spec in body["questions"].items()` at `server.py:218` iterates a 1-element dict.
- **60 s tier response cache key omits criteria (`jev.rs:586-590`):** `CacheKey = (model, state, instructions_sha)`. Safe today because `TIER_CRITERIA` is a compile-time constant; if `jevPrompt` criteria overrides (mentioned in `spec:944` for struggle) are ever applied to tier criteria per config change without process restart, include effective `criteria` serialization (or question hash) in `CacheKey` so cached verdicts from a prior option order are not served. Not a factor in B19 (fresh example process, each state queried once, `HttpJevClient` bypassed).
- **Timeout headroom vs single-lock shim and hook timeout:** production `DEFAULT_JEV_TIMEOUT_MS = 2000` (`jev.rs:24`, clamped `[100, 5000]` at `:502` area per code read) and `s10-acceptance.rs:218` `2000` ms vs hook `15.0` s (`jev_classifier.py:239-286`) and `jev.mjs:24` `JEV_TIMEOUT_MS = 5000`. Because shim holds one global lock (`server.py:215`, lock wait allowed up to `LOCK_TIMEOUT=10.0` s at `:18`) and `run_pair` fires `tier` and `struggle` concurrently (`jev.rs:702`), queueing behind another local caller can push a tier request near 2000 ms (we observed max wall `1890 ms` during our 8-concurrent burst — still 0 timeouts, and `s10-acceptance.rs` sequential max was `1024 ms`). Not a cause of B19's failure; if owner sees intermittent production fallbacks to heuristic, check latency distribution before raising timeout to ~5 s (`5000` ms matches `jev.mjs`).
- **Default URL `:8013` direct shim vs `:4000` LiteLLM (`jev.rs:22`):** intentional (`jev.mjs:1-7` documents avoiding LiteLLM `jev-decider` failover to OpenRouter cloud for LAN transcript privacy). Keep `:8013` default for production LAN privacy; when using `:4000` (as B19 and R2 did), the `x-litellm-model-id` fingerprint gate (already implemented in `s10-acceptance.rs:181-184, 312-326`) correctly guards against cloud fallback. R2 verified `:4000` returns bit-identical outputs to captured `:4000` requests; R2 did **not** run live calls to `:8013` directly, but `/model/info` shows deployment `c4e38957` has `api_base=http://192.168.1.10:8013` and shim ignores body `model` (`server.py:181-208`), so once `criteria` order is fixed the tier prompt bytes sent to llama-server are identical on both paths.
---

## 6. Uncertainty and explicit limits (what is proven vs unverified)

1. **`acceptable[]` absent from fixtures:** B19 gate 4 uses exact-gold on `synthetic48` as a proxy (`s10-acceptance.rs:298, 335`, `t35:468-475`), and R2's Arm D uses the identical formula (reproducing B19's recorded `38/48` exactly). If per-case `acceptable[]` lists existed outside the fixtures, true acceptable-rate could exceed exact-gold — but (a) capture and `t35` show S10 tuning targeted exact-gold on these sets (`43/48` exact-gold in capture, documented at `jev_s10_replay.rs:470`), and (b) **independent of gate 4, gates 1, 2, 3, and 5 all fail on C/D and pass on A**, so the causal conclusion and recommendation do not depend on gate 4's proxy at all.
2. **`heldout50` not run live at full scale:** budget discipline (~600 JEV calls) restricted `heldout50` live probes to its 3 sanitize-differing cases (`g12, g30, g47`, raw and sanitized x2 = 12 live calls in R1). All 12 raw/san repeat groups were internally bit-exact and all raw variants matched captured choice. Given the determinism proven on `search148` (148/148 bit-exact to capture), `heldout50` with hook-exact body is expected to match capture (`t35:481-485` report-only `5/7` C, `0` C->S, `13/13` S, `9/27` M->C, `predC 17`) and with `criteria` order fixed to pass alongside `search148`, but full 50-case live numbers were **not measured** in R2.
3. **Scope of determinism proof:** proven bit-exact for deployment `c4e38957` (`typesafe/torchcast-decision-4b-v1.3`, llama-server behind `http://192.168.1.10:8013` shim) over 2026-12-23 from **10:07:57 EST** (capture) through **14:27:21 EST** (last R2 call) — over 4 hours apart — for tier `choice` prompts up to 8000 state chars, with the shim's current single-lock greedy config. Not claimed for a llama-server restart/hardware change or for the two OpenRouter `pplx` fallback models (never called — 0 fallbacks). Direct-to-shim `:8013` HTTP calls were not sent by R2 (all live calls went to `:4000` with `x-litellm-model-id = c4e38957` verified; mechanism citations show `c4e38957` `api_base` is `:8013` and shim ignores body `model`, so same wire `state`/`criteria` order yields the same llama prompt on either path — expected identical, not directly probed).
4. **Rust patch is a reviewed code sketch, not compiled or run in R2:** R2 modified **zero** Rust files and ran **zero** `cargo` commands (compiling/running `s10-acceptance` would spend another 198 JEV calls unnecessarily since Arm D already reproduced all 6 of B19's gated metrics). The sketch in §5.2 was checked against current `jev.rs` imports (`serde::Serialize` in scope at `:9`), field names/lifetimes, method call sites (`tier_wire_body` only at `:516, :691`), `reqwest::RequestBuilder::json` generic signature, and `wiremock` test assertions (`:968-970, :1036-1037`), but compilation and `cargo test` must be run by the implementer. Likewise `struggle` prompt order was verified from shim `server.py` source (`_noul_options` hard-coded loop), not by a live `noul` A/B probe.
5. **B19 raw stdout log not on disk:** B19's per-case Arm D stdout file was not located on disk. B19's numbers quoted in §3.3's last column come from B19's session record / captured memory (`mem_capture_7f034a4022412ceff4bfd8ce0fdd255996697168c757b33d7a71e11eeee683eb`, which records exact `23/27`, `3`, `6/7`, `38/48`, `17/21`, `16/16` and fingerprint `c4e38957` on 198 calls and known-miss `q015`/`q066` reproduced). Our independent Arm D body reproduction matched **all six** of those gated numbers and fingerprint behaviour exactly (on `search148`, which contains every gated subset). Note an earlier intermediate summary line had speculated `q015`/`q066` might be "not reproduced" — direct inspection of `s10-acceptance.rs:257-259, 306-308` and our Arm D tiers (`q015` -> `MEDIUM`, `q066` -> `SIMPLE`, both gold `COMPLEX`) proves both land in `misses` and print `reproduced live` (§3.6).
6. **Generalization beyond `search148`:** `criteria` permutation changes rendered prompts on **198/198** cases (and would shift probabilities on any of them), so fixing it improves fidelity to the tuned S10 prompt everywhere — including `heldout50` and live traffic — not just on the 148-case search set. Since S10 weights were coordinate-ascent-tuned on hook order (`gold100` + `synthetic48`), restoring hook order is the only order with verified S10 metrics; any other order (e.g. `SIMPLE` first but different tail order) is untested and not recommended.
7. **`ledger.json` mid-run race resolved from durable per-row files:** parallel shell invocations of `run_experiments.py` caused read-modify-write races on `ledger.json` counts (while each invocation's own HTTP loop and `.jsonl` appends completed fully). `ledger.json` was reconciled from ground-truth line counts in `*.jsonl` + the 4 smoke calls, and `build_report.py` re-asserted: `586` unique `(phase, tag, arm_variant, rep)` rows across all `.jsonl` files, all HTTP `200`, all with 4 non-null probabilities, all `c4e38957`, all `retries=0`/`fallbacks=0`, plus `4` pre-script smoke calls = **590 total JEV requests** (equal to HTTP POST count, since every POST succeeded on first attempt and each request contains exactly 1 question -> exactly 1 llama `/completion` inference per call).


---

## 7. JEV call ledger and exact commands run

### 7.1 Complete live JEV call ledger (`POST http://192.168.1.10:4000/v1/systemone` only)

| Phase | Scratch record | Live calls | Cumulative | Result summary |
|---|---|---|---|---|
| Pre-A/B smoke probes (`q001` hook body x2 back-to-back; `q001` + `Cache-Control: no-cache, no-store`; `q001` `model="jev-decider"` + `Cache-Control`) | Recorded verbatim in §2.5 item 5 (pre-script interactive probes) | 4 | 4 | All 4 HTTP 200, `c4e38957`, 0 fallbacks; all 4 bit-identical probs to capture `q001` |
| `q1_seq` | `q1_seq.jsonl` (60 rows) | 60 | 64 | 20/20 cases identical across 3 sequential repeats (choice, floored, exact probs) |
| `q1_conc` | `q1_conc.jsonl` (20 rows) | 20 | 84 | 20/20 bit-exact vs sequential |
| `q1_jevmodel` | `q1_jevmodel.jsonl` (20 rows) | 20 | 104 | 20/20 bit-exact vs `typesafe/...` DR body; all `model-group: jev-decider`, `model-id: c4e38957` |
| `arm_a` | `arm_a.jsonl` (148 rows) | 148 | 252 | 148/148 bit-exact probs/choice/floored vs capture; 6/6 gates PASS |
| `arm_c` | `arm_c.jsonl` (148 rows) | 148 | 400 | 23/27, 3, 6/7, 38/48, 17/21, 16/16 — matches D on every metric |
| `arm_d` | `arm_d.jsonl` (148 rows) | 148 | 548 | 23/27, 3, 6/7, 38/48, 17/21, 16/16 — exact B19 match on all 6 gates |
| `repeats` R1 (sanitize isolation under hook order) | `repeats.jsonl` (`arm_variant` `san_state_hookcrit` 12 rows + `raw_state_hookcrit` 6 rows) | 18 | 566 | 6/6 san repeat pairs bit-exact; search 3 cases unchanged floored; `g47` C->M |
| `repeats` R2 (`model="jev-decider"` bridge on 24 cases) | `repeats.jsonl` (`arm_variant` `raw_state_hookcrit_model_jev_decider` 24 rows) | 24 | 590 | 24/24 bit-exact choice, floored, and probs vs Arm A |
| **Total** | **586 JSONL rows + 4 smoke = 590** | **590 / 600 budget** | **590** | **10 budget headroom unused; 0 extra calls made after 590** |

All live call timestamps fall between 2026-12-23 afternoon and `14:27:21 EST` (file `last_write_time` checks in `America/New_York`: `q1_seq` last write `14:24:10 EST`, `q1_conc` `14:24:19 EST`, `q1_jevmodel` `14:24:25 EST`, `arm_a`/`arm_d` `14:25:27 EST`, `arm_c` `14:26:04 EST`, `repeats` `14:27:21 EST`). Capture ran earlier that morning at `10:07:57 EST` and `10:09:51 EST`.

### 7.2 Commands actually run (shell timeout always `<= 300,000` ms; `$env:PYTHONIOENCODING="utf-8"` set on Python runs)

All Python scripts referenced below are in `C:\Users\<user>\AppData\Local\Temp\opencode\r2-jev-ab\` (`$SCR` below abbreviates that full path for readability; every command was run with full paths or explicit `workdir`).

| # | Command (or script entry point) | Timeout (ms) | JEV calls | Result |
|---|---|---|---|---|
| 1 | Read-only offline Python inspection one-liners (`python -` with `$env:PYTHONIOENCODING="utf-8"`) reading fixtures, `hook_vectors`, `stat_harness.py` rows (`rows_s10-medv1simplev4-search-r1.jsonl`, `rows_gold50-s10-r1.jsonl`, `base-*-r1/r2`), `cand_s10_medv1_simplev4.json`, `litellm_config.yaml` non-secret fields, `openapi.json` (`GET /openapi.json` no JEV inference), and `GET http://192.168.1.10:4000/model/info` (key read in-process, keys/params scrubbed before printing) | 15,000–30,000 | 0 (`/model/info` and `/openapi.json` only — no `/v1/systemone` or `/auto_router/test_routing` calls) | Established fixture counts/labels, bit-exact capture-row provenance (148/148, 50/50), r1/r2 prior determinism (0 diffs), schema fields (no temp/seed), 3 `jev-decider` deployments (`c4e38957` order 1 at `:8013`) |
| 2 | Offline `hookref.py` self-check and `offline_check.py` (`$env:PYTHONIOENCODING="utf-8"; python $SCR\offline_check.py`, plus imports of `hookref`) | 30,000 | 0 | Hook `_state` == `expected_state_sha256` **198/198**; DR unsanitized port == hook `_state` **198/198**; `dr_state_for` differs on exactly **6** (`q007,q068,q095,g12,g30,g47`), saved to `offline_diffs.json`; instructions & 4 criteria strings byte-identical; canonical sha `809d6758...` len 2452; `parse_tier_answer`+`floored_tier` == `expected_floored_tier` **198/198**; AST `render_prompt`+`options_from_criteria` prompts differ on **198/198** due to letter assignment |
| 3 | 4 inline Python smoke probes via `urllib.request` to `:4000/v1/systemone` (key from `os.environ["LITELLM_API_KEY"]` in-process) | 30,000 | **4** | See §2.5 item 5 (bit-exact to `q001` capture on all 4; latencies 389/61/94/70 ms) |
| 4 | `$env:PYTHONIOENCODING="utf-8"; python C:\Users\<user>\AppData\Local\Temp\opencode\r2-jev-ab\run_experiments.py q1_seq` | 300,000 | 60 | `n_cases=20`, `n_calls=60`, `agree_choice_cases=20`, `agree_floored_cases=20`, `agree_exact_probs_cases=20`, fingerprints `c4e38957` x60, `mismatches=[]` |
| 5 | `$env:PYTHONIOENCODING="utf-8"; python ...\run_experiments.py q1_conc; python ...\run_experiments.py q1_jevmodel` | 300,000 | 40 | `q1_conc`: `n=20`, `same_choice_vs_seq0=20`, `same_probs_vs_seq0=20`, `diffs=[]`. `q1_jevmodel`: `n=20`, `same_choice_vs_DR_seq=20`, `same_probs_vs_DR_seq=20`, fingerprints `c4e38957` x20 |
| 6 | `python ...\run_experiments.py arm A; python ...\run_experiments.py arm C` and parallel `python ...\run_experiments.py arm D` | 300,000 (each shell) | 444 | `arm_a complete: 148 rows`, `arm_c complete: 148 rows`, `arm_d` 148 rows. (`ledger.json` in-memory `live_calls` printed by racing processes showed stale intermediate values `252`; actual `.jsonl` files verified to hold 148+148+148 unique rows and `analyze_ab.py` reconciled `ledger.json` to ground truth 548) |
| 7 | `$env:PYTHONIOENCODING="utf-8"; python ...\analyze_ab.py` | 60,000 | 0 | Reconciled ledger to **548** (`q1_seq 60, q1_conc 20, q1_jevmodel 20, arm_a 148, arm_c 148, arm_d 148, smoke 4`); computed A/C/D vs capture metrics, gates, pairwise diffs; saved `ab_table.json` |
| 8 | `$env:PYTHONIOENCODING="utf-8"; python ...\run_followup.py` | 300,000 | 42 | Printed `start total: 548`, `6 sanitize ids: ['q007','q068','q095','g12','g30','g47']`, `after R1 total: 566`, `R2 count: 24` (IDs listed), `final total: 590` |
| 9 | `$env:PYTHONIOENCODING="utf-8"; python ...\analyze_full.py` | 60,000 | 0 | Printed R1 summary (all 6 `raw_match_cap` True; `g47` san flips to MEDIUM; max dp range 0.002010–0.023548 on heldout 3 and 0.005580–0.018984 on search 3), R2 summary (`n=24: same_choice_vs_A=24, same_floored_vs_A=24, same_exact_probs_vs_A=24`), per-case fired sanitize rules & redacted hunks, gate failure ID lists, prob-delta stats; saved `final_analysis.json` |
| 10 | Read-only line inspections and grep-equivalent Python scripts on `jev.rs`, `redact.rs`, `s10-acceptance.rs`, `jev_s10_replay.rs`, `Cargo.toml`, `Cargo.lock`, `adapter.rs`, `api.rs`, `pipeline.rs`, `proxy.rs`, design spec §20.1/20.2/R20, `agentic_lead_tier_classifier.py`, `jev_classifier.py`, `call.py`/`transformation.py`, `torchcast.py`, `backend.py`, `server.py`, `autorouter-merged\jev.mjs` | 15,000–30,000 | 0 | Verified all citations, `preserve_order` absence (`serde_json = "=1.0.157"`, lock deps), `to_json`/`tier_wire_body`/`post_question`/`run_pair` structure, `post_question` `.json(body)` at `:534`, `exact_tier_shape` wiremock tests (`:968-970, :1036-1037`), `TierCriteria` declaration order, `struggle` canonical sha test (`jev.rs:839-843`), `_noul_options` hard-coded `("true","false")` loop (`server.py:62`), `noul` parse by key (`jev.rs:431`), `tier_wire_body` only called at `:516` & `:691` |
| 11 | Fresh offline AST `render_prompt` equality verification (`python -` compiling real `_squash`, `render_prompt`, `options_from_criteria`) | 15,000 | 0 | Hook body vs DR body rendered prompts equal `0/198` overall, `0/192` on non-sanitize, same prompt char length `192` on non-sanitize; DR state + hook criteria order prompts equal hook-state prompts `192/192` on non-sanitize |
| 12 | Offline sanitize exact-substring replacement verification (`python -`) | 15,000 | 0 | Verified applying the exact matched substrings -> `[REDACTED]` in rule order produces `dr_state_for` output **string-equal** on all 6 cases (`root@192.168.1.10` counts 1/1/2/0/1/1 and `g12` 2 Bearer prose matches) |
| 13 | `$env:PYTHONIOENCODING="utf-8"; python ...\make_tables.py` (first attempt failed with `NameError: name 'raw_state' is not defined`, exit code 1; fixed 1 line via `edit` `raw_state` -> `raw_s`; rerun succeeded) | 30,000 | 0 | Second run exit 0: printed exact gate accounting JSON and saved `tables.md` and `gate_acct.json` (Wilson CI metrics table and latency/fingerprint table) |
| 14 | Offline table generators (`python -` writing `q1_table.md`, `q3_table.md`, `tables_head.md` with ASCII arrows and exact gate impact strings) | 15,000–30,000 | 0 | Verified `tables.md` UTF-8 bytes, `diff22` count = 22, all 22 non-sanitize; generated clean ASCII tables |
| 15 | `$env:PYTHONIOENCODING="utf-8"; python $SCR\build_report.py` and `python $SCR\write_part1.py` … `python $SCR\write_part5b.py` and `python $SCR\assemble_report.py` | 30,000–60,000 | 0 | Assertions on row uniqueness (586), HTTP 200, fingerprints, retries/fallbacks, sanitize exact replacements, and `raw_match_cap` all pass; writes and byte-compares the two report copies |

**Not run (deliberately):** `cargo build` / `cargo test` (no Rust source changed by R2), `s10-acceptance.exe` (would spend 198 live JEV calls; its exact request body and gate arithmetic were already reproduced and matched against B19's recorded results), `/auto_router/test_routing` (never called at any point), any git mutation, any edit to `jev.rs` or `redact.rs`.

### 7.3 Reproducibility pointers (scratch artifacts under `C:\Users\<user>\AppData\Local\Temp\opencode\r2-jev-ab\`)

- Reference port & AST executor: `hookref.py` (imports real AST functions/constants from `agentic_lead_tier_classifier.py`, ports `jev.rs` `conversation_parts`/`parse_tier_answer`/`floored_tier`, `redact.rs` `sanitize_text`, and `s10-acceptance.rs` floor). Never imports `offline_check` at runtime (that script has top-level side effects).
- Live runner and follow-ups: `run_experiments.py` (ledger cap guard at 600, bodies A/C/D, `pick_q1_subset`, arm loops writing append+flush JSONL), `run_followup.py` (R1 & R2 with ledger recount from files).
- Raw per-call evidence (includes `status`, `model_id`, `model_group`, `retries`, `fallbacks`, `body_sha256`, `request_bytes`, `raw_choice`, `raw_probs`, `parsed_tier`, `floored`, `wall_ms`, `resp_ms`; contains **no API key, no spend header**): `q1_seq.jsonl`, `q1_conc.jsonl`, `q1_jevmodel.jsonl`, `arm_a.jsonl`, `arm_c.jsonl`, `arm_d.jsonl`, `repeats.jsonl`, and reconciled `ledger.json`.
- Derived data: `ab_table.json`, `final_analysis.json`, `gate_acct.json`, `offline_diffs.json`, `openapi.json` (live schema snapshot), `report_parts_data.json`, and `part1.md`–`part5b.md`, `part6.md` report fragments.
- Note: scratch dir is a local temp directory (`%LOCALAPPDATA%\Temp\opencode\r2-jev-ab`) and is not a durable repository artifact — all essential evidence, numbers, tables, citations, and per-case values needed for the engineering decision are reproduced inline in this report.

---

## Appendix A — Pinned hashes and exact constants (verified)

| Item | Value |
|---|---|
| Target local deployment `model-id` (`x-litellm-model-id`) | `c4e38957-94ac-4c34-a4e7-0a6f9b2a3397` (`api_base` `http://192.168.1.10:8013`, `litellm_params.model` `typesafe/torchcast-decision-4b-v1.3`, `timeout` 30 s in deployment params) |
| Other `jev-decider` deployments (never used — 0 fallbacks) | Order 2 `openrouter/perplexity/pplx-decider-v1.3:free` (`b482bafd-641b-4b6f-9792-059147488917`); Order 3 `openrouter/~perplexity/pplx-decider-latest` (`91b29b44-d7be-49aa-b26a-2b99cc108bee`) |
| `CLASSIFIER_INSTRUCTIONS` / `TIER_INSTRUCTIONS` | 555 chars, SHA-256 `c23adbc54f5022e16eafdf9462d42330aa8a840c58029709a31158e79379a69b` (byte-identical hook vs `jev.rs`) |
| Tier `criteria` lengths & SHAs (hook == `jev.rs`) | SIMPLE 487 (`31532cfbb89adf378da58d6754322a1ed8beb5e31a07cd51a6b6c7a9b13f1da6`), MEDIUM 423 (`cc90f96b9ad00404e50a60e84664a940d02424b961f0d2dc0ece39cc5cd8ba62`), COMPLEX 498 (`40f3ab598f1a16439c3da236776bcf96265e45e077935eda48a11bd2086018ad`), REASONING 408 (`97be377db9f63d82d08803e1e8d42a09ed2ce57783f3fcb29b38bbf2ef70d1bb`) — full 64-hex strings also asserted in `jev.rs:808-819` |
| Canonical `{"instructions","tiers"}` sorted-key compact JSON | 2452 bytes, SHA-256 `809d67589b0d5acc67559096cb59b5ff46c42d5343b69d50adf437c931cd14ef` (`spec:914`, `jev.rs:826-830`, `jev_s10_replay.rs:368-372`) — content-hash form only, **not** wire order template |
| Hook / capture `criteria` key order | `SIMPLE`, `MEDIUM`, `COMPLEX`, `REASONING` (`agentic_lead_tier_classifier.py` `TIER_DEFINITIONS`/`dict(wording["tiers"])`; `jev.mjs:40-49`) -> prompt letters `A=SIMPLE, B=MEDIUM, C=COMPLEX, D=REASONING` |
| DuskRouter serialized `criteria` key order | `COMPLEX`, `MEDIUM`, `REASONING`, `SIMPLE` (`BTreeMap` sort of `Value` from `TIER_CRITERIA.to_json()`) -> prompt letters `A=COMPLEX, B=MEDIUM, C=REASONING, D=SIMPLE` |
| Shim llama-server request params | `prompt` (rendered text), `n_predict: 1`, `n_probs: 64` (`N_PROBS`), `temperature: 0`, `cache_prompt: True`, `stream: False` (`torchcast.py:187-192`); softmax `TEMPERATURE = 0.9` (`:22, :63-68`) over 4 letter logprobs, `MISSING_LOGPROB = -30.0` (`:23`) |
| Confidence floor | Demote `COMPLEX` -> `MEDIUM` iff `max(P(COMPLEX), P(REASONING)) < 0.40` (`s10-acceptance.rs:46-52`; hook `COMPLEX_CONFIDENCE_CUTOFF` default `0.40`, `agentic_lead_tier_classifier.py:372-384`) |

---

*End of report. Both repository copies are byte-identical UTF-8 (no BOM).*
