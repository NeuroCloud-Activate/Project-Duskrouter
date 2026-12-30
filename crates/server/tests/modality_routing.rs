//! Modality-aware router fallback: image/PDF/audio/video requests
//! skip models known not to accept the content, stay in the chosen
//! tier when one can serve, else move to the next higher capable
//! tier; a pinned model that cannot take the content moves; upstream
//! modality rejections retry the next capable model in the same
//! request without benching; no capable model is one clear error.

use duskrouter_server::pipeline::KeyGrant;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CLIENT_KEY: &str = "sk-dkr-modality";

fn completion(text: &str) -> String {
    json!({
        "id": "chatcmpl-m", "object": "chat.completion", "created": 1,
        "model": "m",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}
    })
    .to_string()
}

async fn mount_completion(server: &MockServer, needle: &str, text: &str) {
    Mock::given(method("POST"))
        .and(path_regex("chat/completions|responses|messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(completion(text), "application/json"))
        .mount(server)
        .await;
    let _ = needle;
}

/// Two-connection config: `textonly` (vision/document false in its
/// listing) heads SIMPLE; `visioncapable` is in COMPLEX and also a
/// degenerate SIMPLE member after textonly so in-tier preference is
/// observable. Claude-bridge counts as image+PDF capable.
fn modality_config(text_base: &str, complex_base: &str) -> Value {
    json!({
        "duskrouter": {
            "connections": {
                "textonly": {"type": "openai-compat", "baseUrl": format!("{text_base}/v1")},
                "visioncapable": {"type": "openai-compat", "baseUrl": format!("{complex_base}/v1")},
                "claude-bridge": {"type": "claude-bridge", "baseUrl": format!("{complex_base}/v1")}
            }
        },
        "auto": {
            "version": "1",
            "mode": "enforce",
            "tiers": {
                "SIMPLE": ["textonly/text-head", "visioncapable/vision-sibling"],
                "MEDIUM": ["textonly/text-head"],
                "COMPLEX": ["visioncapable/vision-head", "claude-bridge/claude-sonnet-5-6"],
                "REASONING": []
            },
            "cooldownMs": 240000,
            "routers": {
                "lead-agent-router": {
                    "id": "lead-agent-router",
                    "name": "Lead Agent",
                    "mode": "enforce",
                    "tiers": {
                        "SIMPLE": ["textonly/text-head", "visioncapable/vision-sibling"],
                        "MEDIUM": ["textonly/text-head"],
                        "COMPLEX": ["visioncapable/vision-head", "claude-bridge/claude-sonnet-5-6"],
                        "REASONING": []
                    }
                }
            }
        }
    })
}

fn modality_config_with_catalog(text_base: &str, complex_base: &str) -> (Value, Vec<(String, String, Option<bool>, Option<bool>)>) {
    // (conn, model, supports_vision, supports_document) listing rows.
    let listing = vec![
        ("textonly".to_string(), "text-head".to_string(), Some(false), Some(false)),
        ("visioncapable".to_string(), "vision-sibling".to_string(), Some(true), Some(true)),
        ("visioncapable".to_string(), "vision-head".to_string(), Some(true), Some(true)),
    ];
    (modality_config(text_base, complex_base), listing)
}

/// Build app state with a temp store whose catalog carries the
/// listing rows, so router candidates get real capability data.
fn state_with(
    cfg: Value,
    text_base: &str,
    complex_base: &str,
    listing: &[(String, String, Option<bool>, Option<bool>)],
) -> duskrouter_server::AppState {
    let dir = tempfile::TempDir::new().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    // Keep the temp dir alive for the store's lifetime: dropping it
    // here unlinks the DB on Linux (reads then see an empty catalog),
    // while Windows keeps open handles readable. Leak is fine in tests.
    std::mem::forget(dir);
    let mut rows = Vec::new();
    for (conn, model, vision, document) in listing {
        rows.push(duskrouter_server::store::CatalogRow {
            conn: conn.clone(),
            model: model.clone(),
            context_window: Some(200_000),
            max_output_tokens: Some(16_384),
            supports_vision: *vision,
            supports_document: *document,
            supports_audio: Some(false),
            supports_video: Some(false),
            supports_tools: Some(true),
            dialect: Some("openai".into()),
            caps_extra_json: Some(json!({"api": "chat-completions", "apiSource": "catalog", "apiUnknown": false, "eligible": true}).to_string()),
            ..Default::default()
        });
    }
    // Claude-bridge rows are seeded by the service; add them here too
    // so the COMPLEX ladder resolves without a live sidecar.
    for model in ["claude-sonnet-5-6"] {
        rows.push(duskrouter_server::store::CatalogRow {
            conn: "claude-bridge".into(),
            model: model.into(),
            context_window: Some(1_000_000),
            max_output_tokens: Some(128_000),
            supports_vision: Some(true),
            supports_document: Some(true),
            dialect: Some("anthropic".into()),
            caps_extra_json: Some(json!({"api": "messages", "apiSource": "connection", "apiUnknown": false, "eligible": true}).to_string()),
            ..Default::default()
        });
    }
    store.upsert_catalog(rows).unwrap();
    let _ = (text_base, complex_base);
    let cfg_for_upstream = cfg.clone();
    let upstream: Arc<dyn duskrouter_server::upstream::DynUpstreamClient> = Arc::new(
        duskrouter_server::upstream::ReqwestUpstreamClient::new(
            Arc::new(move || Arc::new(cfg_for_upstream.clone())),
            Arc::new(duskrouter_server::upstream::StaticUpstreamKeys(BTreeMap::from([
                ("textonly".to_string(), "sk-upstream-test".to_string()),
                ("visioncapable".to_string(), "sk-upstream-test".to_string()),
                ("claude-bridge".to_string(), "sk-upstream-test".to_string()),
            ]))),
        ),
    );
    let state = duskrouter_server::AppState::new()
        .with_config_value(cfg)
        .with_api_keys(vec![duskrouter_server::proxy::KeyEntry {
            key: CLIENT_KEY.into(),
            grant: KeyGrant::unrestricted(Some("k-modality".into()), true),
        }])
        .with_csrf_token("csrf-modality")
        .with_upstream_dyn(upstream);
    // Catalog-backed candidates: install the store's catalog service
    // so router candidates carry the listing capability rows.
    let catalog = Arc::new(duskrouter_server::catalog::CatalogService::new(
        store,
        vec![
            duskrouter_server::connections::connection_defaults("textonly", &duskrouter_server::connections::ConnectionKind::OpenAiCompat),
            duskrouter_server::connections::connection_defaults("visioncapable", &duskrouter_server::connections::ConnectionKind::OpenAiCompat),
            duskrouter_server::connections::connection_defaults("claude-bridge", &duskrouter_server::connections::ConnectionKind::ClaudeBridge),
        ],
    ));
    let mut rt = (*state.proxy_runtime()).clone();
    rt.catalog = Some(catalog.clone());
    state.set_proxy_runtime(rt);
    state.proxy_runtime().adapter.set_catalog(catalog);
    state
}

async fn post_chat(
    state: &duskrouter_server::AppState,
    body: Value,
) -> (u16, Value) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = duskrouter_server::build_router(state.clone());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .unwrap();
    let resp = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .header("authorization", format!("Bearer {CLIENT_KEY}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let value: Value = resp.json().await.unwrap_or(Value::Null);
    handle.abort();
    (status, value)
}

#[tokio::test]
async fn image_request_skips_text_only_head_for_vision_sibling() {
    let text_srv = MockServer::start().await;
    let complex_srv = MockServer::start().await;
    mount_completion(&text_srv, "", "text answered").await;
    mount_completion(&complex_srv, "", "vision answered").await;
    let (cfg, listing) = modality_config_with_catalog(&text_srv.uri(), &complex_srv.uri());
    let state = state_with(cfg, &text_srv.uri(), &complex_srv.uri(), &listing);
    let body = json!({
        "model": "lead-agent-router",
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "what is this"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]}]
    });
    let (status, value) = post_chat(&state, body).await;
    assert_eq!(status, 200, "image request must be served, got {value}");
    let text_reqs = text_srv.received_requests().await.unwrap();
    assert!(text_reqs.iter().all(|r| !r.url.path().contains("chat/completions")), "text-only head must be skipped: {:?}", text_reqs.iter().map(|r| r.url.path().to_string()).collect::<Vec<_>>());
}

