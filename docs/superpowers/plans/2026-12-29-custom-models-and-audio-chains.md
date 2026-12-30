# Custom Endpoint Models + Audio Chain Fixes Plan

**Spec:** `docs/superpowers/specs/2026-12-29-custom-endpoint-models-design.md`

## Slice A — Catalog + config (`catalog.rs`, `config_store.rs`)

1. Custom endpoint declared models: read optional `duskrouter.connections.<id>.models` (array of non-empty strings, also accept comma/newline string) for `type=custom` connections. On refresh, seed one `CatalogRow` per declared model with `caps_extra_json = {"api": api, "apiSource":"config","eligible":true}` where `api` is `"embeddings"` when the model id contains `"embedding"` (e.g. `embeddinggemma-2` on `http://192.168.1.10:8005/v1`) else `"chat-completions"`; merge with discovered `/models` rows so a 404 never wipes declared models, and editing the list replaces stale declared rows while `baseUrl`/key stay unchanged.
2. Audio capability kind: at catalog parse (`parse_models_payload_entries` ~:2456), derive `caps.audioKind` = `"transcription"` when `supported_endpoints` includes `/v1/audio/transcriptions` or id matches transcribe/whisper/scribe; `"speech"` when `/v1/audio/speech` or id contains `tts` or ElevenLabs non-scribe row; otherwise omit. Chat models with `supportsAudio` input modality get no audioKind.

## Slice B — GUI + templates + assets (`gui.rs`, `templates/providers.html`, `templates/wizard.html`, `templates/routers_audio.html`, `assets/app.js`, tests)

1. Providers settings form: when `p.base_url_is_custom`, show "Models served" text input seeded from `p.declared_models` (comma-separated); POST `/gui/providers/update` parses into `duskrouter.connections.<id>.models` array without touching `baseUrl`, `type`, `plan`, key. Wizard step 2 custom kind: same field when adding a custom endpoint, saved into the new connection entry.
2. Audio chains: remove "Custom ref" input + "Add custom" button and their `wireAudioChains` handler from both transcription and speech cards (`templates/routers_audio.html:18,37`, `app.js:955-956,1051-1071`, `gui.rs:5007-5008,13821-13822`); keep handler validation for API callers.
3. Audio model options: `build_routers_audio` (`gui.rs:13833-13863`) renders per-card options from own-mode chain refs + catalog rows whose `caps.audioKind` matches the card (`transcription` vs `speech`), excluding chat APIs; drop `supportsAudio` as sufficient. Update tests pinning the old shared list (`gui.rs:18361/18407`, `assets/audio-wiring.test.cjs` T2, `failover.test.cjs` custom-ref cases).

## Contracts
- `caps_extra_json` key `audioKind`: `"transcription"` | `"speech"` | absent.
- `duskrouter.connections.<id>.models`: array of model name strings.
- Bare grouped keys remain the only GUI model options; canonical `/v1/models` unchanged.

## Already done in this batch
- `app.js` `renumberLines`: recompute ↑/↓ `disabled` after move (T13 RED→GREEN).
- `gui.rs` `seed_provider_warning`: skip empty provider cells (in flight).
- `templates/routers.html`: removed "Group by model" button.

## Verification
RED→GREEN focused tests per slice; full `cargo test --workspace --release -- --test-threads=8`, `node --test crates/server/assets/*.test.cjs`, Docker build, one bundled deployment with live read-only checks (wizard/providers declared models, grouped picker "Swift", audio per-card options, no Custom ref banner, no empty warning, arrows after move).
