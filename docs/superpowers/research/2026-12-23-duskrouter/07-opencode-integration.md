# DR7 — OpenCode → custom provider contract (DuskRouter)

Target: OpenChamber 2.11.2 embedding OpenCode **2.6.6** (`/api/info` → `{"version":"2.6.6"}`), served as
`OpenCode.exe … resources/opencode-server/serve.mjs serve --hostname 127.0.0.1 --port …`.
Sources: source-read = `anomalyco/opencode` tag **v2.6.6** (tarball); captured = live probe below; documented = opencode.ai/docs (current V2, mostly newer than 2.6.6); unverified = labelled.

Live probe: throwaway OpenCode 2.6.6 server on 127.0.0.1:8917 with isolated `XDG_*`/`OPENCODE_*` dirs under
`%TEMP%\opencode\dr-capture\work`, dummy key, plus a scripted fake provider on 127.0.0.1:8911. Real traffic:
17 chat-completions, 3 responses, 2 anthropic messages, 1 discovery, 2 compaction runs. Both processes stopped.

## 1. Config syntax and package choice

| Item | v2.6.6 shape | Note |
|---|---|---|
| Declare provider | `providers: { "<id>": { name, env, package, settings.baseURL, settings.apiKey, compatibility, headers, body, models, discovery } }` | captured: accepted, no config diagnostics |
| Rejected fields | unknown keys on provider fail closed ("skipped malformed recognized value"); `permissions` rules use `resource` (singular) | captured |
| Model ref | `providerID/modelID`, variant `providerID/modelID#variant` (`Model.Ref.parse`) | source-read |
| Packages | `@opencode/ai/providers/openai-compatible` → `POST {baseURL}/chat/completions`; `…/openai-compatible/responses` → `/responses`; `@opencode/ai/providers/anthropic-compatible` → `/messages` (`x-api-key` or bearer) | source-read + captured paths |
| Auth | `settings.apiKey` sent as `Authorization: Bearer <key>` for OpenAI-compatible; `x-api-key` (or bearer) for anthropic-compatible | captured |
| v1 differences | `npm`/`api`/`options.setCacheKey` → v2 `package`, `settings.baseURL`, `compatibility.supportsPromptCacheKey`; v1 `options.thinking/temperature` split into `settings`+`body`; `cost.cache_read/cache_write` → `cost.cache.{read,write}`; `tool_call` → `capabilities.tools` | source-read (`v1/config/migrate.ts`) |

**Package pick for a router proxy:** OpenAI chat-completions (`openai-compatible`) — widest fake-server surface
(`prompt_cache_key`, `cache_control`, `stream_options.include_usage`, `reasoning_content`, `reasoning_effort`,
`max_completion_tokens`) and the only one where every identifier below is present. Responses is the runner-up
(encrypted reasoning carry, `store:false`); anthropic needs `cache_control` breakpoints and signature round-trips.

## 2. Identifying session, parent, agent, purpose, cache key

Headers on **every** request to a custom provider (captured; `x-opencode-session`, `x-opencode-session-id`,
`x-session-affinity`, `x-session-id`, `x-opencode-project`, `x-opencode-client` present 11/11 model calls, plus
`Authorization`, `User-Agent`, and a `traceparent`/`b3` trace pair on each):

| Header | Value | Stable? |
|---|---|---|
| `x-opencode-session-id` | own session ID (`ses_…`) | per session |
| `x-session-affinity`, `x-session-id`, `x-opencode-session` | `parentID ?? fork.sessionID ?? session.id` | **subagents share the parent's** |
| `x-opencode-parent-session-id` / `x-parent-session-id` | parent ID, only when the session has a parent | per child |
| `x-opencode-project` | project hash | per project |
| `x-opencode-client` | `openchamber` (app name) | constant |
| `User-Agent` | `opencode/latest/2.6.6/openchamber` | version |
| `Authorization: Bearer <key>` | provider key | — |

