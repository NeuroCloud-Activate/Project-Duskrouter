# Isolated Overlay Segments Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add isolated `overlay-edit` segments so disjoint same-file edits can run concurrently without allowing children to mutate the primary checkout.

**Architecture:** The coordinator treats overlay segments as mutually disjoint, durable source claims. The router dispatches each overlay implementer to a unique native worktree and requires a bounded diff. The primary validates and applies each diff sequentially to the shared checkout, revalidating remaining lanes after every integration.

**Tech Stack:** TypeScript OpenCode plugin, Node test runner, durable JSON coordination state, native Task worktrees.

**Spec:** `docs/superpowers/specs/2026-09-02-isolated-overlay-segments-design.md`

## Global Constraints

- Do not select a child model or profile; route through the public `implementer` role.
- Preserve `proposal-only` read-only permissions and exclusive `direct-edit` semantics.
- Only the primary validates and integrates shared-checkout changes.
- No commits, pushes, or consumer-plugin edits.

---

### Task 1: Durable overlay ownership

**Files:**
- Modify: `.opencode/plugins/model-selection-router/coordination.mjs`
- Test: `.opencode/plugins/model-selection-router/coordination.test.mjs`

**Interfaces:**
- Consumes: registered segment `mode`, exact file path, anchors, and fingerprints.
- Produces: durable `overlay-edit` records that can coexist only with disjoint overlay claims for the same path.

- [ ] **Step 1: Write failing coordinator tests**

Add tests that register two disjoint `overlay-edit` block claims for one file,
reject overlapping overlay anchors, and reject direct-edit/overlay coexistence.

- [ ] **Step 2: Run the focused test file and verify RED**

Run: `node.exe --test ".opencode/plugins/model-selection-router/coordination.test.mjs"`

Expected: the disjoint overlay registration fails because the mode is not yet
permitted for same-file concurrent ownership.

- [ ] **Step 3: Implement minimal coordinator support**

Permit only disjoint same-file `overlay-edit` records; retain all existing
whole-file, hierarchy, anchor-overlap, dependency, workspace, and direct-edit
exclusion checks.

- [ ] **Step 4: Run the focused test file and verify GREEN**

Run: `node.exe --test ".opencode/plugins/model-selection-router/coordination.test.mjs"`

Expected: all coordinator tests pass.

### Task 2: Manifest and routed worktree support

**Files:**
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Test: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`

**Interfaces:**
- Consumes: `mode: "overlay-edit"` plus exact ownership evidence.
- Produces: a normal implementer alias, a unique native Task worktree, durable
  overlay metadata, and an overlay diff-result contract.

- [ ] **Step 1: Write failing plugin integration tests**

Add tests asserting that two disjoint same-file overlay segments retain
`overlay-edit`, receive unique worktree arguments, and route through aliases
without `--proposal`.

- [ ] **Step 2: Run the focused test file and verify RED**

Run: `node.exe --test ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"`

Expected: current same-file mode coercion yields `proposal-only` and no
worktree argument.

- [ ] **Step 3: Implement minimal manifest and dispatch support**

Recognize `overlay-edit`; require exact bounded ownership; create a deterministic
unique native worktree name; inject the bounded-diff contract; and preserve
normal non-proposal implementer alias selection.

- [ ] **Step 4: Run the focused test file and verify GREEN**

Run: `node.exe --test ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"`

Expected: all plugin integration tests pass.

### Task 3: Primary overlay validation and integration guard

**Files:**
- Modify: `.opencode/plugins/model-selection-router/index.ts`
- Test: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`

**Interfaces:**
- Consumes: returned unified diff, registered source/block fingerprints, exact
  anchors, and overlay worktree metadata.
- Produces: validated sequential primary integration or a fail-closed stale,
  path, range, or empty-diff error.

- [ ] **Step 1: Write failing integration tests**

Add focused tests for wrong-file, out-of-range, empty, and stale overlay diffs,
plus a successful first integration that makes a second overlay stale.

- [ ] **Step 2: Run the focused test file and verify RED**

Run: `node.exe --test ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"`

Expected: no overlay-specific primary validation exists.

- [ ] **Step 3: Implement primary-only overlay validation**

Add a primary-only control action that validates a unified diff against the
registered source path, exact anchor bounds, and current fingerprints before
applying one diff. Revalidate remaining overlays after application and record
the lifecycle outcome.

- [ ] **Step 4: Run the focused test file and verify GREEN**

Run: `node.exe --test ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"`

Expected: overlay validation accepts only the safe bounded case.

### Task 4: Primary-session guidance and regression validation

**Files:**
- Modify: `AGENTS.md`
- Modify: `.opencode/skills/model-selection/SKILL.md`
- Modify: `C:\Users\<user>\.config\opencode\AGENTS.md`
- Test: `.opencode/plugins/model-selection-router/plugin-integration.test.mjs`

**Interfaces:**
- Consumes: `overlay-edit` registration and primary validation flow.
- Produces: consistent instructions for every primary session.

- [ ] **Step 1: Update guidance**

Document when to use proposal-only, exclusive direct-edit, and disjoint
same-file overlay-edit lanes; require primary sequential validation and
integration.

- [ ] **Step 2: Run focused router tests**

Run: `node.exe --test ".opencode/plugins/model-selection-router/coordination.test.mjs" ".opencode/plugins/model-selection-router/plugin-integration.test.mjs"`

Expected: all relevant tests pass.

- [ ] **Step 3: Run the complete router suite**

Run: `node.exe --test ".opencode/plugins/model-selection-router/*.test.mjs"`

Expected: all tests pass.

- [ ] **Step 4: Restart OpenCode**

Restart only after the user confirms the changed plugin and instructions are
ready to load.
