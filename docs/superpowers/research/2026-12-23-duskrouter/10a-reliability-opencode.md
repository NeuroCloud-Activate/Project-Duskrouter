# DR10a: Stall, fallback and loop logic on this PC

Read 2026-12-23. Source-read only; nothing executed. **Proxy:** Y = from requests/responses/streams alone, P = partial or heuristic, N = client-only.

Path keys: `SC` = `~/.config/opencode/plugins/stall-continue/stall-continue-core.mjs`; `AM` = `…/plugins-local/autorouter-merged/index.ts`; `RS` = `<DAR>/autorouter-dev-disabled/rust/core/src/`; `MSR` = `<DAR>/.opencode/plugins/model-selection-router/`; `OC` = `%TEMP%/opencode/dr-capture/src/packages/` (OpenCode 2.6.6 source); `<DAR>` = the `Dynamic-Auto-Router` worktree.

**Status.** `AM` is loaded (`opencode.jsonc:497`); its `index.ts`, `jev.mjs` and 0.8.0 addon hash-match `autorouter-dev-disabled`. stall-continue is live (log written today 11:34 AM EST). loop-guard is disabled. No activity log or state file for `MSR` was found, and it is not in the global plugin list: treat as dormant.

## 1. Fallback and cooldown (autorouter)

| Mechanism | Trigger / constants | Action and guards | Where; state | Proxy |
|---|---|---|---|---|
| Fallback classifier | `provider.no-route`; HTTP 429, 401, 403, 408, ≥500; substring of type+message in `Error parsing chunk`, `APIConnectionError`, `Invalid function argument delta`, `rate limit`, `overloaded`. Live config adds `deprecated` | Permits failover; otherwise session untouched. Non-empty custom list replaces defaults | `RS/selector.rs:19-25,79-104`; live | **Y** (no-route = own unknown-model/connect error) |
| Next candidate | After failed ref in route order | Skip cooled; if all later ones are cooled take LAST; no wrap (failing last entry yields none). Share groups also skip inactive/exhausted and wrap within group. Route ≤7 | `selector.rs:127-189`; live | **Y** |
| Cooldown | **240,000 ms** per failed model | Set before switching; weighted re-pick on entering a group; undo served count if switch fails | `AM:1879-1959`; `RS/machine.rs:877-903`; live | **Y** |
| Failure dedupe | **10,000 ms** per session after a switch | Stops retry and failed events walking twice | `selector.rs:15,551-560`; `AM:2012-2013`; live | **Y** |
| Subagent failover | Child retry hook / `execution.failed` | Retry: switch model, `delay:0`. Failed: switch, resume | `AM:1983-2027,2532-2537`; live | **P**: retry inside one request; resume N |
| Primary-session walk | Retry or failed turn on router-managed model | Cool, same-tier recovery | `AM:2458-2492`; `machine.rs:844-875,1117-1130`; live code, **inert in `mode: shadow`** (current) | **Y** |
| Quota skip | Fresh (**240,000 ms**) snapshot `exhausted`/`rate_limited` or remaining ≤0 | Skip; stale = unknown, never exhausted | `RS/allowance.rs:12,256-268`; live | **Y** with own polling |

## 2. Struggle and loop detection

| Mechanism | Trigger / constants | Action and guards | Where; state | Proxy |
|---|---|---|---|---|
| Struggle escalation | Same `tool:input` **≥3**; failed tools **≥3**; **≥2** failed edit/write/patch; or JEV `noul` **≥0.35** with ≥1 failure | One tier up, `escalationCap` 1; counters reset per user turn; no downgrade while cache warm | `RS/struggle.rs:10-18`; `machine.rs:604-617,746-842`; `decide.rs:216-242`; live code, **no switching in shadow** | **Y**: count tool calls/results in body |
| Tool failure | `failed/isError`, `status:error`, nonzero exit, metadata "fail" | Feeds counters | `machine.rs:695-733`; live | **P**: exit codes only as result text (DR7 §3) |
| JEV judge | **5,000 ms**, state ≤8,000 chars | Failure never blocks prompt | `jev.mjs:24-25`; live | **Y** |
| Keyword override | "escalate (to) reasoning", `escalate_reasoning` | Forces top tier | `decide.rs:92-102`; live | **Y** |
| loop-guard | **≥10** consecutive non-edit tool calls AND **≥8 min** since last edit; check every 120 s; pruned at 60 min | Aborts child; one shot until next edit. Guard: busy only. No repeat matching; punishes research agents | `plugins-disabled/loop-guard/loop-guard-core.mjs:4-6,44-50`; **dead** | **P** detect; abort N |
| lean-ctx loop detection | normal 2 / reduced 4 / blocked 0 (off), 300 s window, search group 10 | Throttles its own tool calls only | `lean-ctx config`; live, behaviour not source-read | **N** |

## 3. Stall handling (stall-continue, live)

**Gate** (`SC:521-570`): last message is assistant, complete, normal finish, no error; not after a done `courier_send`; does not end `?`; no closer phrase in last 260 chars ("want me to", "let me know", "not checked"…); AND one of: forward-promise words in last 240 chars, trailing `:`/dash, tool-free ≤400 chars, gerund opener in last 3 sentences.

