# Routed Codebase Memory Access Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give every router-controlled OpenCode primary and subagent direct, unrestricted read-only Codebase Memory access while retaining OpenChamber's packet-first workflow.

**Architecture:** Extend the model-selection router's shared generated-agent permission maps with a separate Codebase Memory read-only tool map. Attach it to every public routing stub, hidden routed alias, proposal-only alias, and router-configured primary. Keep mutation-capable CBM tools absent, preserve the existing OpenChamber context-packet gate for source reads, and state the combined workflow in the router, Superpowers bridge, and durable instructions.

**Tech Stack:** TypeScript OpenCode plugin, Node.js built-in test runner, Codebase Memory MCP, OpenChamber index.

**Spec:** `docs/superpowers/specs/2026-08-31-routed-codebase-memory-access-design.md`

## Global Constraints

- Every router-controlled primary and child receives unrestricted direct access only to the eleven read-only CBM tools in the approved spec.
- Do not expose `index_repository`, `delete_project`, `ingest_traces`, or `manage_adr` to children.
- Keep OpenChamber `codebase_packet` packet-first and its existing bounded `Read` gate; a CBM query does not replace packet attestation.
- Do not add CBM result/depth/token caps; the user explicitly selected unrestricted read-only queries.
- Do not modify the installer-owned `codebase-memory` skill or generated `cbm-augment.ts` plugin.
- Do not commit unless the user explicitly requests a commit.

---

### Task 1: Add direct read-only CBM permissions to all router-generated agents

**Files:**
- Modify: `.opencode/plugins/model-selection-router/index.ts:314-325, 326-345, 1818-1913`
- Modify: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs:466-503, 741-790`

**Interfaces:**
- Produces: `CODEBASE_MEMORY_READ_ONLY_TOOL_PERMISSIONS`, an internal `Record<string, "allow">` containing exactly the approved CBM tool IDs.
- Produces: `HYBRID_DISCOVERY_PROMPT`, inserted into every hidden routed alias and proposal alias after `PACKET_FIRST_PROMPT`.
- Consumes: existing `INDEX_TOOL_PERMISSIONS`, `configurePublicRoutingStub`, `DEFAULT_MANAGED_AGENTS`, and `bridgeSuperpowersText`.

- [ ] **Step 1: Write the failing router permission test**

Add constants in `plugin-integration.test.mjs` for the approved and forbidden tool IDs, then extend the existing proposal-alias configuration test:

```js
const CBM_READ_ONLY_TOOLS = [
  "codebase-memory-mcp_list_projects",
  "codebase-memory-mcp_index_status",
  "codebase-memory-mcp_search_graph",
  "codebase-memory-mcp_trace_path",
  "codebase-memory-mcp_get_code_snippet",
  "codebase-memory-mcp_get_architecture",
  "codebase-memory-mcp_search_code",
  "codebase-memory-mcp_get_graph_schema",
  "codebase-memory-mcp_detect_changes",
  "codebase-memory-mcp_check_index_coverage",
  "codebase-memory-mcp_query_graph",
]
const CBM_MUTATION_TOOLS = [
  "codebase-memory-mcp_index_repository",
  "codebase-memory-mcp_delete_project",
  "codebase-memory-mcp_ingest_traces",
  "codebase-memory-mcp_manage_adr",
]
const ROUTER_CONTROLLED_AGENTS = new Set([
  "build", "plan", "implementer", "task-reviewer", "re-reviewer",
  "adversarial-reviewer", "final-reviewer", "researcher", "explorer",
  "general", "explore",
])