Body-level cache key: `prompt_cache_key` = same affinity value (`ses_…`), sent because
`compatibility.supportsPromptCacheKey: true`; clamped to 64 chars (source-read `protocols/shared.ts`).
`cache_control` markers are Anthropic/Mistral-only.

**Answer to DR6's question:** custom providers *do* receive `x-opencode-session` (captured verbatim). The proxy does
not need to synthesize an ID. But it is the **affinity** value, so a child session and its parent share one value;
the child is distinguishable only via `x-opencode-session-id` (+ `x-opencode-parent-session-id`). Per-conversation
stickiness for a subagent chain = affinity; per-session routing = `x-opencode-session-id`.

**Purpose (title / main / compaction / subagent) is not a header.** It is inferable from the body:

| Purpose | Body signature (captured) |
|---|---|
| title | no `tools`, 2 messages, `system` = "You name conversations…", user text wrapped in `<message>…</message>` + "Reply with only the title." |
| main step | `tools` present (12), `max_completion_tokens` set, `stream_options.include_usage` |
| tool-loop step | last message `role:"tool"` / `function_call_output`; same affinity |
| new user turn | last message `role:"user"` with new text after an assistant reply; message count grows by 1 user |
| compaction | `system`/last user carries the summary template ("## Objective … ## Next Move", "Do not continue task or call tools", "Return only structured summary") |
| post-compaction | messages contain `<conversation-checkpoint>` … `<summary>` … `<recent-context>` (captured at n=8/n=10) |

`kind` (`primary|compaction|generate|title`) exists internally (`SessionModelRequest.prepare`) and in the plugin
`model.request` hook, but is **not** put on the wire — the proxy must infer it (above).

## 3. Detecting tool failures, loop steps, compaction

- **Tool result failures**: OpenAI Chat encodes errors as a `tool` message whose content is the JSON/`String` of
  `tool.state.error` (`protocols/shared.ts#toolResultText`, `resultType: "error"`). Anthropic uses
  `content[].type:"tool_result"` with `is_error:true`. So a failed tool is visible in the body without any plugin.
- **Non-zero exit codes are not errors**: `shell` returns `completed` with output text; the model sees the text.
  A router reading only status fields sees nothing — it must parse tool-result text (`exit code`, stack traces,
  `Error:`) to escalate. Source-read `runner/to-llm-message.ts`.
- **Loop vs new turn**: same affinity + growing message list + trailing tool result = loop step. Only `x-opencode-session-id`
  changes distinguish a child session.
- **Compaction alone**: detectable by the template markers above. Compaction also fires `POST /api/session/:id/compact`
  (captured 200) and runs as a separate model call with no tools (`tools` absent at n=8).

## 4. Model metadata per virtual model

| Field | Where | Effect |
|---|---|---|
| `limit.{context,input,output}` | `models.<id>.limit` | context window drives compaction ceiling (`calculateCeiling`, `RESERVE_SHARE=0.15`, `RESERVE_MIN=16000`, `UNKNOWN_WINDOW=200000` when unknown) |
| `cost.{input,output,cache.{read,write}}` | `models.<id>.cost` | OpenCode computes displayed cost when the endpoint doesn't report `cost` |
| `capabilities.{tools,temperature,input,output,reasoning,freeform}` | `models.<id>.capabilities` | `reasoning:{supported:true,effort:[…]}` generates variants |
| `compatibility.{reasoningField,maxTokensField,requireFinishReason,supportsPromptCacheKey,streamUsage,cacheFormat,…}` | provider or model | wire quirks |
| `variants[]` | model | `settings`, `headers`, `body`; **cannot** change cache |
| `type`, `disabled`, `family`, `modelID` | model | picker |

**Discovery** (documented + partial capture): `discovery:{format:"openai"}` reads `{baseURL path}/models`
(captured `GET /disc/v1/models`). In 2.6.6 the probe's `/api/provider` and `/api/model` returned `data: []` —
discovered models did not appear in this build's list endpoint; treat discovery as documented-but-unverified on 2.6.6.
Formats: `openai` (IDs only), `openrouter` (limits/modalities/prices), `litellm` (`/v1/model/info`). Unknown models
keep tools on, text-only.

