# Zen free-model auto-include + Claude-harness mimic — design

Date: 2026-12-31 · Repo: DuskRouter (C:/Users/<user>/Project-DarkRouter) · Size: small

## Intent & why

OpenCode Zen free models (`deepseek-v4.1-flash-free`, `muse-ember-free`, etc.) should be available automatically whenever an opencode-go key is active, and routed free-first. Paid Zen models are included by default only when the Zen account has funds. The free-model auto-inclusion is a configurable option under each opencode-go provider. Claude-bound sessions must impersonate a Claude Code harness end-to-end (UA, session headers, system framing), not DuskRouter/OpenCode traffic.

Today: Go accounts' models are in the groups but none are classified free — `is_free_ref_parts` (allowance.rs:545) blanket-excludes Go-typed providers from free-first, and the `-free` variants aren't in the catalog at all (zero `-free` ids in `/v1/models`). The Anthropic path sends DuskRouter's own UA and only scrubs system text.

## Goals

- Go-account `-free` models count as free-first in the routing partition.
- When a Go connection is active and the per-provider option is on, its `-free` models are auto-added to the catalog/groups and appear in `/v1/models`.
- Paid Zen models included by default only if the Zen account has funds (balance query).
- Claude/Anthropic-bound requests carry claude-cli identity (UA, `x-claude-code-session-id`, Claude Code system framing); `ses_*` tokens still redacted.
- Per-provider toggle lives under the opencode-go provider config.

## Non-goals

- No change to the Go/Zen non-free path (derived-opaque session + `duskrouter/1.0` UA stays).
- No new provider types; reuses existing `opencode-go` / `opencode-zen` connections.
- No round-robin/shuffle changes; free-first partition logic in cache.rs:630-658 stays.

## Anti-goals

- Don't leak raw `ses_*` harness tokens upstream on any path.
- Don't make paid Zen models default-on when funds are zero.

## Constraints

- Free-first is a routing partition (cache.rs), not member-list order; grouping.rs sorts members alphabetically and stays.
- `is_free_ref_parts` explicit `kind` ("free"/"paid") still wins over heuristics.
- Claude mimic must not break the pinned claude/agy sidecar binaries (version/UA pins in docker/*/Dockerfile).
- Zen balance endpoint unconfirmed — confirm at implementation; fall back to manual flag if none exists.

## Approaches

Zen funds detection:
- **(a) Query a Zen balance/credits API at config load** — chosen. Cleanest, no manual state. Requires Zen to expose a balance endpoint (to confirm; fallback below).
- (b) Manual flag per zen connection ("funded: yes/no") — fallback if no endpoint.
- (c) Infer from paid-metering — rejected: no reliable signal.

Free-model auto-include: per-provider `autoIncludeFree` boolean on the opencode-go `ConnectionConfig` (connections.rs:221). When true and the connection is active, its `-free` catalog models join the grouped catalog and are classified free-first.

Claude mimic: the Claude harness identity (claude-cli UA + version, `x-claude-code-session-id`/parent headers, Claude Code system framing) is sourced from the ACP-connected sidecar — the sidecar *is* the Claude Code binary, so it already produces genuine claude-cli traffic. DuskRouter relays that identity to Anthropic verbatim rather than fabricating it: don't strip/replace the sidecar's UA or session headers, and let the sidecar's Claude Code system prompt pass through. Keep `redact_session_ids` only for raw `ses_*` harness tokens that would otherwise leak the OpenCode caller id.

## The how

1. **Config** — add `autoIncludeFree` (bool, default off) to `ConnectionConfig`; surface under opencode-go providers in the GUI/config store.
2. **Catalog auto-inclusion** — in `grouped_catalog_rows`/catalog build, when a Go connection is active with `autoIncludeFree`, append its `-free` model rows to the grouped catalog so they appear in `/v1/models` and group members.
3. **Free-first rule** — in `is_free_ref_parts`, carve out Go-account models whose name ends `-free`: treat them as free (equal shares) instead of the blanket Go exclusion. Explicit `kind` still wins.
4. **Claude mimic** — in `headers_for_connection` (connections.rs:569) Anthropic/ClaudeToken arm: set `user-agent: claude-cli/<version>`, add derived `x-claude-code-session-id` + parent headers; frame the Anthropic system prompt as Claude Code; keep `redact_session_ids`.
5. **Zen funds** — at config load, if a `opencode-zen` connection exists, query its balance endpoint; include paid Zen models by default only when balance > 0. If no endpoint, use a manual `funded` flag on the connection.

## What's left to the builder

- Confirm the Zen balance/credits endpoint (path + auth); wire fallback manual flag if absent.
- Confirm how the ACP sidecar exposes its claude-cli identity (UA/version, session ids) to DuskRouter and relay it; the ACP clientInfo currently announces "duskrouter" (acp_client/client.rs:452) — switch to the sidecar's claude-cli identity so the whole chain reads as Claude Code.
- Decide whether `autoIncludeFree` defaults on for new Go connections or off (proposal: off, opt-in).
- Tests: is_free_ref_parts carve-out, catalog auto-inclusion, Claude mimic headers, Zen funds gate.