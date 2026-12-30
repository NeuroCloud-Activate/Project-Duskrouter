# Routed Codebase Memory Access Design

## Goal

Give every OpenCode primary and router-managed subagent direct, read-only access to the Codebase Memory MCP while preserving the OpenChamber index as the packet-first navigation layer. The result must avoid broad file reads and chat-history reconstruction: agents obtain compact project context from the OpenChamber index, then use Codebase Memory for targeted structural queries against the current project graph.

## Scope

- Update the globally loaded model-selection-router plugin in this repository so its generated public stubs, hidden routed aliases, proposal-only aliases, and primary agents receive the same read-only Codebase Memory permissions.
- Add a shared hybrid-discovery prompt to routed aliases and the Superpowers compatibility bridge.
- Make the same OpenChamber-plus-Codebase-Memory workflow explicit in the global and project instruction files.
- Keep graph mutations primary-only. No subagent receives `index_repository`, `delete_project`, `ingest_traces`, or `manage_adr`, because the latter cannot be permission-scoped to its read modes.

## Access Model

All agents receive these direct read-only MCP tools:

- `codebase-memory-mcp_list_projects`
- `codebase-memory-mcp_index_status`
- `codebase-memory-mcp_search_graph`
- `codebase-memory-mcp_trace_path`
- `codebase-memory-mcp_get_code_snippet`
- `codebase-memory-mcp_get_architecture`
- `codebase-memory-mcp_search_code`
- `codebase-memory-mcp_get_graph_schema`
- `codebase-memory-mcp_detect_changes`
- `codebase-memory-mcp_check_index_coverage`
- `codebase-memory-mcp_query_graph`

The user selected unrestricted read-only queries: the router will not add per-tool result, depth, or token caps. Existing OpenChamber context-packet budgets and guarded `Read` rules remain unchanged. A Codebase Memory query does not satisfy the packet-first attestation; a child must still use `codebase_packet` before it can make guarded source reads. This preserves fast, bounded project orientation before structural deep-dives.

## Workflow

1. Primary and child start repository discovery with `codebase_packet` and bounded OpenChamber index tools.
2. For definitions, callers, dependency paths, impact, architecture, or coverage, the agent directly queries Codebase Memory for the active project.
3. The agent reads only the exact source ranges required to verify material graph findings.
4. A primary includes project identity, graph freshness, selected evidence, and coverage limitations in a task handoff. Directly enabled children may refine that evidence, but must not index, delete, ingest, or write ADRs.

Codebase Memory stores project-derived graph data and optional ADRs; it is not a substitute for full chat history. The workflow therefore favors a fresh bounded index/graph lookup over replaying past messages or scanning files.

## Router Changes

Introduce one read-only Codebase Memory permission map beside `INDEX_TOOL_PERMISSIONS`, then merge it into:

- public routing stubs;
- every generated hidden routed alias;
- proposal-only routed aliases, without removing their edit/write/bash/task denials; and
- non-subagent primary agents configured by the router.

Introduce a shared hybrid-discovery prompt after the existing packet-first prompt. It directs each role to use OpenChamber for compact orientation and Codebase Memory for precise structural evidence, without treating either as a replacement for the other. Extend the Superpowers bridge with the same contract so a loaded Superpowers workflow dispatches children with direct, read-only graph access and bounded evidence expectations.

## Instructions

The global OpenCode `AGENTS.md` remains the cross-project authority. It will explicitly state that router children have direct read-only Codebase Memory access and must combine it with the existing OpenChamber-first workflow. This repository's local `AGENTS.md` will mirror the integration contract so the globally loaded router's source project cannot accidentally instruct agents to use only one index.

The vendor-owned `codebase-memory` skill will not be edited; the installer may replace it during an update. The router and durable instructions carry the compatibility policy instead.

## Validation

Extend the existing model-selection-router integration tests to assert that every public role, hidden routed alias, and proposal-only alias receives every approved read-only Codebase Memory tool and none of the mutation-capable tools. Preserve the current OpenChamber permissions and proposal-only denials. Run the plugin test suite, inspect the effective OpenCode agent list, and confirm `opencode mcp list` reports a connected Codebase Memory server after restart.
