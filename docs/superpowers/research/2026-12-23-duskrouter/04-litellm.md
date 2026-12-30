# DR4: LiteLLM reliability machinery for DuskRouter

Date: 2026-12-23. Source: `BerriAI/litellm@fd0948a8e6` (main; `pyproject.toml` version `1.116.0`), docs.litellm.ai, GitHub issues, Datadog Security Labs. Local LiteLLM at `192.168.2.11:4000` reports `1.116.0.dev1` (`openapi.json`) and is healthy. No secrets read.

**Key fact:** LiteLLM's routing engine is now Rust (`litellm/rust/crates/router-core`); `Router` is a facade over `RustCore` (`router_core.py:51-55`). Shipped in `v1.116.0-rc.1` (2026-12-22); the installed proxy already runs it. Prior DR memory covers the auto-routing classifiers; this report extends with reliability, metadata, overhead, pitfalls, chaining.

## 1. What makes routing efficient and reliable

### Defaults (Rust core, `router-core/src/config.rs`, `settings.rs`, `retry.rs`, `health.rs`)

| Setting | Default | Source | Notes |
|---|---:|---|---|
| Setting | Default | Source |
|---|---:|---|
| `num_retries` | 2 | `config.rs:329`, `constants.py:208` |
| `max_fallbacks` | 5 | `config.rs:330`, `constants.py:117` |
| `allowed_fails` | 3 | `config.rs:331`, `constants.py:222` |
| `cooldown_time` | 5 s | `config.rs:322`, `constants.py:224` |
| Failure-ratio cooldown | >50% fails/min, ≥5 req; lone deployment 100% fails with ≥1000/min | `constants.py:215,280,283`, `health.rs:11-14` |
| Retry backoff | immediate if healthy alternative; else provider `retry-after` (≤60 s) + jitter; else exponential 0.5 s×2ⁿ capped at 8 s, jitter 0.75 | `constants.py:695-697`, `retry.rs` |
| Provider SDK retries | pinned to 0 by router (`num_retries` is the only knob) | docs routing.md |
| `enable_weighted_failover`, `enable_health_check_routing`, `enable_pre_call_checks` | false | `config.rs:304-312` |
| `deployment_affinity_ttl_seconds` | 3600 s | `router.py:114`, `router_rust/callbacks.py:160` |
| Prompt-cache pin TTL | 300 s; 3600 s for 1h cache breakpoint | `router_utils/prompt_caching_cache.py:39-40` |
| Request timeout | 6000 s (`litellm.request_timeout`) | `constants.py:773` |
| Background health check | every 300 s; stale after interval×2 | `constants.py:2222,2229` |

### Retry decisions (`router-core/src/retry.rs:1-230`)

- **Statuses retried:** 408, 409, 429, ≥500 (`should_retry_status`, `health.rs:82`).
- **Statuses cools:** 429, 401, 402, 404, 408 (4xx); any 5xx; connection error never cools (`health.rs:88`).
- **Retry policy:** Per-error-class overrides (`RetryPolicy`); `DefaultRetries` for unmatched; `should_retry` respects health and alternatives (`retry.rs:60-130`).
- **Backoff:** Immediate if other healthy deployment, else provider `retry-after` (≤60s) + jitter, else exponential `0.5 * 2^n` capped at 8s (`retry.rs:170-185`).
- **Context-window exceeded:** Only retried if no `context_window_fallbacks` chain and untried candidates remain (`retry.rs:55`).

### Cooldown rules (`router-core/src/health.rs:200-400`)

| Rule | Trigger | Cooldown |
|---|---|---|
| **Ratio (no policy)** | `>50% fail/min` with ≥5 requests, or 100% in lone deployment with ≥1000/min, or 429 when alternatives remain, or non-retryable status. | `cooldown_time` (default 5 s). |
| **Counter (policy set)** | `allowed_fails` counter reaches limit in `cooldown_time` window. | Configured cooldown. |
| **Status-based** | 401, 402, 404, 408 immediate cool (unless single deployment with 402 and no policy). | `cooldown_time`. |