## 5. 429 / 5xx / stream behavior

| Case | Observed | Source |
|---|---|---|
| 429 + `retry-after: 1` | retried; session `outcome:"failed"` after ~21s total | captured |
| 5xx | retryable `AIError.Provider{internal}` | source-read `provider-error.ts` |
| unreachable (ENOTFOUND/EAI_AGAIN/ENETUNREACH/EHOSTUNREACH/ENETDOWN) | own schedule, up to 1h, 30s gaps | source-read `model-retry.ts` |
| timeout | max 3 retries; timeouts elsewhere capped | source-read |
| general retry | exponential 2s→10s cap, max 10 attempts, jittered, ~84–101s total | source-read |
| certificate failure | never retried | source-read |
| mid-stream error frame | `partial answer` then error; session still recorded `outcome:"succeeded"` with cost | captured |
| `x-should-retry: false` on 4xx | honored for one-shot calls | source-read |

Proxy implication: returning `429` + `retry-after` costs the caller up to ~84s of retries before surfacing failure.
Prefer a fast `400` with a distinct code if the route should fall over immediately, or keep 429 and accept the wait.

## 6. OpenChamber UI / web / iOS

OpenChamber 2.11.2 renders usage from the OpenCode server's own data (`GET /api/experimental/session/stats`,
`session.*` events), not from provider responses: its bundle only matches `@opencode/schema`'s `token-usage`/
`model-compatibility`. `UsageStatsView` derives `cacheRead/(input+cacheWrite+cacheRead)` (cache-hit ratio),
`output+reasoning`, per-model rows keyed `providerID/modelID/variant`, plus an `unattributed` bucket when
`cost>0` with zero tokens. iOS/web share this contract. **No plugin needed**: any custom provider shows up as
its own `providerID` in the model rows.

## 7. Usage/cost the proxy must return

| Protocol | Field OpenCode reads | Captured |
|---|---|---|
| OpenAI Chat | `usage.prompt_tokens`, `completion_tokens`, `prompt_tokens_details.cached_tokens` (or `prompt_cache_hit_tokens`, `cached_tokens`), `prompt_tokens_details.cache_write_tokens`, `completion_tokens_details.reasoning_tokens`, top-level `cost` (USD) | yes |
| Responses | `usage.input_tokens`, `output_tokens`, `input_tokens_details.{cached_tokens,cache_write_tokens}`, `output_tokens_details.reasoning_tokens` | yes |
| Anthropic | `cache_creation_input_tokens`, `cache_read_input_tokens`, `cost` | yes |

Session math is exact: with the fake returning `cost:0.00777` and 900 cached, session cost went 0.00777 → 0.01554 →
0.02331 and tokens `{input:180,output:28,reasoning:12,cache:{read:900,write:120}}` → doubled. `input` is
non-cached input only (`usage.input - cache.read - cache.write`). When the endpoint reports `cost`, that number wins
(`source:"provider"`); otherwise OpenCode computes from `cost` config. **The router should return `cost` explicitly**
so OpenChamber shows the real JEV-routed price, and always include `prompt_tokens_details.cached_tokens` or the cache
hit ratio and cache pricing stay wrong. `stream:true` requires `stream_options.include_usage` honoured (OpenCode sets it).

## Uncertainty / not verified

- Discovery endpoint list on 2.6.6 (`/api/model` stayed empty) — documented on newer docs, not confirmed in the build.
- Real subagent child headers: inferred from `SessionAffinity.get` source, not captured (the probe used no child sessions).
- Responses/Anthropic bodies were minimally logged (`input`/`system` truncation), so only chat bodies are quoted verbatim.
- 429 attempt count: exactly one retry observed in ~21s; full schedule is source-read only.
- `x-opencode-claude-agent-kind` exists for Claude Agent routes only, not for custom providers.
