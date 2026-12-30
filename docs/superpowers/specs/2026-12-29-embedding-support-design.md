# Embedding Model Support — Design

## Intent
DuskRouter should accept embedding requests itself (`POST /v1/embeddings`) with the same auth, grouped model resolution, intra-group failover, and upstream forwarding it provides for chat and audio, and should expose embedding models in their own UI section so they never pollute chat tiers or speech chains.

## Ground
- Live endpoint `http://192.168.2.11:8005/v1` lists `embeddinggemma-2`; `POST /v1/embeddings` with `{"model":"embeddinggemma-2","input":"hello"}` returns 768-dim vectors.
- `lib.rs:934-935` mounts only `/v1/audio/transcriptions` and `/v1/audio/speech`; no `/v1/embeddings` route.
- `catalog.rs:2122` `known_api` recognizes chat/responses/messages only; `supported_endpoint_api` (:2138) ignores `/v1/embeddings`; `proxy.rs:2668` skips unknown-api/embedding entries in the failover walk; `gui.rs:6697` filters embedding ids out of chat pickers.
- `audio.rs` is the closest existing pattern for a dedicated non-chat route and UI section.

## Approach (Option 1 — full support)
1. **Route:** `POST /v1/embeddings` → new `embeddings.rs` handler mounted in `lib.rs`. Reuse the API-key auth gate, grouped model resolution (`pipeline` / `grouped_members`), and `failover::candidate_eligible`; forward to `{baseUrl}/embeddings` with the concrete provider/model in `model` and all other request fields (`input`, `dimensions`, `encoding_format`, …) verbatim; return the upstream response (including usage). In-group failover on exhaustion/error follows the existing direct-group candidate order.
2. **Catalog:** recognize `embeddings` as a known API in `known_api` and map `/v1/embeddings` in `supported_endpoint_api`; store `api="embeddings"` on such rows so `direct_row_ok` accepts them. Keep them excluded from chat/tier pickers (`wizard_step3_chat_ok`, `gui.rs` chat filter), and tag them in canonical `/v1/models` capability metadata where grouped entries are emitted.
3. **Custom endpoint config:** the embedding host is `http://192.168.2.11:8005/v1` (private LAN, so auto-group ticked by default), serving `embeddinggemma-2` (768-dim). Configure it as a custom endpoint with `models: ["embeddinggemma-2"]` via wizard step 2 / Providers settings. Because that host's `/v1/models` entry carries no `api` or `supported_endpoints` metadata, catalog seeding/parse infers `api="embeddings"` for custom-endpoint models whose id contains `embedding` (otherwise `chat-completions`), so `/v1/embeddings` uses the embeddings dialect and the chat picker keeps excluding it.
4. **GUI:** a dedicated Embeddings section (separate from chat tier cards and audio chains) showing saved embedding model option(s) and a combobox restricted to embedding-capable catalog rows; no "Custom ref" field.

## Non-goals
- No change to chat tier cost/exhaustion ordering or Savings calculations.
- No embedding pricing heuristics (unknown prices stay unknown, never $0).
- No embedding calls through `/v1/chat/completions`.

## Verification
- Wiremock tests: unauthenticated 401 neutral; `embeddinggemma-2` resolves to declared custom connection and forwards `input`/`dimensions` verbatim; exhaustion/error fails over to another provider serving the same model in the group; upstream error surfaced honestly.
- Catalog tests: `/v1/embeddings` in `supported_endpoints` yields `api="embeddings"`; embedding rows excluded from chat picker options and included in embedding options.
- GUI tests: Embeddings section renders embedding rows only; canonical `/v1/models` keeps grouped shape.
- Live smoke after deploy (read-only): `/v1/embeddings` through DuskRouter using a valid key returns 768-dim vector for `embeddinggemma-2` (requires an existing API key; otherwise deploy-time health + tests only).
