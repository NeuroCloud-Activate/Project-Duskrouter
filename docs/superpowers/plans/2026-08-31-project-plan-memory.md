# Project Plan Memory Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Provide every OpenCode project a searchable, project-isolated plan catalog and Codebase Memory-backed impact lookup.

**Architecture:** A global OpenCode plugin loads a testable catalog/graph core and exposes a `plan_memory` tool in the active workspace only. Each repository owns its version-controlled catalog under `docs/superpowers`; Codebase Memory is invoked with a canonical-path-derived project ID and never with cross-project options.

**Tech Stack:** TypeScript OpenCode plugins, Node ESM, Node test runner, JSON catalogs, Codebase Memory CLI, OpenChamber index tools.

**Spec:** `docs/superpowers/specs/2026-08-31-project-plan-memory-design.md`

## Global Constraints

- Derive every workspace identity from the canonical real path, normalizing Windows case and separators; never derive it from a basename.
- Catalog and anchor paths must be non-empty, relative, and resolve inside the active workspace.
- Reject a catalog whose `workspaceId` does not equal the active workspace ID.
- Never use Codebase Memory `cross-repo-intelligence`, `target-projects`, or another project's graph project name.
- Keep catalog relationship edges project-local; do not claim to mutate Codebase Memory's native graph schema.
- Use OpenChamber `codebase_packet` or `codebase_context` for plan-body search; `plan_memory` returns metadata and bounded graph evidence only.
- Do not commit unless the user explicitly requests it.
- Restart OpenCode after changing global plugins, MCP configuration, or agent instructions.

---

### Task 1: Implement project identity and catalog validation

**Files:**
- Create: `C:\Users\<user>\.config\opencode\plugins\project-plan-memory-core.mjs`
- Create: `C:\Users\<user>\.config\opencode\plugins\project-plan-memory-core.test.mjs`

**Interfaces:**
- Produces `canonicalWorkspace(workspace, { realpath, platform }) -> string`.
- Produces `workspaceIdFor(canonicalWorkspace) -> string` matching `/^pmw_[0-9a-f]{10}$/`.
- Produces `readCatalog(workspace, dependencies) -> catalog | null`.
- Produces `validateCatalog(catalog, workspace, dependencies) -> { catalog, records, overlay }`.
- `overlay` contains derived `implements`, `affects`, and inverse `supersededBy` relationships for catalog records only.

- [ ] **Step 1: Write failing identity and isolation tests**

```js
test("workspace IDs distinguish equal basenames in different canonical roots", () => {
  const a = canonicalWorkspace("C:/work/a/service", fakeFs)
  const b = canonicalWorkspace("C:/work/b/service", fakeFs)
  assert.notEqual(workspaceIdFor(a), workspaceIdFor(b))
})

test("catalog from another workspace is rejected", () => {
  assert.throws(() => validateCatalog({ schemaVersion: 1, workspaceId: "pmw_foreign", plans: [] }, workspaceA, fakeDeps), /workspaceId/)
})
```

- [ ] **Step 2: Run the core tests to verify they fail**

Run: `node --test "C:\Users\<user>\.config\opencode\plugins\project-plan-memory-core.test.mjs"`

Expected: FAIL because `project-plan-memory-core.mjs` does not exist.

- [ ] **Step 3: Implement the identity helpers**

```js
export function canonicalWorkspace(workspace, { realpath = fs.realpathSync.native, platform = process.platform } = {}) {
  const canonical = realpath(workspace)
  return platform === "win32" ? canonical.replace(/\\/g, "/").toLowerCase() : canonical
}

export function workspaceIdFor(canonical) {
  return `pmw_${createHash("sha256").update(canonical).digest("hex").slice(0, 10)}`
}
```

Use `path.resolve`, `path.relative`, and `path.isAbsolute` to reject empty, absolute, and escaping catalog paths. Accept only statuses `proposed`, `approved`, `in-progress`, `implemented`, `superseded`, and `abandoned`. Reject duplicate plan IDs, missing plan paths, missing referenced plan/spec files, unknown supersession IDs, and duplicate `(file, symbol)` anchors in one record.

- [ ] **Step 4: Implement catalog parsing and relationship derivation**