**Judge** (`SC:979-1006`): last 2,000 chars, 10 s timeout. Nudge if `noul` ≥ **0.35**; **0.1** after trailing colon/dash; **0.32** for tool-free gerund last sentence. Authors report 85.3% precision/recall on 192 turns (`SC:12-21`), not re-verified.

**Action**: send `continue`. Guards: **3 per session per 6 min**, once per message, 500 ms settle re-read, re-check before send, real user text re-arms, one active plugin copy.

**Failed run** (`SC:103-116,1082-1140`): one delayed `continue`, 2 s (30 s rate limit); never for invalid request, content filter or abort; dropped if session moved on.

Last 4,000 log lines: 2,017 judge-no, 1,099 child-reported, 467 asks-user, 270 no-promise, 80 nudged.

**Proxy: P.** It can run the same gate and judge on a finished stream. It cannot start a turn; its only lever is holding the response and re-calling upstream (extra latency, breaks streaming, can double-nudge with the plugin). Leave client-side.

## 4. OpenCode 2.6.6 built-ins

| Mechanism | Constants | Where (`OC`) | Proxy |
|---|---|---|---|
| Session retry | 2→10 s jittered, 10 retries; `retry-after` ≤15 min; timeouts ≤3; DNS/unreachable up to 1 h, ≤30 s gaps; never certificate errors | `core/src/model-retry.ts:12-99` | **Y** to trigger/suppress |
| Retry veto | `x-should-retry: false` on status ≥400 | `ai/src/schema/errors.ts:39-56` | **Y** |
| Request deadlines | headers 300 s (600 s gemini/deepseek families), stream chunk 900 s; this config sets `timeout` 300 s (litellm-gateway, autorouter) or 600 s (inkling, Ninfer-Live) | `core/src/provider.ts:85-116` | **Y** (finish sooner) |
| Truncated output | `finish: length` auto-continues; third in a row fails | `core/src/session/runner/llm.ts:486-515` | **Y** |
| Empty reply | `stop` with nothing visible: two continuations, then fail | `llm.ts:517-536`; `step.ts:434` | **Y** |
| Cut stream | Missing `finish_reason` (when required) or EOF = retryable incomplete-stream, even after output; skipped if tools already ran | `ai/src/protocols/openai-chat.ts:1418-1425`; `step.ts:352,415` | **Y** |
| Context overflow | Compacts and retries if no output yet | `step.ts:270-282` | **Y**: keep error recognisable |
| Step cap | Only if agent `steps` set; none found here | `llm.ts:356` | N |
| Restart resume | ≤10 attempts per turn | `session/execution/restart.ts:70` | N |

No `doom_loop` runtime guard found in 2.6.6: the name appears only in a legacy permission key and terminal-UI code. Do not rely on OpenCode to stop loops.

Correction to DR7 §5: the retry veto applies to session retries, not just one-shot calls (source-read, not live-tested).

## 5. Old model router (dormant, ideas only)

| Mechanism | Constants | Where | Proxy |
|---|---|---|---|
| Inactivity watchdog | tick 60 s; warn 5 and 10 min; stalled 15 min; never cancels | `MSR/index.ts:1482-1501`; `router-policy.json:23-26` | **P**: sees stream silence only |
| Health cooldown | success slower than 2.5×EWMA, stall or timeout; 3 such within 1 h and ≥5 samples → 600 s | `MSR/coordination.mjs:1896-1955`; policy `:17-20` | **Y** |
| Free-quota hold | 240 s after failure; daily-quota text → until reset, else 24 h; all free models of provider failed → skip provider | `MSR/index.ts:356,4059-4100`; policy `:7-8` | **Y** |

Courier's only stall flag is an unread wake after two 30 s waits (`opencode-courier/dist/tree/wake.js:5,80-95`): client-only.

## Port to DuskRouter, ranked

1. **Classifier + route walk + 240 s cooldown**, failing over inside the same request before any byte is forwarded. Cooldown must be shared and persisted (the child-failover map is in memory).
2. **Stream guards** (new work using OpenCode's thresholds): first-byte and inter-chunk deadlines well under 300/900 s; treat empty `stop` and EOF without finish as failures. After output is sent, do not switch; end the stream so OpenCode retries, and cool the model.
3. **Retry contract**: `x-should-retry: false` when the whole route is exhausted; `retry-after` when waiting will help. Expect one more request anyway: stall-continue retries a failed run once.
4. **Quota awareness**: exhausted-skip with freshness rule, plus daily-quota text → hold until reset.
5. **Struggle escalation** from request history: repeat/fail/edit counts, cap 1, cache-warm no-downgrade. Recompute only since the last real user message; recognise synthetic `continue`/length/empty prompts so they do not reset counters.
6. **Latency health cooldown** (2.5×EWMA, 3 strikes, 5 samples).
7. **Skip**: stall nudging, loop-guard aborts, watchdog warnings. Keep stall-continue in OpenCode.

Unverified: live behaviour of items 2, 3 and 5; `MSR` dormancy (inferred); that the 0.8.0 addon was built from the current Rust source (not rebuilt).