A lone deployment (no fallback) with a policy entry for the error class never cools on ratio; it keeps using the last deployment that answers (`health.rs:280-310`, GitHub #60738).

### Load balancing strategies (`router_strategy/*`, `router-core/src/strategy.rs`)

| Strategy | Native Rust? | Mechanism | Default |
|---|---|---|---|
| **simple-shuffle** | Yes (`select.rs:1099`) | Random among healthy; weighted by `_router_weights[group]`, `weight`, `rpm`, `tpm`, else uniform (`select.rs:520`). | Yes. |
| **least-busy** | No (`RouterHost::select`) | Concurrency counter; TTL-based expiry (`least_busy.py`). | No. |
| **lowest-latency** | No | Response time, TTFT for streaming (`lowest_latency.py:287-350`). TTL 1h, buffer 0, list size 10. | No. |
| **usage-based / usage-based-v2** | No | RPM/TPM counters per minute (`lowest_tpm_rpm_v2.py:195`). | No. |
| **lowest-cost** | No | Cheapest per token (`lowest_cost.py:281`). | No. |
| **latency-based-routing** | No | TTFT with timeout penalty (1000 ms) (`lowest_latency.py:380`). | No. |

**Rust core picks only `simple-shuffle` and `Unset`** (`strategy.rs:12-15`); all others go through Python's `RouterHost::select`. The installed proxy on `192.168.2.11` uses `simple-shuffle` with `enable_pre_call_checks: true` and `cooldown_time: 5` (read from `litellm_config.yaml`, secrets filtered).

### Fallbacks (`router-core/src/fallback.rs`, `call/stream.rs`)

- **List-style:** keyed (`{"model_name": ["fallback1", {"model":"x","temperature":0}]}`) or bare (`"*": ["chain"]`).
- **Chain depth:** `max_fallbacks` (default 5).
- **Context-window fallbacks:** Separate chain for `ContextWindowExceededError`.
- **Content-policy fallbacks:** Separate chain for refusals.
- **Mid-stream fallback:** Stream failed before content delivered → core checks `_stream_can_fall_back` (`stream.rs:1-560`); a take-over resumes from the fallback level, carries attempted retries and excluded deployments.
- **Weighted failover:** `enable_weighted_failover` (default false) re-picks within group before cross-group fallback; simple-shuffle only (`config.rs:196`, `select.rs:520`).

### Deployment health and affinity

- **Background health checks:** `background_health_checks: true` in `general_settings`; interval 300 s (`constants.py:2222`); staleness multiplier 2 (`constants.py:2229`).
- **Session/key affinity:** `deployment_affinity_check.py` maps user-key hash or session-id to deployment for `deployment_affinity_ttl_seconds` (default 3600); reuses for implicit prompt caching (`deployment_affinity_check.py:1-13`).
- **Prompt-cache pinning:** `prompt_caching_cache.py:39` pins to deployment for 300 s (5 min), or 3600 s (1h) when `cache_control.ttl: "1h"`.
- **Responses API continuity:** `previous_response_id` routes to the deployment that generated the original response (`deployment_affinity_check.py:5-6`).

### Max parallel requests (`routing.md`, `router_rust/invoke/slots.py`)

Precedence: `max_parallel_requests` (deployment) → `rpm` → `int(tpm/1000*6)` → `default_max_parallel_requests`. Cap is per-process, not shared across workers. Full slots return immediate 429; no wait queue.

### Budgets

- **Budget limiter plugin:** `router_strategy/budget_limiter.py`; tracks `max_budget` and `budget_duration` per model_id; Redis-backed for cross-pod (`budget_limiter.py:107-127`).
- **Key spend:** `/key/info` returns `spend`, `max_budget`, `budget_limits`, `budget_limits_usage` (per window).

## 2. Model metadata and price map

**File:** `model_prices_and_context_window.json` (6.7 MB, 7723 models, 329 fields, 6287 with `source`, 4845 chat, 174 embedding, 1141 image_generation, 563 video_generation, 28 opencode providers; fetched 2026-12-23).

**License:** MIT (repo `LICENSE`), except `litellm/enterprise/` which has its own license (not present in main checkout). The price map itself is MIT, copyright 2023 Berri AI.

**Usability:**
- **Loader:** `litellm/litellm_core_utils/get_model_cost_map.py:82-100`. Fetches from `LITELLM_MODEL_COST_MAP_URL` (default `raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json`, `__init__.py:435-437`). Falls back to bundled backup if fetch fails or shrink guard fails.
- **Guards:** `MODEL_COST_MAP_MIN_MODEL_COUNT` (default from env, `get_model_cost_map.py:70`), `MODEL_COST_MAP_MAX_SHRINK_RATIO` (default 0.8, `get_model_cost_map.py:71`): rejects if fetched < minimum or < 80% of backup.
- **Cadence:** Commit history (GitHub API) shows frequent updates (at least 15 commits in last 30 days, newest 2026-12-23 12:30 UTC); mostly automated (devin-ai-integration bot).
- **Fields:** `litellm_provider`, `mode`, `input_cost_per_token`, `output_cost_per_token`, `max_input_tokens`, `max_output_tokens`, `supports_*`, `cache_read_input_token_cost`, `deprecation_date`, `successor_model`. 28 opencode providers (including `opencode_go/*`, `meta/muse-*`, `coralbricks/*`, `dashscope/*`).

**Verdict:** Usable as a data source for DuskRouter's catalog. Fetch periodically, bundle a fallback, reject on shrink.

## 3. Python proxy overhead and Rust status

**Docs claim:** Benchmarks (docs.litellm.ai/docs/benchmarks.md, blog/better-benchmarks.md) report LiteLLM Rust gateway at **0.9 ms p50 / 1.8 ms p99** added latency, 0.15 cores, 357 MiB peak memory (50 RPS test, Nov 2026). LiteLLM Python alone: **79.3 ms p50 / 1587.8 ms p99**, 2.92 cores, 9553 MiB. Bifrost: 1.2 ms / 4.2 ms / 2809 MiB. Portkey (no features): 2.1 ms / 5.3 ms / 609 MiB.

**High-throughput benchmark** (docs.litellm.ai/docs/benchmarks.md): 33 pods, 3000 RPS, 50–100K token prompts, 50% streaming. p50 30.6 ms, p99 91.6 ms, 100% HTTP 200, 13.5B TPM.

**Rust status:**
- **Router core:** Fully Rust (`litellm/rust/crates/router-core`, `litellm/router_core.py`, `litellm/router_rust/`). Simple-shuffle native; other strategies call Python host. Shipped in `v1.116.0-rc.1` (tag `60aa2ce0`, 2026-12-22).
- **Gateway (standalone):** `litellm/rust/crates/gateway/src/main.rs` (1011 lines). Rust Axum server with its own listener; in `LITELLM_RUST_FIRST=true` mode, takes public port, checks `admit` logic, runs requests it admits itself, forwards others to Python. Only `POST /v1/messages` (streaming and non-streaming) runs entirely in Rust; everything else (`/chat/completions`, `/responses`, embeddings, non-Claude, guardrails, MCP, response caching) forwards to Python automatically.
- **Config:** `LITELLM_RUST_FIRST=true` on standard image; `litellm/rust_bridge/configuration.py` defines `Rollout` (`PYTHON_ONLY`, `RUST_OPT_IN`, `RUST_OPT_OUT`, `RUST_REQUIRED`).
- **Response header:** `x-litellm-gateway: rust` or `python; reason=...` tells which mode served.

**Installed proxy:** reports `1.116.0.dev1`, so it is on the Rust core; local config uses simple-shuffle, pre-call checks on, 5 s cooldown. Whether `LITELLM_RUST_FIRST` is set was not read.

**Verdict:** Rust core is real, shipped, default on main. Standalone Rust gateway serves only `/v1/messages` fully. For DuskRouter: Python proxy overhead (79 ms p50) is the baseline; the Rust gateway (0.9 ms p50) is the target.

## 4. Pitfalls observed in LiteLLM

| Pitfall | Source | Symptom | Avoidance |
|---|---|---|---|
| **Cooldown removes last working deployment on 503** | GitHub #60738 (open, 2026-12-22, reported on 1.114.2, main `e4c41705`) | Group with 2 deployments, one down, other returns 503 when busy (>50% in minute) → router cools it too → "No deployments available" for `cooldown_time` (5 s), then repeats. | Set `allowed_fails` or `allowed_fails_policy` with per-class counts, or `disable_cooldowns: true` if you prefer retrying a busy deployment. |
| **Mid-stream fallback asymmetry** | GitHub #40404 (closed 2026-09-09), #38610 (closed 2026-08-28), #39462 (closed 2026-09-03) | Stream ends abnormally (cut, stalled, malformed) before content → fallback may not run; or 200 with `message_start` + SSE error; or partial usage lost. | LiteLLM fixed most of these by 1.116; Rust core has `_stream_can_fall_back` logic (`stream.rs`). DuskRouter should replicate: only fall back if no content delivered; carry retry budget and excluded deployments. |
| **Double retries multiply upstream calls** | `docs/routing.md` ("Where num_retries wins") | `num_retries: N` in deployment `litellm_params` with SDK `max_retries: N` → `(1+N)^2` upstream calls. | Router pins provider SDK to `max_retries: 0`; use only `num_retries`. Header/body/deployment/litellm_settings precedence: header > body > deployment > global. |
| **Affinity TTL not hot-reloaded** | `docs/routing.md` | `deployment_affinity_ttl_seconds` and `model_group_affinity_config` read at startup; restart required. | Plan for config restart; not a hot knob. |
| **Prompt cache pinning sticky** | `router_utils/prompt_caching_cache.py:39` | Pinned for 300 s (or 3600 s for 1h breakpoint); if deployment goes down, requests fail until TTL expires. | Use with cooldown awareness; a pinned deployment that cools leaves a gap. |
| **Supply-chain compromise (Oct 2026, Mar 2026)** | Datadog Security Labs (2026-10-21), Reddit r/LocalLLaMA (2026-03-25) | `litellm==1.107.0` (PyPI, Docker) published with credential stealer (`cook.pth`, `cook.py`, `sitecustomize.py`) and RAT backdoor. Earlier incident: 1.82.7, 1.82.8 (Mar 2026). Exfil to `www.litellm[.]dev/healthcheck`. | Pin versions, verify cosign signatures (Docker images on GHCR signed), rotate credentials after upgrade. DuskRouter: pin Rust binary versions and verify checksums. |

## 5. Port / simplify / skip for DuskRouter

Ranked by value (high → low):

| Feature | LiteLLM behavior | DuskRouter | Value | Effort |
|---|---|---|---|---|
| **Cooldown on 429** | Immediate 5 s, or counter with `allowed_fails` | Port exactly: immediate 5 s for 429, configurable counter. | **High**: prevents hammering a rate-limited deployment. | Low. |
| **Fallback chains (list-style)** | Keyed chains, `max_fallbacks` cap (default 5), context-window and content-policy chains. | Port: single JSON config, depth cap. | **High**: core reliability. | Medium. |
| **Retry with exponential backoff** | `num_retries` (default 2), immediate if other healthy, else exponential (0.5s base, 8s cap, 0.75 jitter). | Port: simple backoff. | **High**. | Low. |
| **Simple-shuffle with weight** | Random among healthy, weighted by weight/rpm/tpm or uniform. | Port: random pick, optional weight. | **High**: load balancing for multi-deployment. | Low. |
| **Max parallel requests** | Per-deployment concurrency cap, immediate 429 when full. | Port: semaphore per deployment. | **Medium**: protects upstream; DuskRouter may not need this initially. | Medium. |
| **Background health checks** | 300 s interval, staleness multiplier 2. | Skip initially: DuskRouter is single-user, no multi-tenant health tracking needed. | **Low**. | Medium. |
| **Session/key affinity** | TTL-based sticky routing for prompt caching. | Simplify: pin per OpenChamber session for 5 min. | **Medium**: helps cache reuse. | Medium. |
| **Prompt-cache pinning** | 300 s (5 min) or 3600 s (1h breakpoint). | Simplify: same as session affinity. | **Medium**. | Low (piggyback on affinity). |
| **Pre-call context-window check** | Drop deployment if prompt > max_input_tokens. | Port: simple check before routing. | **Medium**: avoids 400 errors. | Low. |
| **Budget limiter** | Per-model spend tracking, Redis for cross-pod. | Skip: single-user, no budgets needed. | **Low**. | Medium. |
| **Routing plugins (complexity, adaptive, routing)** | Classifier-based auto-routing. | **Already in DR memory**: complexity router, JEV classifier, adaptive bandit. Port that. | **High**: already planned. | Medium (classifier exists in Rust). |
| **Least-busy / latency-based / usage-based** | Python strategies via host. | Skip initially: simple-shuffle + weight sufficient for single-user. | **Low**. | High. |
| **Mid-stream fallback** | Resume stream from fallback level if no content delivered. | Port: detect SSE error before first content chunk, retry on fallback. | **High**: prevents broken streams. | Medium. |
| **Cost tracking** | Response cost headers, spend logs. | Skip: single-user, no billing. | **Low**. | Medium. |
| **Guardrails, MCP, response caching** | Full proxy features. | Skip: DuskRouter is a router, not a proxy. | **Low**. | High. |

**Ranked implementation plan:**
1. Cooldown (429 immediate, counter with allowed_fails).
2. Fallback chains (list-style, depth cap).
3. Retry with backoff.
4. Simple-shuffle with weight.
5. Session affinity (5 min pin).
6. Pre-call context-window check.
7. Mid-stream fallback (if no content delivered).
8. JEV classifier routing (from earlier DR research).

## 6. Chaining to LiteLLM upstream safely

DuskRouter chains to `192.168.2.11:4000` (LiteLLM) as an upstream. Safely:

### Endpoints

| Endpoint | Purpose | DuskRouter behavior |
|---|---|---|
| **`GET /v1/models`** | List accessible models. Query: `?healthy_only=true`, `?include_metadata=true`, `?return_wildcard_routes=true`. | Fetch once at startup, refresh periodically. Pass `healthy_only=true` to skip cooled deployments. |
| **`GET /model/info`** (or `/v1/model/info`) | Detailed model metadata: pricing, mode, `max_input_tokens`, `supports_*`. Query: `?litellm_model_id=<id>`, `?healthy_only=true`. | Use to enrich DuskRouter catalog; cache per model. |
| **`GET /key/info`** | Current key's limits, spend, budgets. Query: `?key=<sha256hash>`. Returns `tpm_limit`, `rpm_limit`, `max_budget`, `spend`, `models`, `blocked`. | Fetch once at startup to know what models are allowed. Pass key as hash, not raw token. |
| **`POST /v1/chat/completions`** | Route a request. | Forward with headers (below). |
| **`POST /v1/messages`** | Anthropic-native. | Forward if DuskRouter supports Claude routes. |

### Headers to forward

| Header | Purpose | DuskRouter behavior |
|---|---|---|
| **`Authorization: Bearer <litellm-key>`** | Authenticate to LiteLLM. | Use DuskRouter's stored key for `192.168.2.11`. |
| **`x-litellm-trace-id: <uuid>`** | Session affinity. Highest priority. | Generate once per OpenChamber session, forward. |
| **`x-litellm-session-id: <uuid>`** | Fallback if no trace-id. | Same as trace-id. |
| **`x-litellm-num-retries: <int>`** | Override retry count for this request. Highest precedence. | Optional: set to 0 if DuskRouter handles retries itself. |
| **`x-litellm-timeout: <float>`** | Request timeout in seconds. | Forward if DuskRouter has per-request timeout. |
| **`x-litellm-stream-timeout: <float>`** | Timeout for first chunk (streaming). | Forward if needed. |
| **`x-litellm-tags: <comma,list>`** | Tag requests for filtering. | Optional. |
| **`x-litellm-enable-message-redaction: true`** | Don't log message content. | Set if privacy needed. |
| **`x-litellm-customer-id: <string>`** | End-user ID. | Optional. |

### Avoiding double retries

- **LiteLLM router owns retries:** `num_retries` in `litellm_settings` or deployment `litellm_params`. Router pins provider SDK to `max_retries: 0` (`docs/routing.md`).
- **DuskRouter should not retry when forwarding:** If DuskRouter sees a 500/503 from LiteLLM, either trust LiteLLM's retry or forward with `x-litellm-num-retries: 0` to disable LiteLLM's retry and handle it at the DuskRouter level.
- **Simplest:** DuskRouter does zero retries; LiteLLM does all retries. If DuskRouter sees "No deployments available", that means LiteLLM's retries and fallbacks are exhausted.

### Response headers

`x-litellm-gateway: rust` or `python; reason=...`, `x-litellm-model-id`, `x-litellm-model-group`, `x-litellm-attempted-retries`, `x-litellm-attempted-fallbacks`, `x-litellm-response-cost`, `x-litellm-overhead-duration-ms`. Log these for debugging.

---

## Validation

| Check | Result |
|---|---|
| Memory search | 2 relevant memories reused (mem_1795407362018_1bmok5y0h fallback ladder; mem_capture_7370860b74c680d8336bb189d53d431ec697e812755f13f9fb54456367f83429 auto-routing feature map). |
| Clone `BerriAI/litellm@fd0948a8e6` | 18469 files; router sources read directly (Rust core, strategy, affinity, cost map, proxy endpoints). |
| Price map | Fetched live: 7723 models, 6.7 MB, 329 fields, MIT. |
| Releases | `v1.116.0-rc.1` (tag `60aa2ce0`, 2026-12-22) contains Rust router; installed proxy is `1.116.0.dev1`, healthy. |
| GitHub issues | #60738 open (cooldown bug); #40404/#38610/#39462 closed (mid-stream). |
| Live probe | `/health/readiness` 200; `openapi.json` version 1.116.0.dev1. |
| Local config | `litellm_config.yaml`: simple-shuffle, pre-call checks on, cooldown 5 s, retries 2, timeout 300 s. |

## Uncertainty

- **Rust gateway mode on 192.168.2.11:** unknown whether `LITELLM_RUST_FIRST=true` (standalone Rust) or Python+Rust core; env not read. The `x-litellm-gateway` response header would tell; not probed with a key.
- **OpenChamber session → `x-litellm-session-id` mapping:** not researched here.
- **Effective fallback depth on the live proxy:** config may override the default 5.

**Status:** Research complete.