```js
export function validateCatalog(catalog, workspace, deps) {
  assert.equal(catalog.schemaVersion, 1)
  assert.equal(catalog.workspaceId, workspaceIdFor(workspace))
  const records = catalog.plans.map((plan) => validateRecord(plan, workspace, deps))
  return { catalog, records, overlay: buildOverlay(records) }
}
```

`buildOverlay` must expose only catalog-local records: `implements` is the plan's anchors, `affects` is the same anchor set, and `supersededBy` is calculated by reversing declared `supersedes` IDs.

- [ ] **Step 5: Extend tests and run them**

Add tests for Windows case normalization, `../` escapes, absolute paths, duplicate IDs, invalid statuses, missing files, supersession reversal, and a plan with a file-only anchor. Run the same command and confirm all tests pass.

### Task 2: Add the single-project Codebase Memory client

**Files:**
- Modify: `C:\Users\<user>\.config\opencode\plugins\project-plan-memory-core.mjs`
- Modify: `C:\Users\<user>\.config\opencode\plugins\project-plan-memory-core.test.mjs`

**Interfaces:**
- Produces `graphProjectName(workspaceId) -> "plan-memory-" + workspaceId`. (Live-CLI note: the Codebase Memory CLI normalizes the originally-planned colon to a hyphen at index time; a colon trace returns `project not found`, so the verified convention is the hyphenated form.)
- Produces `createCodebaseMemoryClient({ command, timeoutMs, run })`.
- Client provides `refresh({ workspace, workspaceId })` and `trace({ workspaceId, symbol })`.
- `refresh` invokes `index_repository` with its `repo-path` equal to `workspace`, its `name` equal to `graphProjectName(workspaceId)`, mode `full`, and persistence `true`.
- `trace` invokes `trace_path` with its project equal to `graphProjectName(workspaceId)`, function name equal to `symbol`, direction `both`, depth `3`, limit `20`, JSON format, and evidence enabled.

- [ ] **Step 1: Write failing invocation-isolation tests**

```js
test("refresh indexes only the active workspace without cross-project arguments", async () => {
  const calls = []
  const client = createCodebaseMemoryClient({ command: "cbm", run: async (args) => calls.push(args) })
  await client.refresh({ workspace: "C:/work/a/service", workspaceId: "pmw_a" })
  assert.deepEqual(calls[0].slice(0, 2), ["cli", "index_repository"])
  assert.equal(calls[0].includes("cross-repo-intelligence"), false)
  assert.equal(calls[0].includes("--target-projects"), false)
})
```

- [ ] **Step 2: Run the core tests to verify the new behavior fails**

Run: `node --test "C:\Users\<user>\.config\opencode\plugins\project-plan-memory-core.test.mjs"`

Expected: FAIL because `createCodebaseMemoryClient` is not exported.

- [ ] **Step 3: Implement bounded CLI execution**

Use `spawn` with an argument array, `shell: false`, a 120-second default timeout, and JSON-only stdout parsing. Do not interpolate workspace or symbol values into a shell command. Return `{ available: false, reason }` for executable, timeout, non-zero exit, or malformed output failures.

```js
export function graphProjectName(workspaceId) {
  return `plan-memory-${workspaceId}`
}
```

Reject a trace response whose structured project identity differs from the requested graph project. Never retry against a different project.

- [ ] **Step 4: Add impact composition tests**

Create catalogs for two fake repositories named `service` with distinct IDs. Assert that `impact` includes only selected-record overlay edges and graph evidence returned by that record's `trace` call; unresolved symbols produce `{ state: "unresolved" }` rather than a name-based fallback.

- [ ] **Step 5: Run the expanded core test suite**

Run: `node --test "C:\Users\<user>\.config\opencode\plugins\project-plan-memory-core.test.mjs"`

Expected: PASS with no call containing `--target-projects` or `cross-repo-intelligence`.

### Task 3: Expose the global OpenCode plan-memory plugin

**Files:**
- Create: `C:\Users\<user>\.config\opencode\plugins\project-plan-memory.ts`
- Create: `C:\Users\<user>\.config\opencode\plugins\project-plan-memory.test.mjs`
- Modify: `C:\Users\<user>\.config\opencode\opencode.jsonc`
- Modify: `C:\Users\<user>\.config\opencode\AGENTS.md`
- Modify: `C:\Users\<user>\.config\opencode\agents\build.md`

