# Project Plan Memory Design

**Status:** Approved in conversation; pending written-spec review
**Date:** 2026-08-31
**Scope:** Global OpenCode configuration with project-local plan catalogs and Codebase Memory graph overlays

## Objective

Make prior Superpowers plans discoverable before new planning or replanning,
while preventing plan, code-anchor, and graph-query data from crossing project
boundaries by default.

## Current State

Implementation plans and design specifications live under
`docs/superpowers/plans/` and `docs/superpowers/specs/`. They are already
searchable through the project OpenChamber index. There is no structured plan
inventory, no standard relationship from a plan to its affected code, and no
required workflow step that consults previous plans.

Codebase Memory is globally configured, but the currently available OpenCode
tool surface does not expose its graph tools. Its command-line interface can
index and query a named project, including dependency tracing, but does not
provide a public API for writing arbitrary graph nodes or edge types. The plan
relationships therefore remain a project-local overlay rather than mutations
of the Codebase Memory graph.

## Goals

1. Every OpenCode project can expose a searchable inventory of its own plans.
2. Plan records can declare exact project-relative code anchors and relationships
   to specs and prior plans.
3. Impact queries combine the plan overlay with Codebase Memory dependency
   traces for the active project only.
4. The global plugin must never select cross-repository Codebase Memory modes,
   target projects, or a shared plan registry by default.
5. A catalog from one project must be rejected in another project, even when
   both directories have the same basename.

## Non-Goals

- Modifying the upstream Codebase Memory graph schema or adding arbitrary
  native graph edges.
- Automatically editing plans or catalogs after every Markdown change.
- Searching another project's plans, source, or graph without a future,
  explicit cross-project feature and separate user approval.
- Replacing OpenChamber semantic search for plan-body discovery.

## Architecture

### Global plugin

Create a globally loaded OpenCode plugin at
`~/.config/opencode/plugins/project-plan-memory.ts`. The global
`opencode.jsonc` loads it with the path to the Codebase Memory executable as
plugin configuration. The plugin is active in every workspace, but all state
and requests are scoped from the current OpenCode `worktree` or `directory`.

The plugin registers a `plan_memory` tool with catalog-read actions and one
explicit graph-refresh action:

- `inventory`: list catalog records with status and staleness information;
- `search`: match IDs, titles, paths, statuses, and declared anchors;
- `validate`: verify catalog shape, workspace identity, paths, and anchors;
- `impact`: return the plan overlay relationships and, when an anchor names a
  code symbol, include a bounded Codebase Memory trace for that symbol;
- `refresh`: index only the active workspace in Codebase Memory, then validate
  and return the local catalog. It never edits catalog content.

The plugin does not return plan source bodies. Agents retrieve plan text using
the existing OpenChamber `codebase_packet` or `codebase_context` tools scoped
to `docs/superpowers`.

### Project identity and isolation

For every tool invocation, the plugin resolves the active workspace with
`realpath`, normalizes path separators and case on Windows, then computes a
stable workspace ID from SHA-256 of that canonical path. The ID is not derived
from the directory basename.

All catalog paths and code-anchor paths must be relative to that canonical
workspace. Absolute paths, empty paths, and paths resolving outside the
workspace are rejected. Every catalog must carry the matching workspace ID;
a catalog copied from a different repository fails validation.

The Codebase Memory project name is a deterministic, namespaced derivative of
the workspace ID. `refresh` invokes `index_repository` with that project name,
the active repository path, and a normal single-project mode. It omits
`target-projects` and never selects `cross-repo-intelligence`. Trace queries
pass only the same deterministic project name.

No global plan registry, cross-project cache, or global graph-query result is
created by this feature. Codebase Memory may retain other projects internally,
but the plugin never lists, searches, or links to them.

### Plan catalog and graph overlay

Each participating repository owns
`docs/superpowers/plan-catalog.json`. The catalog is version-controlled and
is the authoritative relationship layer. Its schema contains:

```json
{
  "schemaVersion": 1,
  "workspaceId": "pmw_8d8f6804d3",
  "plans": [
    {
      "id": "adaptive-context-packets",
      "title": "Adaptive Index Context Packets",
      "status": "implemented",
      "planPath": "docs/superpowers/plans/2026-08-25-adaptive-index-context-packets.md",
      "specPath": "docs/superpowers/specs/2026-08-25-adaptive-index-context-packets-design.md",
      "lastReviewedRevision": "unknown",
      "supersedes": [],
      "affectedAnchors": [
        {
          "file": ".opencode/plugins/model-selection-router/context-packet-provider.mjs",
          "symbol": "createContextPacketProvider"
        }
      ]
    }
  ]
}
```

`supersedes` links records within the same catalog. `affectedAnchors` are the
typed overlay equivalents of `IMPLEMENTS` and `AFFECTS` relationships. The
plugin derives the inverse relationships while reading the catalog; it does not
write unsupported edge types to Codebase Memory.

`validate` verifies that referenced plan/spec files exist and that each anchor
path remains inside the workspace. If Codebase Memory is available, `impact`
uses its trace result only as dependency evidence; an unresolved graph symbol
is reported as unresolved and does not silently point at a similarly named
symbol from another project.

### Markdown change lifecycle

The plugin observes changes to the local catalog and to Markdown files below
`docs/superpowers/plans/` and `docs/superpowers/specs/`. It debounces changes
per canonical workspace, marks only that workspace's graph view stale, and
queues a mechanical single-project Codebase Memory refresh. Once refreshed, it
computes a bounded change report from the catalog: changed plan/spec records,
their direct supersession links, and declared affected anchors. The report is
available from `plan_memory` and may be surfaced through an application toast;
it never sends source text to another project or starts an AI task.

If the catalog itself is invalid after a Markdown change, the refresh reports
the validation error and does not run dependency traces. A Markdown file not
yet cataloged is reported as untracked rather than silently being associated
with a similarly named plan.

### Agent workflow

The global build-agent instructions will require an agent to:

1. call `plan_memory` with `inventory` or `search` before creating or revising
   a plan;
2. use OpenChamber semantic search to read the selected plan/spec text;
3. call `plan_memory` with `impact` before changing code covered by a related
   plan; and
4. update the project-local catalog deliberately when creating, superseding,
   or materially revising a plan.

If the project has no catalog, `inventory` reports that explicitly and returns
the expected local path. It does not create a catalog automatically.

## Failure Handling

- Missing Codebase Memory executable: inventory, search, and validation still
  work; refresh and graph-backed impact report a precise unavailable status.
- Unindexed graph project: refresh indexes the active workspace only; impact
  reports that it needs refresh rather than falling back to another project.
- Invalid JSON, foreign workspace ID, path escape, duplicate record ID, or
  invalid status: validation fails closed and no graph command runs.
- A Codebase Memory command failure, timeout, malformed JSON, or query result
  for an unexpected project is returned as a bounded diagnostic. The catalog
  remains readable, but no graph relationship is claimed.

## Testing

Unit tests cover catalog parsing, stable project IDs, Windows case/path
normalization, path-escape rejection, duplicate IDs, missing files, foreign
catalog rejection, supersession links, and graph-overlay derivation.

Plugin integration tests use two temporary repositories with the same basename
and plan ID. They assert that refresh and impact invoke Codebase Memory with
only the requesting repository's deterministic project name, never request
cross-repository mode, and never return the other repository's records or
anchors. Tests also cover missing graph tooling and unresolved symbols.

After configuration changes, OpenCode must restart so the global plugin,
Codebase Memory MCP server, and updated instructions are loaded.
