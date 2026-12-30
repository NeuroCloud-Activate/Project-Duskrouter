# Enforced Task Model Router implementation plan

**Status:** Implemented in this repository's isolated `task-model-router` branch. Updated 2026-08-25 for the throughput and segmented delegation plan (Nemotron removal, local-first compact, proposal-only segmented delegation, model-diverse review, wave/timing/health audit).

1. Keep the approved route order, model identities, Luna switch, and limits in
   `router-policy.json`: **standard remote route Zen Muse Spark 1.2 Contributor Free → OpenCode Go Muse Spark 1.2 Contributor → OpenAI GPT-5.6 Luna → OpenCode Go DeepSeek V4 Flash** for compact, focused, full, and dedicated adversarial (24,000-token) profiles; **local-first compact route Unraid local Gemma → second local Gemma → Zen Muse → Go Muse → Luna → Go DeepSeek** for `explorer`/`researcher` (compact) and valid proposal-only segmented `implementer` / eligible segmented `task-reviewer`. Remove Nemotron from every active route and hidden inventory; candidate safety limits (Zen Muse 8k, Go Muse 16k) still apply. Preserve local concurrency 1 (two local children at once) and remote spillover; local models never route unsegmented/focused/full implementation, `re-reviewer`, `adversarial-reviewer`, `final-reviewer`, or review of a locally-implemented segment.
2. Keep role normalization and ordered selection dependency-free in
   `router-core.mjs`, with Node tests covering tiers, capacity, cooldowns,
   Luna, invalid tiers, plugin contract hooks, segmented route selection,
   model-diverse review filtering, and `re_review_reason` enforcement.
3. Auto-discover the local plugin. It must add the compatibility field, create
   hidden pinned clones only for discovered models (including proposal-only
   variants), reject unsafe fresh calls, and leave resumes alone. Proposal-only
   hidden implementer aliases deny file edits and writing shell access and
   inject segment ownership/exclusions/interface assumptions with a bounded
   patch/result contract.
4. Maintain durable integration groups, segment claims, waves, and
   candidate-health state in `coordination.mjs` with schema migration, pruning,
   overlap checks (same symbol/block, whole-file coexistence, hierarchical
   containment, overlapping anchors, duplicate IDs, direct-edit sharing a file,
   missing/cyclic dependencies, role/stage mismatch; Windows case-insensitive
   paths), atomic lifecycle transitions (registered → reserved → returned →
   validated → integrated → reviewed → completed/abandoned), and lock-protected
   lease/wave handling; handle process-only reservations, availability, and
   cooldown state; attach route/wave/segment metadata and never retry a failed
   child. Prefer **3–5 children for genuinely independent read-only or
   segmented proposal waves**; keep ordinary direct-writing waves at **2–4**
   unless each child owns a distinct file/isolated resource (ten-child cap).
   The primary alone reconciles same-file proposals and validates the final
   file.
5. Restart OpenCode, then manually prove the Task schema, no-tier rejection,
   selected child model, capacity/cooldown fallback, segmented manifest
   registration (overlap fail-closed), same-file proposal-only enforcement
   (write denied), proposal validation (file/anchor/fingerprint/bounds), and
   model-diverse review routing in a live session. Verify wave grouping, distinct
   timing (`routingWaitMs`/`spawnWaitMs`/`runDurationMs`/`totalElapsedMs`), and
   per-candidate health (EWMA baseline, repeated-anomaly cooldown without
   penalizing normal local latency).
6. Monitor managed children every minute, investigate at five and ten minutes,
   and mark fifteen-minute inactivity as stalled without automatic cancellation;
   surface wave/segment/health events in the plain-language append-only audit
   log with child/wave/segment IDs.
7. Expose primary-only managed-child `subagent_control` status and explicit
   abort controls (reason required, history preserved, capacity released once)
   and primary-only `segment_control` (`register`, `status`,
   `validate-proposal`, `integrated`, `abandon` with reason, `complete`) with
   fail-closed validation and full audit logging; managed children cannot call
   either control. Require an abort reason, preserve history, release capacity
   exactly once, and record every watchdog and control outcome in the local
   audit log; enforce `re_review_reason` (finding, fix, segment/seam) for
   `re-reviewer`.
8. At every watchdog escalation, emit a mechanical application log/toast
   notification without invoking a model or injecting system context. Audit
   every notification request and outcome. Health and provider cooldowns affect
   only new Tasks and never cancel a live child. Keep all public managed and
   compatibility roles as disabled, model-free routing stubs. The hook must
   rewrite each stub to the first eligible hidden alias in exact policy order;
   a missed rewrite fails closed instead of inheriting the primary Terra/Sol model.

The router implementation changes belong in this repository. The globally
installed router is nevertheless expected to route Tasks from any active
workspace, including `semantic todoist sync`; do not treat its directory as a
reason to reject or relocate a Task.

Restart OpenCode after plugin, policy, agent, or skill changes.
