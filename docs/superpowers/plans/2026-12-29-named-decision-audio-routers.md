# Named Decision / Transcription / Speech Routers — Implementation Plan

**Spec:** `docs/superpowers/specs/2026-12-29-named-decision-audio-routers-design.md`

## Slice N1 — Config + validation (`config_store.rs`, `decision_models.rs`)
1. Parse/validate `duskrouter.routers.<key>`: slug key (`is_valid_router_key`), `kind ∈ {decision, transcription, speech}`, ordered `chain` of parseable refs (audio `AudioRef::parse`), optional `judge` block for decision (≤8 fallbacks); reject duplicates with `auto.routers`, `duskrouter.routers`, reserved slugs (`auto`, `systemone`, `judge`, `duskrouter-judge`).
2. Helper `materialize_jev_router(doc, key)` that copies `duskrouter.routers.<key>.judge` into `duskrouter.jev*` singletons and sets `duskrouter.jevRouterKey`; keep `active_judge()` and existing runtime paths unchanged.
3. Tests: bad kind/slug/chain/fallback counts rejected; legacy-only config unchanged; materialize flips `active_judge` and clears stale track.

## Slice N2 — GUI + templates + assets (`gui.rs`, `templates/routers_decisions.html`, `templates/routers_audio.html`, `assets/app.js`, tests)
1. "Add router" per tab → `POST /gui/routers/router-new` (slugify, validate, dup/reserved check) creating `duskrouter.routers.<key>` with `kind` from tab, seeded with current default chain/judge when creating the first decision/audio router.
2. Generalize audio card rendering from two fixed cards to `Vec<AudioChainCardView>` (one per named transcription/speech router plus legacy default cards when no named ones exist); each card shows callable `<code>{{ key }}</code>` and ordered chain autosave.
3. Decision tab: render named decision router cards with callable model name, judge settings, fallback list, and "Set as judge" button **only when >1 decision router exists** and row ≠ current judge → `POST /gui/routers/router-set-judge` (CSRF + `config_revision` stale guard, calls `materialize_jev_router` + `reset_jev_track`). Keep existing active-judge picker working for legacy-only config.
4. No new CSS; reuse `.disclosure`, `.muted`, existing card/form classes; preserve all pinned copy/DOM assertions.

## Slice N3 — Runtime dispatch + listing (`systemone.rs`, `audio.rs`, `lib.rs`? no new route)
1. `systemone.rs`: `POST /v1/systemone` with `model == <decision router key>` uses that router's judge target/fallback walk; aliases/empty still resolve to active judge. Append named decision router objects (`api:"systemone"`) to `GET /v1/models` alongside current judge listing.
2. `audio.rs`: `/v1/audio/transcriptions` and `/v1/audio/speech` with `model == <named slug>` resolve that router's chain before pinned `conn/model` and before legacy `duskrouter.audio` fallback.
3. Engine fingerprint covers `duskrouter.routers` (lib.rs) so config changes refresh runtime.

## Verification
Focused RED→GREEN per slice; full `cargo test --workspace --release -- --test-threads=8`, `node --test crates/server/assets/*.test.cjs`, Docker build, bundled deploy with live read-only checks (tabs render Add router buttons + callable names, Set as judge condition, `/v1/models` decision router listing, legacy chains intact).
