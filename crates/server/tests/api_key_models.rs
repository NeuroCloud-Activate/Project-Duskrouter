//! Per-API-key model allowlists (12-28): a key may carry an optional
//! list of router names and direct model refs it may use. Empty = every
//! model, exactly as before. Restricted keys get a clear 403 anywhere
//! else, and /v1/models for the key hides everything not allowed.
//!
//! Offline only: wiremock upstreams + dummy keys. No live calls.

use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer};

fn chat_config(mock_uri: &str) -> Value {
    json!({
        "duskrouter": {
            "connections": {
                "testconn": {"type": "openai-compat", "baseUrl": mock_uri},
            },
            "maxFailoverAttempts": 1,
            "firstChunkTimeoutMs": 60000,
        },
        "auto": {
            "mode": "shadow",
            "tiers": {
                "SIMPLE": ["testconn/model-a"],
                "MEDIUM": ["testconn/model-b"],
                "COMPLEX": [], "REASONING": []
            },
            "routers": {
                "fast-cheap": {"tiers": {"SIMPLE": ["testconn/model-b"], "MEDIUM": [], "COMPLEX": [], "REASONING": []}},
                "slow-expensive": {"tiers": {"SIMPLE": ["testconn/model-a"], "MEDIUM": [], "COMPLEX": [], "REASONING": []}}
            }
        }
    })
}

async fn chat_mock() -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": "m",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })))
        .mount(&mock)
        .await;
    mock
}

/// State + auth service + virtual keys with/without model limits.
/// Returns (dir, state, master, unrestricted_plain, router_only_plain, model_only_plain).
fn keyed_state(config: Value) -> (tempfile::TempDir, duskrouter_server::AppState, String, String, String, String) {
    let dir = tempfile::TempDir::new().unwrap();
    let state = duskrouter_server::AppState::new().with_data_dir(dir.path().to_path_buf());
    let svc = state.auth_service().unwrap();
    let token = std::fs::read_to_string(dir.path().join("setup-token")).unwrap();
    let master = svc.bootstrap(token.trim(), "admin", "test-password-123").unwrap();
    let ks = svc.keys().clone();
    let (_r, unrestricted) = ks.create_key("open", "Chat", None, None, "daily", "api").unwrap();
    let (_r, router_only) = ks
        .create_key_with_allowed("router-only", "Chat", None, None, "daily", "api", None, Some(vec!["fast-cheap".into()]))
        .unwrap();
    let (_r, model_only) = ks
        .create_key_with_allowed("model-only", "Chat", None, None, "daily", "api", None, Some(vec!["testconn/model-a".into()]))
        .unwrap();
    state.set_config_value(config);
    (dir, state, master, unrestricted, router_only, model_only)
}

async fn spawn(state: duskrouter_server::AppState) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = duskrouter_server::build_router(state);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
    });
    (format!("http://{addr}"), handle)
}