for (const [name, agent] of Object.entries(cfg.agent)) {
  if (ROUTER_CONTROLLED_AGENTS.has(name) || name.startsWith("model-router--")) {
    for (const tool of CBM_READ_ONLY_TOOLS) assert.equal(agent.permission[tool], "allow", `${name} lacks ${tool}`)
    for (const tool of CBM_MUTATION_TOOLS) assert.equal(agent.permission[tool], undefined, `${name} must not receive ${tool}`)
  }
}
```

Also assert an ordinary alias and a proposal-only alias include the hybrid workflow text, while proposal aliases still deny `edit`, `write`, `bash`, and `task`.

- [ ] **Step 2: Run the focused test to verify it fails**

Run:

```powershell
node --test .opencode/plugins/model-selection-router/plugin-integration.test.mjs
```

Expected: FAIL because generated router agents do not yet have `codebase-memory-mcp_search_graph` or the hybrid workflow prompt.

- [ ] **Step 3: Implement the shared CBM permission map and hybrid prompt**

In `index.ts`, define the approved map beside `INDEX_TOOL_PERMISSIONS`:

```ts
const CODEBASE_MEMORY_READ_ONLY_TOOL_PERMISSIONS = Object.fromEntries([
  "codebase-memory-mcp_list_projects",
  "codebase-memory-mcp_index_status",
  "codebase-memory-mcp_search_graph",
  "codebase-memory-mcp_trace_path",
  "codebase-memory-mcp_get_code_snippet",
  "codebase-memory-mcp_get_architecture",
  "codebase-memory-mcp_search_code",
  "codebase-memory-mcp_get_graph_schema",
  "codebase-memory-mcp_detect_changes",
  "codebase-memory-mcp_check_index_coverage",
  "codebase-memory-mcp_query_graph",
].map((name) => [name, "allow"]))
```

Define `HYBRID_DISCOVERY_PROMPT` next to `PACKET_FIRST_PROMPT`. It must say that `codebase_packet` is still the first repository-context tool, that CBM is directly available for targeted structural evidence, that the active graph project/freshness and coverage are checked before material claims, and that agents should not reproduce past chat context or scan whole files.

Merge `...CODEBASE_MEMORY_READ_ONLY_TOOL_PERMISSIONS` into the permission maps at all four configuration sites:

```ts
stub.permission = {
  ...permissionObject(stub.permission),
  ...INDEX_TOOL_PERMISSIONS,
  ...CODEBASE_MEMORY_READ_ONLY_TOOL_PERMISSIONS,
}
```

Apply the same merge to the proposal-only alias object and the non-subagent primary-agent configuration block. Append `HYBRID_DISCOVERY_PROMPT` after `PACKET_FIRST_PROMPT` for ordinary and proposal aliases; preserve proposal-only denials.

- [ ] **Step 4: Extend the Superpowers bridge assertion and implementation**

Add this line to `SUPERPOWERS_BRIDGE`:

```text
- Routed children have direct read-only Codebase Memory tools for structural queries; start with a bounded OpenChamber packet, then use the project graph and coverage checks instead of broad file or history scans.
```

Extend the existing `plugin bridges Superpowers dispatch text` test:

```js
assert.match(messages[0].parts[0].text, /direct read-only Codebase Memory tools/)
assert.match(skillOutput.output, /bounded OpenChamber packet/)
```

- [ ] **Step 5: Run the focused test to verify it passes**

Run:

```powershell
node --test .opencode/plugins/model-selection-router/plugin-integration.test.mjs
```

Expected: PASS. The generated configuration grants all eleven approved CBM tools, preserves existing OpenChamber permissions and proposal denials, denies all four mutation tools by omission, and emits the hybrid workflow in routed prompts and Superpowers text.

### Task 2: Make the hybrid workflow durable in global and project instructions

**Files:**
- Modify: `C:/Users/<user>/.config/opencode/AGENTS.md:42-45`
- Modify: `AGENTS.md:38-68`

**Interfaces:**
- Consumes: router-added read-only CBM permissions from Task 1 and the existing `codebase_packet`/OpenChamber index contract.
- Produces: identical durable guidance for all future global sessions and for the router source project's local sessions.

- [ ] **Step 1: Add the global cross-project child workflow**

Immediately after the global `AGENTS.md` subagent guidance, add a concise rule:

```markdown
- Router-managed children have direct read-only Codebase Memory access. Start with `codebase_packet`, then use the exact project graph for structural questions and `check_index_coverage` for material claims; do not reconstruct chat history or search broad source trees.
```

Keep the existing instruction to hand off bounded evidence. Direct access lets a child refine evidence; it does not remove the primary's responsibility to provide project identity, freshness, and task bounds.

- [ ] **Step 2: Add the matching router-project guidance**

Under `## Adaptive index context packets` in this repository's `AGENTS.md`, add a `## Hybrid project memory` subsection stating:

```markdown
- Use `codebase_packet` first for bounded OpenChamber context.
- All routed children can then use read-only Codebase Memory tools for callers, definitions, architecture, impact, graph freshness, and coverage.
- Do not grant or use CBM mutation tools in children; the primary owns indexing and durable graph writes.
- Prefer a targeted index/graph query over broad file reads or replaying prior conversation.
```

- [ ] **Step 3: Verify instruction consistency**

Run:

```powershell
rg -n "Router-managed children have direct read-only Codebase Memory|Hybrid project memory|codebase_packet first" "C:\Users\<user>\.config\opencode\AGENTS.md" AGENTS.md
```

Expected: both files describe OpenChamber packet-first navigation plus direct read-only CBM refinement, with mutation ownership retained by the primary.

### Task 3: Validate the effective global OpenCode configuration

**Files:**
- Verify only: `C:/Users/<user>/.config/opencode/opencode.jsonc`
- Verify only: `C:/Users/<user>/.config/opencode/plugins/cbm-augment.ts`
- Verify only: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`

**Interfaces:**
- Consumes: the global `codebase-memory-mcp` MCP entry and the router changes from Tasks 1-2.
- Produces: evidence that OpenCode connected CBM and that effective routed aliases expose only the approved direct read-only tool surface.

- [ ] **Step 1: Run the complete router test suite**

Run:

```powershell
node --test @(Get-ChildItem -LiteralPath ".opencode\plugins\model-selection-router" -Filter "*.test.mjs" | ForEach-Object FullName)
```

Expected: PASS for all router, coordination, context-packet, and integration tests.

- [ ] **Step 2: Restart OpenCode**

Quit every OpenCode session, then start a new session. OpenCode reads global configuration, agent files, skills, and plugins only at startup.

- [ ] **Step 3: Verify MCP connectivity and effective aliases**

Run:

```powershell
opencode mcp list
opencode agent list
```

Expected: `codebase-memory-mcp` is `connected`; a routed `model-router--*` alias and a `--proposal` alias show the eleven approved CBM permissions; no mutation-capable CBM permission is present; proposal aliases still deny `edit`, `write`, `bash`, and `task`.

- [ ] **Step 4: Perform one scoped runtime smoke test in a project**

In a new project session, dispatch a read-only `explorer` or `researcher` task that uses `codebase_packet`, then `codebase-memory-mcp_list_projects`/`index_status` and `search_graph`. Confirm it returns targeted graph evidence without broad `grep`, a whole-file `Read`, indexing, or ADR changes.