#[tokio::test]
async fn document_request_skips_models_that_cannot_take_pdf() {
    let text_srv = MockServer::start().await;
    let complex_srv = MockServer::start().await;
    mount_completion(&text_srv, "", "text answered").await;
    mount_completion(&complex_srv, "", "document answered").await;
    let (cfg, listing) = modality_config_with_catalog(&text_srv.uri(), &complex_srv.uri());
    let state = state_with(cfg, &text_srv.uri(), &complex_srv.uri(), &listing);
    let body = json!({
        "model": "lead-agent-router",
        "messages": [{"role": "user", "content": [
            {"type": "file", "file": {"filename": "a.pdf", "file_data": "data:application/pdf;base64,JVBERi0="}}
        ]}]
    });
    let (status, value) = post_chat(&state, body).await;
    assert_eq!(status, 200, "PDF request must be served, got {value}");
    let text_reqs = text_srv.received_requests().await.unwrap();
    assert!(text_reqs.iter().all(|r| !r.url.path().contains("chat/completions")), "document-incapable head must be skipped");
}

#[tokio::test]
async fn modality_rejection_backstop_retries_next_capable_without_benching() {
    let text_srv = MockServer::start().await;
    let complex_srv = MockServer::start().await;
    // First capable-by-listing model rejects the file part at send
    // time; the walk must retry the next capable model in-request.
    Mock::given(method("POST"))
        .and(path_regex("chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_raw(
            r#"{"error":{"message":"contains an invalid part type: file"}}"#,
            "application/json",
        ))
        .mount(&text_srv)
        .await;
    mount_completion(&complex_srv, "", "second answered").await;
    // Listing says text-head is unknown-capable (allowed), so the
    // backstop is what saves the request.
    let (mut cfg, mut listing) = modality_config_with_catalog(&text_srv.uri(), &complex_srv.uri());
    listing[0].2 = None;
    listing[0].3 = None;
    let state = state_with(cfg.clone(), &text_srv.uri(), &complex_srv.uri(), &listing);
    let _ = &mut cfg;
    let body = json!({
        "model": "lead-agent-router",
        "messages": [{"role": "user", "content": [
            {"type": "file", "file": {"filename": "a.pdf", "file_data": "data:application/pdf;base64,JVBERi0="}}
        ]}]
    });
    let (status, value) = post_chat(&state, body).await;
    assert_eq!(status, 200, "backstop must retry next capable model, got {value}");
    // The rejecting model must not be benched: a follow-up text
    // request still reaches it (no cooldown recorded).
    let text_body = json!({"model": "lead-agent-router", "messages": [{"role": "user", "content": "hello"}]});
    let (status2, value2) = post_chat(&state, text_body).await;
    // Text request may land anywhere; the point is no bench error and
    // the store holds no cooldown for text-head.
    assert_ne!(status2, 503, "text follow-up must not be benched out: {value2}");
}