**Interfaces:**
- Plugin options: `{ codebaseMemoryCommand: string, timeoutMs?: number }`.
- Tool: `plan_memory({ action, query?, plan_id? })` where action is `inventory`, `search`, `validate`, `impact`, or `refresh`.
- Tool output is JSON containing `workspaceId`, `catalogPath`, `records`, `overlay`, and optional bounded `graph` or `changeReport` fields.

- [ ] **Step 1: Write failing plugin-tool tests**

```js
test("inventory resolves the invoking directory and never a process cwd", async () => {
  const plugin = await createPlugin({ directory: repoA }, fakeOptions)
  const result = await plugin.tool.plan_memory.execute({ action: "inventory" }, primaryContext)
  assert.equal(JSON.parse(result.output).workspaceId, workspaceIdA)
})

test("a second repository with the same basename cannot receive repo A records", async () => {
  const result = await repoBPlugin.tool.plan_memory.execute({ action: "search", query: "router" }, primaryContext)
  assert.deepEqual(JSON.parse(result.output).records, [])
})
```

- [ ] **Step 2: Run the plugin tests to verify they fail**

Run: `node --test "C:\Users\<user>\.config\opencode\plugins\project-plan-memory.test.mjs"`

Expected: FAIL because `project-plan-memory.ts` does not exist.

- [ ] **Step 3: Implement the plugin wrapper and tool schema**

Use `input.worktree ?? input.directory` as the only workspace source. Resolve it through `canonicalWorkspace` before every action. `inventory`, `search`, and `validate` do not call Codebase Memory. `refresh` performs the active-workspace refresh; `impact` traces only a selected catalog anchor with a non-empty `symbol`.

For a missing catalog, return `catalogState: "missing"`, an empty `records`
array, the fixed relative catalog path, and the `workspaceIdFor` value computed
from the invoking workspace.

Never create the catalog, write plan text, or read a path outside the workspace.

- [ ] **Step 4: Add the Markdown stale-state lifecycle**

Watch only the active workspace's `docs/superpowers/plan-catalog.json`, `docs/superpowers/plans`, and `docs/superpowers/specs`. Debounce by canonical workspace ID. On a Markdown/catalog change, mark that workspace stale and invoke only its `refresh`; retain a bounded change report containing changed catalog records, direct supersession links, declared anchors, and untracked Markdown paths. A validation failure records the error and skips traces.

Write tests using fake watchers/timers that assert a file event from repo A never queues refresh for repo B.

- [ ] **Step 5: Register configuration and workflow instructions**

Add the generated `cbm-augment.ts` plugin and this plugin as explicit entries in global `opencode.jsonc`; configure the latter with the existing Codebase Memory executable path and `timeoutMs: 120000`. Preserve the existing MCP server entry and all providers.

Add the plan-memory workflow to global `AGENTS.md` and `agents/build.md`: inventory/search before planning or replanning, OpenChamber search for plan bodies, impact before changing covered code, and deliberate catalog updates after plan creation, supersession, or material revision. State that cross-project plan or graph queries are prohibited by default.

- [ ] **Step 6: Run plugin tests**

Run: `node --test "C:\Users\<user>\.config\opencode\plugins\project-plan-memory.test.mjs"`

Expected: PASS, including same-basename isolation and stale-event isolation.

### Task 4: Seed this repository's authoritative catalog

**Files:**
- Create: `docs/superpowers/plan-catalog.json`
- Modify: `docs/superpowers/plans/2026-08-31-project-plan-memory.md`

**Interfaces:**
- Catalog conforms to schema version 1 and contains this repository's derived `workspaceId`.
- Catalog records use only paths relative to `C:\Users\<user>\OneDrive\Documents\Dynamic Model Selection`.

- [ ] **Step 1: Write a failing catalog validation test fixture**

Add a fixture to `project-plan-memory-core.test.mjs` containing the real relative paths for:

