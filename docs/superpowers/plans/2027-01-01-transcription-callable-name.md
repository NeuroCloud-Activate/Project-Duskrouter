# Custom Transcription Callable Name Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let the legacy Transcription chain advertise and answer to an optional custom callable model name stored in `duskrouter.audio.transcriptionName`, defaulting to the first model's bare name when unset.

**Architecture:** One shared helper in `audio.rs` computes the callable name; config validation bounds the new key; `resolve_candidates` recognizes it; the GUI card exposes a text input and saves/clears it through the existing `audio-chains` autosave POST.

**Tech Stack:** Rust (axum/serde_json), Askama templates, vanilla JS autosave.

**Spec:** `docs/superpowers/specs/2027-01-01-transcription-callable-name-design.md`

## Global Constraints
- `duskrouter.audio.transcription`, `.speech`, `.repair` remain arrays of refs; the override is an additive sibling key.
- Empty/absent override preserves today's default: bare tail after last `/` of the first chain ref.
- Pinned `connection/model` refs and named routers keep precedence over the legacy chain.
- No new dependencies; no changes to `assets/app.js` (autosave already serializes named form fields).

## Review Focus
- Blank input clears the override and restores the first-model default (test: GUI save with empty `transcription_name`).
- Collision with a named router slug or a reserved key must be rejected on save so the custom name cannot be shadowed at runtime (test: config validation).
- Custom name containing `/` or whitespace must be rejected so it cannot be mistaken for a pinned ref (test: config validation + POST).
- Custom name stays stable when the chain is reordered (test: `transcription_callable_name` + `resolve_candidates`).
- Existing configs with no override behave identically (test: default-name test).

---

### Task 1: Config validation and runtime resolution

**Files:**
- Modify: `crates/server/src/audio.rs` (around `:132-199` and its `#[cfg(test)] mod tests`)
- Modify: `crates/server/src/config_store.rs` (around `:3130-3160` and its `#[cfg(test)] mod tests`)

**Interfaces:**
- Produces: `pub(crate) fn transcription_callable_name(config: &serde_json::Value) -> String` in `audio.rs` — returns trimmed `duskrouter.audio.transcriptionName` when non-empty, else the bare tail after the last `/` of the first `duskrouter.audio.transcription` ref (empty string when the chain is empty and no override is set).
- Produces: `pub(crate) fn valid_audio_callable_name(config: &serde_json::Value, name: &str) -> bool` in `config_store.rs` (or equivalent shared predicate used by both config validation and the GUI POST) — true for non-empty trimmed `name` with no `/` or whitespace, not in `RESERVED_ROUTER_KEYS`, and not equal (case-insensitive) to any `duskrouter.routers` key.

- [ ] **Step 1: Write failing tests**
  - In `audio.rs` tests: `transcription_callable_name_uses_override_or_first_ref` asserting override wins over reordering, blank/absent falls back to the first ref's tail, empty chain with no override gives `""`; and `custom_transcription_name_resolves_legacy_chain` calling `resolve_candidates(&cfg, "transcription", "dictation-local")` on a config with override `"dictation-local"` and chain `["a/whisper", "b/scribe"]`, asserting two unpinned candidates in chain order (and that a pinned `a/whisper` still wins).
  - In `config_store.rs` tests: `audio_transcription_name_validation` asserting `validate_duskrouter(&build_runtime(&doc))` accepts a valid override, rejects `"x/y"`, `"a b"`, empty string, a reserved key, and a name colliding with a `duskrouter.routers` key, and accepts configs with no override.

- [ ] **Step 2: Run the tests to confirm they fail**
  Run: `cargo test -p duskrouter-server --lib transcription_callable_name` and `cargo test -p duskrouter-server --lib audio_transcription_name_validation`
  Expected: FAIL (missing helper / unexpected `resolve_candidates` result).

- [ ] **Step 3: Implement minimal code**
  - Add `transcription_callable_name` in `audio.rs` (shared default rule moved from `gui.rs:16340`), and in `resolve_candidates` recognize an exact match (case-insensitive, optional `duskrouter/` prefix stripped) of the configured override for `"transcription"` after the pinned and named-router checks, returning the legacy chain with `pinned = false`.
  - In `config_store.rs` inside the `/duskrouter/audio` validation block (`:3130`), validate optional `transcriptionName` with the shared predicate; expose the predicate `pub(crate)` for the GUI POST.

- [ ] **Step 4: Run the tests to confirm they pass**
  Run: `cargo test -p duskrouter-server --lib transcription_callable_name` and `cargo test -p duskrouter-server --lib audio_transcription_name_validation`
  Expected: PASS.

### Task 2: GUI input, display, and save

**Files:**
- Modify: `crates/server/src/gui.rs` (`:16302-16353` `make_card` / `make_named_card`, `:15204-15322` `routers_audio_chains_post`, `#[cfg(test)] mod tests`)
- Modify: `crates/server/templates/routers_audio.html` (`:31-48` legacy Transcription card)

**Interfaces:**
- Consumes: `crate::audio::transcription_callable_name(config)` and `crate::config_store::valid_audio_callable_name(config, name)` from Task 1.

- [ ] **Step 1: Write failing GUI tests**
  - `transcription_card_shows_custom_callable_name`: render the Audio tab with `duskrouter.audio.transcriptionName = "dictation-local"` and a different first ref; assert `<code>dictation-local</code>` and the `name="transcription_name"` input with that value appear, and no `<code>mai-transcribe-2.5</code>` callable line remains.
  - `transcription_name_save_and_clear`: POST `/gui/routers/audio-chains` (legacy `audio_mode=transcription`) with `transcription_name=dictation-local`; assert config has `duskrouter.audio.transcriptionName == "dictation-local"` and chain unchanged. POST again with `transcription_name=""`; assert the key is removed and the first-model default is restored. POST with `transcription_name="bad/name"`; assert 422 and config unchanged.

- [ ] **Step 2: Run the tests to confirm they fail**
  Run: `cargo test -p duskrouter-server --lib transcription_card_shows_custom_callable_name` and `cargo test -p duskrouter-server --lib transcription_name_save_and_clear`
  Expected: FAIL.

- [ ] **Step 3: Implement minimal code**
  - In `make_card`, set `callable_name` from `transcription_callable_name(config)` for the legacy transcription card (keep the existing first-ref tail for speech, or use the same helper generalized to the mode key if trivial); named cards continue to display `router_key`.
  - In `routers_audio_chains_post`, when `named_key.is_empty() && mode == "transcription"`, read `transcription_name`; on non-empty trimmed value validate with `valid_audio_callable_name(&doc, &name)` (reject 422 on failure) and set `doc["duskrouter"]["audio"]["transcriptionName"]`; on empty value remove the key.
  - In `routers_audio.html` legacy Transcription form, add a labeled `<input name="transcription_name" type="text" ... value="{{ transcription_card.callable_name }}">` above the chain list.

- [ ] **Step 4: Run the tests to confirm they pass**
  Run: `cargo test -p duskrouter-server --lib transcription_card_shows_custom_callable_name`, `cargo test -p duskrouter-server --lib transcription_name_save_and_clear`
  Expected: PASS.

- [ ] **Step 5: Full verification**
  Run: `cargo test -p duskrouter-server --lib`, `cargo test -p duskrouter-server --test audio_routing`, `node --test crates/server/assets/*.test.cjs`
  Expected: all pass with no regressions.
