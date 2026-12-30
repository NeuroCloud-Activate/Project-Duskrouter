# 10b: Reliability logic in the live LiteLLM deployment

Checked 2026-12-23, read-only. `L/` = `C:\Users\<user>\OneDrive\Documents\LocalAI\deploy\litellm\`; `cfg` = `L/litellm_config.yaml`.

## Bottom line
- LiteLLM has **no active loop or stall detector**. Its stall escalation is configured but off.
- Live protection is ordered deployments, retries, timeouts, fallback chains, a short cooldown and classifier fail-safes.
- Loop handling is client-side: stall-continue (live), loop-guard (disabled), step-watch (alert only).
- Live version is `1.116.0.dev1` on the moving `main-latest` image. `L/README.md` still says 1.109.0.

## Live router settings (read from the API)

| Setting | Value |
|---|---|
| Strategy | simple-shuffle |
| Retries / timeout | 2 / 300 s |
| Cooldown | 5 s |
| `allowed_fails` | 3 (library default) |
| Stream timeout, retry policy, allowed-fails policy | unset |
| Fallback groups | 19, identical to `L/fallbacks/*.json` |

Agentic-Lead tier rows: timeout 300 or 600 s, retries 0 (local Qwen) to 4, no cooldown override.

## LiteLLM mechanisms (all live; all doable in an HTTP proxy)

| Mechanism | Trigger, numbers, action | Guard or reason | Where |
|---|---|---|---|
| Cooldown eligibility | 429, 401, 402, 404, 408 and non-4xx errors count | Other 4xx never cool | live `cooldown_handlers.py:394` |
| Cooldown decision | Multi-deployment group: any 429, or >50% failures over ≥5 requests/min. Any group: non-retryable status, or 100% failures over ≥1000. Skip 5 s | Sole deployment exempt from 429 and 50% rules. Was 360 s, never applied (cfg:11) | `cooldown_handlers.py:639-653` |
| Ordered deployments | Lowest `order` first; ties load-balanced. Retries ≥ orders − 1, minimum 2 | Tier choice is random, so failover must live here | `L/README.md:128-135` |
| Retries | 2 global; local gate rows 0 | A full local gate's 429 falls straight through (2026-12-15) | cfg:16; README:344-348 |
| Retry wait | None if another healthy deployment; else Retry-After or 0.5-8 s backoff | Read from 1.109.0 source only | live `constants.py:695-697` |
| Timeouts | Agentic rows 300-600 s; dictation 5-8 s; STT 8/10 s | A stalled or queued dictation call falls back at once | README:336-354; `docs\maintenance\dictation-cohere-cutover-20261207.md:181-195` |
| Fallback chains | Group fails, next group. Agentic-Lead: two DeepSeek rows, then GLM | Private-Lead deliberately has none (README:199-200) | `L/fallbacks/`; `L/ensure_fallbacks.py:86-106` |
| Classifier fail-safe | 15 s; error, timeout or empty ask: MEDIUM. Weak COMPLEX (<0.40): MEDIUM | Never fails the request | `L/hooks/agentic_lead_tier_classifier.py:81-127,318-403` |
| Retry-aware context | "still", "again", "failed" in asks ≤300 chars, or any ask ≤100: 8000 chars of prior context | Short follow-ups stay understandable | same, :86-106,261-269 |
| Classifier retries | Vendor patch 0 → 4, confirmed live | Reapplied at container start | `L/hooks/apply_vendor_patches.py:23-26` |
| Child session guard | Task's own session header beats the parent's | Stops sibling subagents sharing tier pins; never raises | `L/hooks/child_session_guard_hook.py:57-80,156-169` |
| Compression guardrail | Compressor unreachable: pass through | Fail-open | cfg:247-254 |

Duration note: `benchmarks\litellm-db-migration\tests\test_free_tier_cooldowns.py:1-6` records that a provider's Retry-After sets the cooldown and a per-row `cooldown_time` would override it.

## Stall and loop logic

| Mechanism | Trigger and action | Guards and evidence | Status; proxy fit |
|---|---|---|---|
| **LiteLLM stall escalation** | Newest tool call repeats ≥3 in the last 20, or it errored and ≥3 errors: one tier up | Anchored on newest call, so recovered tasks stop escalating | **Off** (cfg:151-159, 222-230). Fits a proxy fully |
| **stall-continue** (OpenCode plugin) | Turn ends; `jev-decider` judges (10 s timeout). Score ≥0.35, or ≥0.1 for a dangling promise, 0.32 for leading "-ing": send "continue". Failed run: one retry after 2 s (30 s if rate-limited) | Max 3 nudges per 6 min. Skips streaming, errors, questions, done reports, running children; re-checks before sending. 85.3% precision/recall, 192 turns. Incident: Dec 10, 8:43 AM EST stall | **Live**. Proxy can judge, cannot start a client turn |
| **loop-guard** | Busy child, ≥10 read-only tool steps and ≥8 min without an edit, checked every 2 min: abort session | Fires once until an edit; shell commands count as read-only | **Disabled**; reason not found. Proxy can count, not abort |
| **step-watch** | Step unfinished >10 min (120 if waiting on a person): toast | Never kills | **Live**. Easy for in-flight requests |

Sources, under `C:\Users\<user>\`:
- `.config\opencode\plugins\stall-continue\stall-continue-core.mjs`: thresholds :20-91, retry :94-117, guards :521-570, incident :441-443
- `.config\opencode\plugins-disabled\loop-guard\loop-guard-core.mjs:4-6`
- `.local\bin\step-watch.py:29-34`

Turning escalation on needs more than the flag. The live code rejects it together with `classification_mode: user_turn` (`complexity_router/config.py:2455-2457`) or with custom `tier_definitions` (`config.py:2244-2262`; Agentic-Lead has them, cfg:109). A 2026-11-20 study (`benchmarks\classification-baseline\stall-thresholds-20261120\summary.md`) suggests threshold 4, window 6 (tool calls), from estimates only; logs hold no message bodies.

## Gaps LiteLLM leaves
- No separate first-byte or idle-gap limit is configured.
- No per-session cap on repeated requests was found.
- Image updates can change router behaviour without any config change.

## What DuskRouter should port, ranked
1. Ordered candidates, bounded retries, then cross-group fallback; zero retries on capacity-gated local backends.
2. Error-class cooldown: honor Retry-After, default 5 s, never cool on request errors (400 etc.), protect a sole candidate.
3. Per-route-class timeouts. Add first-byte and idle-gap timers (new, my recommendation).
4. Fail-safe classification: hard timeout, default MEDIUM.
5. Task-first session identity, needed before any per-session state.
6. Tool-loop detector, **log-only first** (4 of 6), escalation later. Watch tier churn: 55 of 459 sessions changed tier mid-session in the study week.
7. In-flight age alert.
8. Fail-open optional steps; request rewrites safe to repeat on retry (`L/hooks/dictation/dictation_prompt_hook.py:1043`).

Leave out: nudging and session abort (client jobs); context-window escalation (off since 2026-11-12, cfg:157-158).

## Not verified
- Which cooldown branch runs is inferred from code and settings, not observed.
- Retry-wait rule was not located in the live version.
- Whether stream timeout bounds first byte or idle gap.
- Dictation and STT timeouts come from repo docs, not live rows.
- Live hook files were matched to the repo by size only.
- Other client failover (OpenCode model-selector, OpenChamber limit-failover) is outside this slice.
