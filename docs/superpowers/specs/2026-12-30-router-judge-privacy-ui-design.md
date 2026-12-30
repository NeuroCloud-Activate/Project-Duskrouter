# 2026-12-30 Router / Judge / Privacy / Activity Fixes — Design

## Intent
Resolve six reported UI/routing gaps from screenshots on the live grouped-only DuskRouter:
1. Router tab duplicated the callable key with no spacing; user needs editable router display names.
2. Deepseek v4.1 flash variants (`-1214`, `-eco`, `-eco-1214`) showed as separate pickers.
3. Judge tier fallback "Medium" was shown above actual judge fallbacks and looked like a model; no reasoning option for an LLM final-fallback judge.
4. Legacy transcription/speech chain cards showed no callable model name.
5. Judge decisions and scores were not visible in autorouting Activity.
6. No ZDR/private (data-not-trained-on) filter for router/judge model pickers.

## Decisions (autonomous, goal mode)
- **I1:** Remove `<span class="muted">{{ t.key }}</span>` from tab anchors. Keep callable key in the router-specific in-body line. Honor stored `auto.routers.<key>.name` even for seed keys; existing "Name" input on `/gui/routers/save` renames display only (never map key / callable slug); bound to 80 chars, no control chars. Untouched autosave must not persist default names.
- **I2:** Extend `normalized_model_key` one-suffix rule to strip trailing `-MMDD` (4 digits) in addition to `-free`/`-YYYYMMDD`. Keep `-eco` distinct (distinct published tier and pricing in `pricing.rs:2078`), so `-1214` and `-eco-1214` fold into `deepseek-v4.1-flash` and `deepseek-v4.1-flash-eco` respectively. No picker/catalog special-casing (shared key keeps `/v1/models`, grouping, and routing in sync).
- **I3:** Move the "Judge fallback (when judge fails or times out): Medium" tier selector below the actual judge fallback list; relabel "Tier fallback if every judge fails (no model call)", fix copy "above"→"below", drop "fallback" from the presets summary. Add optional per-fallback `reasoning` (`""|low|medium|high|xhigh|max`) in `jevFallbacks[]`, carried through `JevFallback`/`JevModelTarget`/`WalkTarget`, sent as `reasoning_effort` in judge wire body ONLY for non-shim LLM targets (`openrouter`/`opencode-zen`/`custom`) when non-empty; never sent to `local-judge` TorchCast shim (protocol mismatch). Default empty preserves current behavior.
- **I4:** On legacy Transcription and Speech cards, show a muted line `Call this chain as <code>{{ callable_name }}</code>` where `callable_name` is the bare tail (after last `/`) of the first chain ref. That bare name falls through to the legacy chain walk in `audio.rs` without pinning one provider, so failover stays intact. No new alias or `audio.rs` change.
- **I5:** Judge routing probabilities (`jevProbs`) are already stored per request in `attempts_json`; thread already-read `JudgeServing` into settlement as `attempts_json.jevJudge{provider,model,label,fallback}`, emit calibration capture when a verdict ran even if `probs=None`, populate `ActivityRowView.prob_note` with tier/probs/source/judge/fallback/latency, add a Judge detail column to Activity template, and add matching CSV columns. Never store prompt/state text or secrets; existing 100k-row prune unchanged.
- **I7 (added):** Per-provider checkbox "Always rank last fallback" under Dynamic Weighting, stored as `duskrouter.dynamicWeighting.lastResortProviders` (sibling of `autoGroupProviders`, only ticked providers eligible). Group membership and `/v1/models` `groupMembers` stay identical; stamp `lastResortProviders` on the live ranking/share event. In `crates/core/src/cache.rs`, partition only the grouped weighted pick so last-resort providers serve after primaries in every group; `tier_cost_winner` / grouped-winner cost scan ignore the flag so actual-cost autorouting still picks a genuinely cheapest last-resort provider. Never zero weights (0.0 means exhausted).
- **I6:** Add caps flag `zdrPrivate` (bool, no schema migration) when parse sees explicit upstream ZDR/privacy field, CommandCode with effective forceZdr, OpenRouter forced ZDR, or local/private base URL (`is_local_or_private_base_url`). Fail closed (false) elsewhere. DecisionRow gets the same derivation (`local-judge` true). Grouped picker rows are `zdrPrivate` only if ALL members are private (group can route to any member). Add `data-zdr-private="1"` on router and judge model options and a "ZDR/private only" checkbox in the router tiers/add-model section and judge pick card; JS hides non-private options while keeping the currently selected option visible and intersecting with provider filtering. No new CSS; no-JS shows all options; checkbox is view-only (no autosave).

## Non-goals
- No changes to canonical `/v1/models` grouped-only shape or `auto.routers` callable slugs.
- No new DB columns/migrations.
- No voice-options UI (separate open decision outside this objective).

## Slices (disjoint ownership)
- **A** `config_store.rs`, `jev.rs`: I2 normalized key, I3 judge reasoning config + body.
- **B** `catalog.rs`, `grouping.rs`, `decision_models.rs`, `api.rs`, `pipeline.rs`, `proxy.rs`, `calibration.rs`: I6 metadata/grouped/API, I5 judge decision + score recording and CSV.
- **C1** `gui.rs`, `templates/*`, `assets/*`: I1 tab/rename, I3 UI reorder + reasoning select, I4 audio callable names.
- **C2** (after C1) `gui.rs`, `templates/*`, `assets/*`: I5 Activity display, I6 checkbox + option flags (uses `caps.zdrPrivate` produced by B), I7 GUI checkbox (with D-server).
- **D-core** `crates/core/src/*`, `crates/core/tests/*`: I7 core ordering predicate + event parse.
- **D-server** (after A+B+C2) `connections.rs`, `config_store.rs`, `adapter.rs`, `proxy.rs`, `pipeline.rs`: I7 config validation + event stamping.

## Verification
RED→GREEN focused tests per slice; full `cargo test --workspace --release -- --test-threads=8`; `node --test crates/server/assets/*.test.cjs` (16+); one bundled Docker build, `/data` backup + rollback tag, deploy `duskrouter` only, live read-only checks against the 6 reported symptoms.
