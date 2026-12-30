# DR10c: Stalls, fallbacks and loops upstream

2026-12-23. Read from source, nothing executed. `BerriAI/litellm@5ff6c7d5`, `decolua/9router@e6214d74`, `erkamyaman/rust-anything@4a1bacbe`. LL = `litellm/`, 9R = `open-sse/`. Basics: 04, 03b.

## Bottom line
- Neither project has a general "stream is stuck" detector. Both rely on read/idle timeouts.
- After content reaches the client, neither switches models by default. LiteLLM has an opt-in continuation.
- Loop protection is thin: LiteLLM catches identical consecutive chunks; none was found in 9router (grep).
- A 9router mid-stream stall penalises nobody. LiteLLM counts it on its main path. **DuskRouter should count stalls toward cooldown.**

## Stalls and timeouts

"Proxy?" = can DuskRouter implement it.

| Mechanism | Trigger, default | Action | Proxy? | DuskRouter |
|---|---|---|---|---|
| LL `stream_timeout` (`LL router_rust/invoke/shaping.py:432`) | Unset. Becomes the socket read timeout (per read, per #55954) | Timeout, then retry/fallback if nothing was sent | Yes | **Port** as idle timer |
| LL fallback timeout: `COMPLETION_HTTP_FALLBACK_SECONDS` = 600 (`LL constants.py:776`, `litellm_core_utils/completion_timeout.py:53`) | No timeout configured. 04's 6000 s applies only if set explicitly (router override not traced) | Timeout | Yes | Skip; too long |
| LL `stream_ttft_timeout` (`shaping.py:468`, `invoke/streaming.py:456`) | Unset. No model output in N s | Retry/fallback. Deployment-set expiry counts toward cooldown; caller-set does not | Yes | **Port**; best single guard |
| LL `LITELLM_MAX_STREAMING_DURATION_SECONDS` (`constants.py:240`) | `None`. Wall clock, checked only when the next chunk is requested | Timeout | Yes | Port as real timer, off by default |
| LL `is_stream_stall` (`router_utils/cooldown_handlers.py:961`) | Mid-stream timeout other than deployment TTFT | No cooldown, but **only** for failed fallback hops whose normal failure logging is blocked (`router_rust/surface/health.py:352-447`); the main report path counts it | n/a | Skip the exemption |
| LL `ANTHROPIC_MESSAGES_STREAM_CLIENT_STALL_TIMEOUT_SECONDS` = 600 (`constants.py:850`) | The *client* stops reading | Bounds the relay | Yes | Port as bounded channel plus send timeout |
| 9R `STREAM_STALL_TIMEOUT_MS` = 360 s (`9R config/runtimeConfig.js:68`; Qoder 120 s) | No raw upstream bytes; armed at pipe start, so covers first byte too | Abort, send error frame. No retry, fallback or cooldown | Yes | **Port** raw-byte timer, add cooldown |
| 9R `FETCH_CONNECT_TIMEOUT_MS` = 60 s (`:82`) | No response headers | Treated as 502, so retried | Yes | Port, without stacked retries |
| 9R `STREAM_FIRST_CHUNK_TIMEOUT_MS` = 200 s (`:74`) | Only Antigravity and Kiro use it | 504/502 or repair | Yes | Port idea generically |
| 9R `EMPTY_PEEK_DEADLINE_MS` = 45 s (`:79`, `9R services/emptyFailover.js`) | Combo stream with no text or tool call (reasoning does not count) | Ends empty: next model. Deadline: commit (fail-open) | Yes | **Port** "hold until first content" |

Notes:
- Raw-byte timers are reset by keepalive pings. 9R chose raw bytes to avoid false stalls while reasoning output is silent (`9R utils/streamHandler.js:200`). Pair with a first-content deadline.
- 07 captured that OpenCode records a session as succeeded after a mid-stream error frame. An error frame alone may not make the client retry.

## Loops and session limits

| Mechanism | Trigger, default | Action | Proxy? | DuskRouter |
|---|---|---|---|---|
| `REPEATED_STREAMING_CHUNK_LIMIT` = 100 (`LL constants.py:688`; `litellm_core_utils/streaming_handler.py:1105`) | 100 identical consecutive `delta.content` chunks, each longer than 2 characters | `InternalServerError`, "model is repeating the same chunk" | Yes | **Port**; cheap. Misses A-B-A-B, tool arguments, reasoning, short tokens |
| `max_iterations_limiter` (`LL proxy/hooks/`) | Off unless set on agent or key. Counts calls per `session_id`; `LITELLM_MAX_ITERATIONS_TTL` = 3600 | 429 | Yes, OpenCode sends session IDs (07) | Port a high per-session cap using `x-opencode-session-id` |
| `max_budget_per_session_limiter` | Off; agent spend; TTL 3600 | 429 | Yes | Skip until cost tracking exists |
| `stall_escalation_enabled` = False; `_window` = 6; `_repeat_threshold` = 3 (`LL router_strategy/complexity_router/config.py:1501-1535`, `stall_detector.py`) | Newest tool call repeats 3× in last 6, or it errored and 3 errored | One tier up, stateless | Yes. Error flags exist only in Anthropic format | DuskRouter has similar `struggle` rules (02a). Port the **anchor on newest call**, so recovered loops stop escalating, if absent |
| `LOOP_REPEAT_THRESHOLD` = 3, `STAGNATION_JACCARD_NEAR_DUP` = 0.50 (`adaptive_router/`) | Repeated call or near-duplicate reply | Bandit feedback signal | Yes | Skip |

429 is a poor loop brake: OpenCode retries it (07: about 84 s, up to 10 attempts), and each retry counts again. Proposal: 400 with `x-should-retry: false`; 07 saw it honoured only for one-shot calls.

## Retry, fallback, cooldown

| Mechanism | Trigger, default | Action | DuskRouter (all proxy-implementable) |
|---|---|---|---|
| LL retries: `DEFAULT_MAX_RETRIES` = 2, `ROUTER_MAX_FALLBACKS` = 5 | Retry on 408, 409, 429, ≥500 | Immediate if another healthy deployment; else `retry-after` ≤60 s or 0.5·2ⁿ capped 8 s, plus up to 0.75 s jitter (`LL rust/crates/router-core/src/retry.rs`) | **Port**, one retry budget |
| LL cooldown: `DEFAULT_COOLDOWN_TIME_SECONDS` = 5, `DEFAULT_ALLOWED_FAILS` = 3 | Default is ratio: >50% failures with ≥5 requests, 429 with alternatives, non-retryable status. Counter applies only if `allowed_fails` is set. Connection errors never cool | Remove deployment | Port; never cool the last target for load errors |
| LL mid-stream fallback (`router-core/src/call/stream.rs`) | Failure before content; stream held while takeover possible | Retry/fallback | **Port** |
| LL `enable_mid_stream_fallback_continuation` = False (`router.py:122`) | Break after plain text | Prefill partial reply on fallback model | Skip; provider-specific |
| 9R `DEFAULT_RETRY_CONFIG` (`runtimeConfig.js:155`) | 429: 0; 502: 3×3 s; 503: 3×2 s; 504: 2×3 s | Same account | Skip: connect timeouts can stack to about 4 minutes (4×60 s + waits, derived) |
| 9R cooldowns (`9R config/errorConfig.js`) | Rate limit: 2 s doubling, cap 5 min. 401-404: 2 min. Unmatched: 30 s. Reported reset: cap 30 min (some exempt) | Lock account+model | **Port** the text-then-status table |
| 9R request-scoped 4xx (`services/accountFallback.js`) | Other 4xx | Next combo model, no cooldown | **Port** |

## Known misfires

| Issue (state today) | What goes wrong | Guard |
|---|---|---|
| LL #60738 (open) | Cooldown removes last working deployment on 503 overload | Last-target rule |
| LL #60981 (open) | Expired cooldown readmits full traffic to a dead target | One probe first |
| LL #60105 (open) | Stream fallback forgets tried targets, ping-pongs | Carry an excluded set |
| LL #49711 (open) | SSE keepalive commits 200; client never learns of failure | No bytes before commit, or typed error event |
| LL #60550 (open) | Every stream chunk kept in memory | Keep counters only |
| LL #6549 (closed, not planned) | Repetition guard fired on normal OpenAI/Azure output | Keep threshold high, configurable |
| LL #19428 (closed) | Repetition error did not stop vLLM generating | Drop upstream connection; test it |
| LL #40404 (closed) | Cut or stalled stream never tried fallback | Regression test |
| LL #43190 (open) | Iteration/budget caps shared across agents in one trace | Key on own session ID, not affinity (subagents share it) |
| LL #34732 (open) | Concurrent calls bypass session budget | Reserve before sending |
| 9R #1692 (open), #1557 (open) | Old 30 s stall/20 s connect values killed healthy streams; code is now 360/60 s with env overrides | Per-provider timeouts |
| 9R #5936 (open) | Stalls in long Opus agent sessions | Root cause unknown |
| 9R #5968, #5914 (open) | Cooldowns too short for daily limits; or stay after quota resets | Honour reset times; manual clear |
| 9R #3463 (open) | Empty 200 counted success | Peek exists now; issue looks stale (inference) |

## rust-anything parity

Its HTTP capture cannot check streaming: "TLS, upgrades and streaming are outside this workflow" (`docs/whole-apps.md`). Use function-level record/replay; whether it records these modules unaided is untested.

| Worth recording | From |
|---|---|
| `checkFallbackError`, `getQuotaCooldown` | 9R, JS |
| `inspectSSELine`, `scanSSEBuffer`, `isNoRetryFinish` | 9R, JS |
| `detect_stalled_task` | LL, Python |
| `raise_on_model_repetition` (stateful; needs a wrapper) | LL, Python |

LiteLLM's `ratio_cools`, `should_retry_status` and backoff are already Rust: copy with MIT notice. Test timers, hold-until-content and client disconnect with a mock SSE upstream and paused clock.

## Proposed DuskRouter minimum (values are proposals, not measured)

| Order | Item | Start value |
|---|---|---|
| 1 | First-content deadline; fail over before commit | 200 s, per provider |
| 2 | Byte idle timeout; error, drop upstream, cool down | 180 s, per provider (08's 60-120 s is tight for reasoning) |
| 3 | One retry/fallback budget with excluded set | 2 retries, 5 fallbacks |
| 4 | Repetition guard | 100 chunks |
| 5 | Session call cap | Off or very high |

## Unverified
- No runtime tests. Whether the live proxy (1.116.0.dev1 per 04) matches this commit.
- Repetition guard on native `/v1/messages` passthrough: only caller is the chat stream wrapper.
- OpenCode's reaction to a dropped stream or a 400 cap.
- 9R dashboard overrides and most provider-specific executors.