```text
docs/superpowers/plans/2026-08-21-task-model-router.md
docs/superpowers/plans/2026-08-25-adaptive-index-context-packets.md
docs/superpowers/plans/2026-08-31-project-plan-memory.md
```

Assert that validation fails before `plan-catalog.json` exists.

- [ ] **Step 2: Run the targeted fixture test**

Run: `node --test --test-name-pattern "repository plan catalog" "C:\Users\<user>\.config\opencode\plugins\project-plan-memory-core.test.mjs"`

Expected: FAIL with `catalogState` equal to `missing`.

- [ ] **Step 3: Create `plan-catalog.json` from the implemented helper**

Use `canonicalWorkspace` and `workspaceIdFor` to calculate the actual ID for this repository; do not copy an ID from another workspace. Add three records:

1. `task-model-router`, status `implemented`, linked to its plan and design spec, with anchors for `router-core.mjs`, `coordination.mjs`, and `index.ts`.
2. `adaptive-index-context-packets`, status `implemented`, linked to its plan and design spec, with anchors for `context-packet-provider.mjs`, `context-budget.mjs`, `coordination.mjs`, and `index.ts`.
3. `project-plan-memory`, status `in-progress`, linked to this implementation plan and design spec, with no `affectedAnchors` until a repository-local implementation seam exists.

Do not add the global plugin path to `affectedAnchors`. It is outside this repository's workspace and must never be traced by the project-local graph.

- [ ] **Step 4: Validate the real catalog**

Run: `node --test --test-name-pattern "repository plan catalog" "C:\Users\<user>\.config\opencode\plugins\project-plan-memory-core.test.mjs"`

Expected: PASS with three records and no external anchor accepted.

- [ ] **Step 5: Mark the catalog record implemented after final verification**

Change only `project-plan-memory.status` from `in-progress` to `implemented` after Task 5 passes. Keep `lastReviewedRevision` as `unknown` unless the user explicitly requests a commit.

### Task 5: Verify live project isolation and restart behavior

**Files:**
- Modify: `docs/superpowers/plan-catalog.json`
- Modify: `docs/superpowers/plans/2026-08-31-project-plan-memory.md`

**Interfaces:**
- A restarted OpenCode session exposes `plan_memory` in a project with the global configuration enabled.
- `refresh` indexes the current workspace under exactly one derived graph project name.

- [ ] **Step 1: Run all automated tests**

Run:

```powershell
node --test "C:\Users\<user>\.config\opencode\plugins\project-plan-memory-core.test.mjs"
node --test "C:\Users\<user>\.config\opencode\plugins\project-plan-memory.test.mjs"
node --test ".opencode/plugins/model-selection-router/context-packet-provider.test.mjs" ".opencode/plugins/model-selection-router/context-budget.test.mjs" ".opencode/plugins/model-selection-router/coordination.test.mjs" ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"
```

Expected: every suite passes.

- [ ] **Step 2: Inspect configuration and diff quality**

Run: `git diff --check`

Expected: no whitespace errors in repository-owned files. Separately inspect the global `opencode.jsonc` diff and confirm provider/MCP entries remain unchanged except for the two explicit plugins.

- [ ] **Step 3: Restart OpenCode**

Quit and restart OpenCode. Configuration-time plugins and MCP registration are not hot-reloaded.

- [ ] **Step 4: Run the active-project smoke test**

In Dynamic Model Selection, call:

```json
{ "action": "inventory" }
{ "action": "refresh" }
{ "action": "impact", "plan_id": "adaptive-index-context-packets" }
```

Confirm that every result's ID equals `workspaceIdFor(canonicalWorkspace(currentWorkspace))`, the catalog exposes only this repository's records, and graph output names only `graphProjectName(workspaceId)`.

- [ ] **Step 5: Run the same-name isolation smoke test**

From a separate temporary repository named `Dynamic Model Selection`, create a catalog with its own canonical-path-derived ID and call `inventory` then `refresh`. Confirm its plan records are absent from this repository's inventory and that neither request used cross-project Codebase Memory options.

- [ ] **Step 6: Record verification state**

Set `project-plan-memory.status` to `implemented` only after Steps 1–5 have fresh passing evidence. Leave the working tree uncommitted unless the user asks to commit.