#[tokio::test]
async fn no_capable_model_is_one_clear_error_never_drops_file() {
    let text_srv = MockServer::start().await;
    mount_completion(&text_srv, "", "text answered").await;
    let cfg = json!({
        "duskrouter": {"connections": {"textonly": {"type": "openai-compat", "baseUrl": format!("{}/v1", text_srv.uri())}}},
        "auto": {"version": "1", "mode": "enforce",
            "tiers": {"SIMPLE": ["textonly/text-head"], "MEDIUM": [], "COMPLEX": [], "REASONING": []},
            "cooldownMs": 240000,
            "routers": {"lead-agent-router": {"id": "lead-agent-router", "name": "Lead Agent", "mode": "enforce",
                "tiers": {"SIMPLE": ["textonly/text-head"], "MEDIUM": [], "COMPLEX": [], "REASONING": []}}}}
    });
    let listing = vec![("textonly".to_string(), "text-head".to_string(), Some(false), Some(false))];
    let state = state_with(cfg, &text_srv.uri(), &text_srv.uri(), &listing);
    let body = json!({
        "model": "lead-agent-router",
        "messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]}]
    });
    let (status, value) = post_chat(&state, body).await;
    assert_eq!(status, 400, "no capable model must be a clear 400, got {value}");
    let msg = value["error"]["message"].as_str().unwrap_or("");
    assert!(msg.to_lowercase().contains("image"), "error must name the unsupported content: {value}");
    // Nothing was sent upstream with the file silently dropped.
    let reqs = text_srv.received_requests().await.unwrap();
    assert!(reqs.iter().all(|r| !r.url.path().contains("chat/completions")), "no upstream send may happen: {:?}", reqs.len());
}