async fn chat_status(cli: &reqwest::Client, base: &str, key: &str, model: &str) -> (u16, Value) {
    let resp = cli
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restricted_key_router_and_model_gates() {
    let mock = chat_mock().await;
    let (_dir, state, _master, unrestricted, router_only, model_only) =
        keyed_state(chat_config(&mock.uri()));
    let (base, handle) = spawn(state).await;
    let cli = reqwest::Client::new();

    // Unrestricted: router works (200 through the mock).
    let (st, _) = chat_status(&cli, &base, &unrestricted, "fast-cheap").await;
    assert_eq!(st, 200, "unrestricted key reaches ticked-able router");

    // Router ticked: the router works and may use its own tier models.
    let (st, _) = chat_status(&cli, &base, &router_only, "fast-cheap").await;
    assert_eq!(st, 200, "ticked router is served by its tier model");

    // Router not ticked: clear 403, nothing served.
    let (st, body) = chat_status(&cli, &base, &router_only, "slow-expensive").await;
    assert_eq!(st, 403, "unticked router must be refused: {body}");
    assert_eq!(body["error"]["code"], "model_not_allowed", "{body}");
    assert_eq!(body["error"]["message"].as_str().unwrap_or_default().contains("slow-expensive"), true, "{body}");

    // Direct model not ticked: 403 for the router-only key.
    let (st, _) = chat_status(&cli, &base, &router_only, "testconn/model-a").await;
    assert_eq!(st, 403, "direct model outside the list must be refused");

    // Direct model ticked: model-only key passes the gate (no catalog
    // rows in this harness, so the walk answers 400 — never 403).
    let (st, _) = chat_status(&cli, &base, &model_only, "testconn/model-a").await;
    assert_ne!(st, 403, "ticked direct model must pass the gate");

    // #variant suffix on a ticked model still passes (same model).
    let (st, _) = chat_status(&cli, &base, &model_only, "testconn/model-a#max").await;
    assert_ne!(st, 403, "#variant of a ticked model must pass the gate");

    // duskrouter/ picker prefix on a ticked router passes too.
    let (st, _) = chat_status(&cli, &base, &router_only, "duskrouter/fast-cheap").await;
    assert_eq!(st, 200, "duskrouter/ prefix of a ticked router must pass");

    // Model-only key may not use the router that merely contains its
    // ticked model: ticking a model does not tick the router.
    let (st, _) = chat_status(&cli, &base, &model_only, "slow-expensive").await;
    assert_eq!(st, 403, "unticked router refused even though a tier model is ticked");

    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn models_listing_hides_disallowed_for_restricted_key() {
    let mock = chat_mock().await;
    let (_dir, state, _master, unrestricted, router_only, _model_only) =
        keyed_state(chat_config(&mock.uri()));
    let (base, handle) = spawn(state).await;
    let cli = reqwest::Client::new();

    let listed = |b: Value| -> Vec<String> {
        b["data"].as_array().map(|a| a.iter().filter_map(|o| o["id"].as_str().map(str::to_string)).collect()).unwrap_or_default()
    };

    let resp = cli.get(format!("{base}/v1/models")).bearer_auth(&router_only).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let ids = listed(resp.json().await.unwrap());
    assert!(ids.iter().any(|i| i == "fast-cheap"), "ticked router listed: {ids:?}");
    assert!(!ids.iter().any(|i| i == "slow-expensive"), "unticked router hidden: {ids:?}");

    // Single-model lookup agrees with the list.
    let resp = cli.get(format!("{base}/v1/models/slow-expensive")).bearer_auth(&router_only).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 404, "hidden model must 404 on lookup");
    let resp = cli.get(format!("{base}/v1/models/fast-cheap")).bearer_auth(&router_only).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200, "ticked model lookup works");

    // Unrestricted key still sees everything (unchanged behaviour).
    let resp = cli.get(format!("{base}/v1/models")).bearer_auth(&unrestricted).send().await.unwrap();
    let ids = listed(resp.json().await.unwrap());
    assert!(ids.iter().any(|i| i == "fast-cheap") && ids.iter().any(|i| i == "slow-expensive"), "unrestricted sees all: {ids:?}");

    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grouped_name_gate_and_member_filter_unit() {
    // Pure gate matrix (no HTTP): grouped tick shapes.
    use duskrouter_server::pipeline::{check_request_model, filter_candidates_for_key, resolve_router};
    use duskrouter_server::upstream::Candidate;
    use autorouter_core_impl::ModelRef;

    let config = json!({
        "duskrouter": {"connections": {
            "aconn": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"},
            "bconn": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"},
        }},
        "auto": {"tiers": {"SIMPLE": ["aconn/shared-model"]}}
    });

    let grant = |allowed: &[&str]| duskrouter_server::pipeline::KeyGrant {
        key_id: Some("k1".into()),
        can_chat: true,
        allowed_models: allowed.iter().map(|s| s.to_string()).collect(),
    };

    let resolved = resolve_router(&config, "shared-model").unwrap();
    assert!(resolved.is_direct && resolved.grouped_key.as_deref() == Some("shared-model"), "grouped resolution: {resolved:?}");

    // Nothing ticked for the group -> refused.
    assert!(check_request_model(&grant(&["aconn/other-model"]), &config, "shared-model", &resolved).is_err());
    // Group name ticked -> allowed.
    assert!(check_request_model(&grant(&["shared-model"]), &config, "shared-model", &resolved).is_ok());
    // One member ticked -> allowed (filter narrows to that member).
    assert!(check_request_model(&grant(&["aconn/shared-model"]), &config, "shared-model", &resolved).is_ok());
    // The bare grouped name with a ticked member ref also passes (the
    // member tick narrows the group; the request itself is allowed).
    assert!(check_request_model(&grant(&["aconn/shared-model"]), &config, "shared-model", &resolved).is_ok());

    // Candidate-level belt: grouped candidates keep only ticked members.
    let cand = |p: &str| Candidate {
        r: ModelRef { provider: p.into(), model: "shared-model".into(), variant: None, cost_per_1k: None },
        ..Default::default()
    };
    let cands = vec![cand("aconn"), cand("bconn")];
    let kept = filter_candidates_for_key(&grant(&["aconn/shared-model"]), &config, &resolved, cands.clone());
    assert_eq!(kept.len(), 1, "only the ticked member survives");
    assert_eq!(kept[0].r.provider, "aconn");
    let kept = filter_candidates_for_key(&grant(&["shared-model"]), &config, &resolved, cands);
    assert_eq!(kept.len(), 2, "group tick keeps the whole group");
    // Router tick: candidates inside the ticked router's tiers survive,
    // one from another provider with a different model does not.
    let router_cfg = json!({
        "duskrouter": {"connections": {
            "aconn": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"},
            "bconn": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9/v1"},
        }},
        "auto": {"routers": {"fast-cheap": {"tiers": {"SIMPLE": ["aconn/shared-model", "bconn/shared-model"]}}}}
    });
    let resolved3 = resolve_router(&router_cfg, "fast-cheap").unwrap();
    let kept = filter_candidates_for_key(&grant(&["fast-cheap"]), &router_cfg, &resolved3, vec![cand("aconn"), cand("bconn")]);
    assert_eq!(kept.len(), 2, "ticked router serves its tier models on either provider");
    assert!(check_request_model(&grant(&[]), &router_cfg, "fast-cheap", &resolved3).is_ok(), "empty list = unrestricted");
}

#[test]
fn key_storage_roundtrip_and_legacy_default() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = std::sync::Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    let ks = duskrouter_server::keys::KeyStore::open(store.clone()).unwrap();

    // New restricted key persists its list; public JSON shows it.
    let (rec, _plain) = ks
        .create_key_with_allowed("limited", "Chat", None, None, "daily", "api", None, Some(vec!["fast-cheap".into(), "testconn/model-a".into()]))
        .unwrap();
    let pubjson = rec.public_json(0.0, 0.0);
    assert_eq!(pubjson["allowedModels"], json!(["fast-cheap", "testconn/model-a"]), "{pubjson}");
    let reread = ks.get_key(&rec.id).unwrap().unwrap();
    assert_eq!(reread.allowed_models, Some(vec!["fast-cheap".to_string(), "testconn/model-a".to_string()]));

    // Legacy-shaped create (no list) stays "all models".
    let (legacy, _) = ks.create_key("legacy", "Chat", None, None, "daily", "api").unwrap();
    assert_eq!(legacy.allowed_models, None, "no list given = all models");
    assert_eq!(legacy.public_json(0.0, 0.0)["allowedModels"], json!([]));

    // Update with no list keeps the old list; explicit empty clears it
    // back to all models; explicit list replaces it.
    let rec2 = ks.update_key_with_allowed_models(&rec.id, None, None, None, None, None, None).unwrap();
    assert_eq!(rec2.allowed_models, reread.allowed_models, "absent list keeps the old one");
    let rec3 = ks.update_key_with_allowed_models(&rec.id, None, None, None, None, None, Some(vec![])).unwrap();
    assert_eq!(rec3.allowed_models, None, "empty list = all models again");
    let rec4 = ks.update_key_with_allowed_models(&rec.id, None, None, None, None, None, Some(vec!["x/y".into()])).unwrap();
    assert_eq!(rec4.allowed_models, Some(vec!["x/y".to_string()]));

    // Duplicate/blank entries are normalized away at the boundary.
    let (rec5, _) = ks
        .create_key_with_allowed("messy", "Chat", None, None, "daily", "api", None, Some(vec!["  a/b  ".into(), "a/b".into(), "".into()]))
        .unwrap();
    assert_eq!(rec5.allowed_models, Some(vec!["a/b".to_string()]));

    duskrouter_server::store::Store::shutdown(&store).unwrap();
}

#[test]
fn helper_only_profile_detection() {
    use duskrouter_server::keys::{is_helper_only_profile, Profile};
    let helper = Profile { name: "ClaudeHelperPush".into(), permissions: vec!["chat".into(), "usage_push".into()], builtin: false };
    assert!(is_helper_only_profile(&helper), "custom chat+usage_push is the helper profile shape");
    let builtin_admin = Profile { name: "Admin".into(), permissions: vec!["chat".into(), "usage_push".into()], builtin: true };
    assert!(!is_helper_only_profile(&builtin_admin), "built-ins are never helper-only");
    let push_only = Profile { name: "Pusher".into(), permissions: vec!["usage_push".into()], builtin: false };
    assert!(is_helper_only_profile(&push_only), "usage_push without other duties is helper-only");
    let chat_only = Profile { name: "Plain".into(), permissions: vec!["chat".into()], builtin: false };
    assert!(!is_helper_only_profile(&chat_only), "plain custom profile stays offerable");
}