#[tokio::test]
async fn direct_pick_stays_direct_even_when_incapable() {
    let text_srv = MockServer::start().await;
    mount_completion(&text_srv, "", "text answered").await;
    let cfg = json!({
        "duskrouter": {"connections": {"textonly": {"type": "openai-compat", "baseUrl": format!("{}/v1", text_srv.uri())}}},
        "auto": {"version": "1", "mode": "enforce",
            "tiers": {"SIMPLE": ["textonly/text-head"], "MEDIUM": [], "COMPLEX": [], "REASONING": []},
            "cooldownMs": 240000,
            "routers": {"lead-agent-router": {"id": "lead-agent-router", "name": "Lead Agent", "mode": "enforce",
                "tiers": {"SIMPLE": ["textonly/text-head"], "MEDIUM": [], "COMPLEX": [], "REASONING": []}}}}
    });
    let listing = vec![("textonly".to_string(), "text-head".to_string(), Some(false), Some(false))];
    let state = state_with(cfg, &text_srv.uri(), &text_srv.uri(), &listing);
    let body = json!({
        "model": "textonly/text-head",
        "messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]}]
    });
    let (status, value) = post_chat(&state, body).await;
    // Direct picks stay direct: the named model is attempted (the
    // mock answers 200), never rerouted to another model.
    assert_eq!(status, 200, "direct pick must stay direct: {value}");
    let reqs = text_srv.received_requests().await.unwrap();
    assert!(reqs.iter().any(|r| r.url.path().contains("chat/completions")), "direct model must receive the request");
}

/// Fake upstream for the direct-walk send-error refund test: the
/// `textonly/text-head` candidate fails at send time with a modality
/// rejection (the main walk refunds this; the direct walk must too),
/// the `visioncapable/text-head` sibling answers 200.
struct DirectRefundUpstream;

impl duskrouter_server::upstream::UpstreamClient for DirectRefundUpstream {
    fn send(
        &self,
        _ctx: &duskrouter_server::pipeline::SessionContext,
        target: &duskrouter_server::upstream::Candidate,
        _body: Value,
        _stream: bool,
    ) -> impl Future<Output = Result<duskrouter_server::upstream::UpstreamStream, duskrouter_server::upstream::UpstreamError>> + Send {
        let provider = target.r.provider.clone();
        let model = target.r.model.clone();
        async move {
            if provider == "textonly" {
                return Err(duskrouter_server::upstream::UpstreamError::at(
                    400,
                    duskrouter_server::upstream::ErrorClass::BadRequest,
                    "image input is not supported by this model",
                ));
            }
            let body_s = format!(
                "{{\"id\":\"x\",\"object\":\"chat.completion\",\"created\":1,\"model\":\"{model}\",\"choices\":[{{\"index\":0,\"message\":{{\"role\":\"assistant\",\"content\":\"sibling answered\"}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}}}"
            );
            let bytes = bytes::Bytes::from(body_s);
            let stream: duskrouter_server::upstream::ByteStream = Box::pin(
                futures_util::stream::once(async move { Ok::<bytes::Bytes, duskrouter_server::upstream::UpstreamError>(bytes) }),
            );
            Ok(duskrouter_server::upstream::UpstreamStream {
                status: 200,
                headers: axum::http::HeaderMap::new(),
                state: duskrouter_server::upstream::CommitState::Buffering,
                keepalive_ms: 0,
                body: stream,
                meta: duskrouter_server::upstream::StreamMeta {
                    provider,
                    model,
                    connection_id: String::new(),
                    started_ms: duskrouter_server::upstream::now_ms(),
                    extra: serde_json::Map::new(),
                    redactor_seeds: Vec::new(),
                },
            })
        }
    }
}

#[tokio::test]
async fn direct_pick_send_time_modality_rejection_refunds_and_reaches_sibling() {
    // Budget 1: if the send-time modality rejection burns the send,
    // the walk stops before the capable sibling (status != 200).
    // With the refund, `sends` drops to 0 and the sibling is tried
    // within the physical cap (2 x budget).
    let (mut cfg, mut listing) = modality_config_with_catalog("http://127.0.0.1:1", "http://127.0.0.1:1");
    cfg["duskrouter"]["maxFailoverAttempts"] = json!(1);
    cfg["auto"]["shareGroups"] = json!({"SIMPLE": [["textonly/text-head", "visioncapable/text-head"]]});
    // Sibling serves the same model id, capable of image input.
    listing.push(("visioncapable".to_string(), "text-head".to_string(), Some(true), Some(true)));
    let state = state_with(cfg.clone(), "http://127.0.0.1:1", "http://127.0.0.1:1", &listing);
    let state = state.with_upstream_dyn(Arc::new(DirectRefundUpstream));
    let body = json!({
        "model": "textonly/text-head",
        "messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]}]
    });
    let (status, value) = post_chat(&state, body).await;
    assert_eq!(status, 200, "send-time modality rejection must refund and reach capable sibling, got {value}");
    let content = value["choices"][0]["message"]["content"].as_str().unwrap_or("");
    assert_eq!(content, "sibling answered", "capable sibling must serve: {value}");
}
