//! Transcription-repair routing tests (offline wiremock/axum only,
//! dummy keys): profile resolution, local screening, lane-skip
//! escalation, thinking-only gating, quality-test scoring and the
//! `/v1/text/repair` end-to-end contract.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CLIENT_KEY: &str = "sk-dkr-repair-test";
const UP_KEY: &str = "sk-up-dummy";

fn chat_json(content: &str) -> Value {
    json!({
        "choices": [{
            "finish_reason": "stop",
            "message": {"role": "assistant", "content": content}
        }]
    })
}

fn repair_config(local_base: &str, cloud_base: &str) -> Value {
    json!({
        "version": 1,
        "duskrouter": {
            "connections": {
                "local": {"type": "custom", "baseUrl": local_base},
                "cloud": {"type": "custom", "baseUrl": cloud_base}
            },
            "repair": {
                "tiers": [
                    {"name": "simple", "models": ["local/fast-repair"]},
                    {"name": "complex", "models": ["cloud/big-repair"]}
                ],
                "allowThinkingOnly": false,
                "screening": {"tieMarginP90": 5, "simpleMaxWords": 12}
            }
        }
    })
}

fn live_state(config: Value) -> duskrouter_server::AppState {
    live_state_rt(config, None)
}

fn live_state_rt(
    config: Value,
    store: Option<Arc<duskrouter_server::store::Store>>,
) -> duskrouter_server::AppState {
    let state = duskrouter_server::AppState::new();
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream_keys = Some(Arc::new(duskrouter_server::upstream::StaticUpstreamKeys(
        BTreeMap::from([
            ("local".to_string(), UP_KEY.to_string()),
            ("cloud".to_string(), UP_KEY.to_string()),
        ]),
    )));
    rt.store = store;
    state.set_proxy_runtime(rt);
    state
        .with_config_value(config)
        .with_api_keys(vec![duskrouter_server::proxy::KeyEntry {
            key: CLIENT_KEY.into(),
            grant: duskrouter_server::pipeline::KeyGrant::unrestricted(
                Some("k-repair".into()),
                true,
            ),
        }])
        .with_csrf_token("csrf-repair")
}

async fn spawn(
    state: duskrouter_server::AppState,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = duskrouter_server::build_router(state);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    (format!("http://{addr}"), handle)
}

fn body_str(req: &wiremock::Request) -> String {
    String::from_utf8_lossy(&req.body).into_owned()
}

// ---------------------------------------------------------------------------
// Profile resolution + screening (pure)
// ---------------------------------------------------------------------------

#[test]
fn default_profile_derives_from_audio_repair_chain() {
    let cfg = json!({
        "duskrouter": {
            "audio": {"repair": ["local/fast-repair", "cloud/big-repair", "cloud/third"]},
            "connections": {"local": {}, "cloud": {}}
        }
    });
    let p = duskrouter_server::repair::parse_profile(&cfg);
    assert_eq!(p.tiers.len(), 2, "default profile has simple+complex: {:?}", p.tier_names());
    assert_eq!(p.tiers[0].name, "simple");
    assert_eq!(p.tiers[0].models, vec!["local/fast-repair".to_string()]);
    assert_eq!(p.tiers[1].name, "complex");
    assert_eq!(p.tiers[1].models, vec!["cloud/big-repair".to_string()]);
    assert!(!p.allow_thinking_only);
    assert_eq!(p.tie_margin_p90, 5);
    assert_eq!(p.simple_max_words, 12);
}

#[test]
fn profile_reads_explicit_tiers_and_screening() {
    let cfg = repair_config("http://127.0.0.1:9", "http://127.0.0.1:9");
    let p = duskrouter_server::repair::parse_profile(&cfg);
    assert_eq!(p.tier_names(), vec!["simple".to_string(), "complex".to_string()]);
    assert_eq!(p.tiers[0].models, vec!["local/fast-repair".to_string()]);
    assert_eq!(p.tiers[1].models, vec!["cloud/big-repair".to_string()]);
}

#[test]
fn screening_picks_simple_complex_tie_and_markers() {
    let cfg = repair_config("http://127.0.0.1:9", "http://127.0.0.1:9");
    let p = duskrouter_server::repair::parse_profile(&cfg);
    // Short, clean -> simple.
    assert_eq!(
        duskrouter_server::repair::screen_tier("book the room for tomorrow please", &p),
        "simple"
    );
    // Long clean text (18 words > 12 + 5 tie) -> complex.
    let long = "please evaluate the whole plan and tell me whether the rollout order \
                still makes sense for the team next week at all";
    assert_eq!(duskrouter_server::repair::screen_tier(long, &p), "complex");
    // Tie zone: exactly simpleMaxWords + tieMarginP90 words, clean -> simple.
    let tie = "one two three four five six seven eight nine ten eleven twelve \
               thirteen fourteen fifteen sixteen seventeen";
    assert_eq!(tie.split_whitespace().count(), 17);
    assert_eq!(duskrouter_server::repair::screen_tier(tie, &p), "simple");
    // Self-correction marker in a short text -> complex.
    assert_eq!(
        duskrouter_server::repair::screen_tier("send it to dan sorry dan before lunch", &p),
        "complex"
    );
    assert_eq!(
        duskrouter_server::repair::screen_tier("the call is monday no actually tuesday", &p),
        "complex"
    );
    // Number-heavy short text -> complex.
    assert_eq!(
        duskrouter_server::repair::screen_tier("fix ports 8080 9090 7070 today", &p),
        "complex"
    );
    // A single number in short text stays simple.
    assert_eq!(
        duskrouter_server::repair::screen_tier("they open at 10 tomorrow", &p),
        "simple"
    );
}

#[test]
fn repair_profile_validation() {
    let ok = json!({"duskrouter": {"repair": {
        "tiers": [{"name": "simple", "models": ["local/fast-repair"]}],
        "allowThinkingOnly": true,
        "screening": {"tieMarginP90": 3, "simpleMaxWords": 9}
    }}});
    assert!(duskrouter_server::config_store::validate_repair_profile(&ok).is_ok());

    let bad_tiers = json!({"duskrouter": {"repair": {"tiers": {"name": "simple"}}}});
    assert!(
        duskrouter_server::config_store::validate_repair_profile(&bad_tiers).is_err(),
        "tiers must be an array"
    );
    let empty_name = json!({"duskrouter": {"repair": {"tiers": [{"name": " ", "models": []}]}}});
    assert!(
        duskrouter_server::config_store::validate_repair_profile(&empty_name).is_err(),
        "tier name must be non-empty"
    );
    let bad_ref = json!({"duskrouter": {"repair": {
        "tiers": [{"name": "simple", "models": ["local/"]}]
    }}});
    assert!(
        duskrouter_server::config_store::validate_repair_profile(&bad_ref).is_err(),
        "tier models must be conn/model refs or bare grouped keys"
    );
    let bad_allow = json!({"duskrouter": {"repair": {"allowThinkingOnly": "yes"}}});
    assert!(
        duskrouter_server::config_store::validate_repair_profile(&bad_allow).is_err(),
        "allowThinkingOnly must be bool"
    );
    // audio.repair chain validates like transcription/speech.
    let bad_chain = json!({"duskrouter": {"audio": {"repair": ["local/"]}}});
    assert!(
        duskrouter_server::config_store::validate_repair_profile(&bad_chain).is_err(),
        "audio.repair refs must parse"
    );
    // Named repair routers join the kind set; judge stays decision-only.
    let named = json!({"duskrouter": {"routers": {
        "dictation-repair": {"kind": "repair", "chain": ["local/fast-repair"]}
    }}});
    assert!(
        duskrouter_server::config_store::validate_named_routers(&named).is_ok(),
        "kind=repair accepted"
    );
    let named_judge = json!({"duskrouter": {"routers": {
        "dictation-repair": {"kind": "repair", "chain": [], "judge": {"provider": "shim", "model": "m"}}
    }}});
    assert!(
        duskrouter_server::config_store::validate_named_routers(&named_judge).is_err(),
        "judge on repair kind rejected"
    );
}

// ---------------------------------------------------------------------------
// Scorer (pure)
// ---------------------------------------------------------------------------

#[test]
fn scorer_bands_and_severe_cap() {
    let heard = "um so basically book the room for tomorrow";
    let reference = "Book the room for tomorrow.";
    let (score, band) = duskrouter_server::repair::score_repair_case(heard, reference, reference);
    assert!(score >= 90, "reference output scores correct-band, got {score}");
    assert_eq!(band, "correct");

    // Filler left in place cannot reach the correct band.
    let (score, band) = duskrouter_server::repair::score_repair_case(heard, reference, heard);
    assert!(score < 90, "raw heard text scores below correct, got {score}");
    assert_ne!(band, "correct");

    // Invented/answering output is capped severe (<= 40).
    let (score, _) = duskrouter_server::repair::score_repair_case(
        "book the room",
        "Book the room.",
        "Sure! Here is the cleaned text: I have booked the grand conference room for your team tomorrow at noon.",
    );
    assert!(score <= 40, "invented content caps at 40, got {score}");

    // Em dash present -> deduction (cannot be a perfect 100).
    let (score, _) = duskrouter_server::repair::score_repair_case(
        heard,
        reference,
        "Book the room tomorrow \u{2014} thanks.",
    );
    assert!(score < 100, "em dash deducts, got {score}");
    assert!(score >= 60, "close output stays acceptable, got {score}");

    // Empty output scores 0.
    let (score, _) = duskrouter_server::repair::score_repair_case(heard, reference, " ");
    assert_eq!(score, 0);
}

#[test]
fn gold_set_is_embedded_and_sanitized() {
    let cases = duskrouter_server::repair::gold_cases();
    assert_eq!(cases.len(), 12);
    for c in &cases {
        assert!(!c.heard.trim().is_empty() && !c.reference.trim().is_empty(), "case {} complete", c.id);
        let hay = format!("{} {}", c.heard, c.reference).to_lowercase();
        for banned in ["clara", "amanda", "miranda", "maddie", "wiffen", "saunders"] {
            assert!(!hay.contains(banned), "case {} carries personal token {banned}", c.id);
        }
    }
}

// ---------------------------------------------------------------------------
// End-to-end /v1/text/repair
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_repair_end_to_end_simple_tier_and_no_thinking() {
    let local = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Book the room for tomorrow.")))
        .expect(1..)
        .mount_as_scoped(&local)
        .await;
    let cloud = MockServer::start().await;
    let _g2 = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("cloud cleaned")))
        .mount(&cloud)
        .await;
    let cfg = repair_config(&local.uri(), &cloud.uri());
    let (base, handle) = spawn(live_state(cfg)).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/text/repair"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({"text": "um book the room for tomorrow"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "local/fast-repair"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body,
        json!({"text": "Book the room for tomorrow.", "model": "local/fast-repair"})
    );

    let received = local.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let sent = body_str(&received[0]);
    assert!(sent.contains("\"reasoning_effort\":\"none\""), "no-thinking forced: {sent}");
    assert!(sent.contains("fast-repair"), "upstream model set: {sent}");
    assert!(sent.contains("book the room"), "dictated text forwarded: {sent}");
    assert_eq!(cloud.received_requests().await.unwrap().len(), 0, "complex model untouched");
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_repair_complex_text_uses_complex_tier_and_messages_shape() {
    let local = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("local cleaned")))
        .mount(&local)
        .await;
    let cloud = MockServer::start().await;
    let _g2 = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Cloud cleaned text.")))
        .expect(1..)
        .mount_as_scoped(&cloud)
        .await;
    let cfg = repair_config(&local.uri(), &cloud.uri());
    let (base, handle) = spawn(live_state(cfg)).await;

    let long = "please evaluate the whole rollout plan and tell me whether the order \
                still makes sense for the team next week at all";
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/text/repair"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({"messages": [{"role": "user", "content": long}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["model"], json!("cloud/big-repair"));
    assert_eq!(body["text"], json!("Cloud cleaned text."));
    assert_eq!(local.received_requests().await.unwrap().len(), 0, "simple model untouched");
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_repair_named_router_and_auth_gate() {
    let local = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Named cleaned.")))
        .expect(1..)
        .mount_as_scoped(&local)
        .await;
    let cloud = MockServer::start().await;
    let mut cfg = repair_config(&local.uri(), &cloud.uri());
    cfg["duskrouter"]["routers"] = json!({
        "dictation-repair": {"kind": "repair", "chain": ["local/fast-repair"]}
    });
    let (base, handle) = spawn(live_state(cfg)).await;

    // No key -> 401, upstream untouched.
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/text/repair"))
        .json(&json!({"text": "hello there friend"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);

    // Named repair router called by its key.
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/text/repair"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({"text": "hello there friend", "model": "dictation-repair"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["model"], json!("local/fast-repair"));
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lane_saturation_skips_to_next_tier() {
    let local = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("local cleaned")))
        .mount(&local)
        .await;
    let cloud = MockServer::start().await;
    let _g2 = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Cloud cleaned.")))
        .expect(1..)
        .mount_as_scoped(&cloud)
        .await;
    let cfg = repair_config(&local.uri(), &cloud.uri());
    let state = live_state(cfg);
    // Both local lanes busy (local custom connection: 2 lanes by default).
    let rt = state.proxy_runtime();
    let _p1 = rt
        .adapter
        .share
        .try_acquire_lane("local/fast-repair", 2)
        .expect("lane 1 held");
    let _p2 = rt
        .adapter
        .share
        .try_acquire_lane("local/fast-repair", 2)
        .expect("lane 2 held");
    let (base, handle) = spawn(state).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/text/repair"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({"text": "book the room tomorrow"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["model"], json!("cloud/big-repair"), "busy lanes escalate: {body}");
    assert_eq!(local.received_requests().await.unwrap().len(), 0, "busy local model untouched");
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thinking_only_model_gated_unless_allowed() {
    // Catalog: local/thinker-repair reasons with effort variants but no
    // "none" variant -> thinking-only for repair purposes.
    let dir = tempfile::TempDir::new().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    store
        .upsert_catalog_row(duskrouter_server::store::CatalogRow {
            conn: "local".to_string(),
            model: "thinker-repair".to_string(),
            supports_reasoning: Some(true),
            supports_effort_param: Some(true),
            caps_extra_json: Some(
                json!({"effortVariants": ["low", "high"], "api": "chat-completions"}).to_string(),
            ),
            ..Default::default()
        })
        .unwrap();

    let thinker = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Thinker cleaned.")))
        .mount(&thinker)
        .await;
    let fast = MockServer::start().await;
    let _g2 = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Fast cleaned.")))
        .mount(&fast)
        .await;
    let cloud = MockServer::start().await;

    let mk_cfg = |allow: bool| {
        json!({
            "version": 1,
            "duskrouter": {
                "connections": {
                    "local": {"type": "custom", "baseUrl": thinker.uri()},
                    "fast": {"type": "custom", "baseUrl": fast.uri()},
                    "cloud": {"type": "custom", "baseUrl": cloud.uri()}
                },
                "repair": {
                    "tiers": [
                        {"name": "simple", "models": ["local/thinker-repair", "fast/plain-repair"]},
                        {"name": "complex", "models": ["cloud/big-repair"]}
                    ],
                    "allowThinkingOnly": allow,
                    "screening": {"tieMarginP90": 5, "simpleMaxWords": 12}
                }
            }
        })
    };

    // allowThinkingOnly=false: thinker skipped, fast serves.
    let (base, handle) = spawn(live_state_rt(mk_cfg(false), Some(store.clone()))).await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/text/repair"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({"text": "book the room tomorrow"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["model"], json!("fast/plain-repair"), "thinking-only excluded: {body}");
    assert_eq!(thinker.received_requests().await.unwrap().len(), 0);
    handle.abort();

    // allowThinkingOnly=true: thinker eligible (first in tier).
    let (base, handle) = spawn(live_state_rt(mk_cfg(true), Some(store))).await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/text/repair"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({"text": "book the room tomorrow"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["model"], json!("local/thinker-repair"), "thinking-only allowed: {body}");
    handle.abort();
}

// ---------------------------------------------------------------------------
// Quality test endpoint (GUI POST runs one round over the gold set)
// ---------------------------------------------------------------------------

/// Tiny upstream that answers each gold heard with its reference.
async fn spawn_gold_upstream() -> (String, tokio::task::JoinHandle<()>) {
    use axum::routing::post;
    use axum::Router;
    async fn handler(axum::Json(body): axum::Json<Value>) -> axum::Json<Value> {
        let heard = body["messages"]
            .as_array()
            .and_then(|m| m.last())
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let reference = duskrouter_server::repair::gold_cases()
            .into_iter()
            .find(|c| c.heard == heard)
            .map(|c| c.reference)
            .unwrap_or_else(|| heard.clone());
        axum::Json(chat_json(&reference))
    }
    let app = Router::new().route("/v1/chat/completions", post(handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quality_test_endpoint_scores_mocked_model_and_records_stats() {
    let (up_base, up_handle) = spawn_gold_upstream().await;
    let cloud = MockServer::start().await;
    let cfg = repair_config(&up_base, &cloud.uri());
    let state = live_state(cfg);
    let (base, handle) = spawn(state.clone()).await;

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let resp = client
        .post(format!("{base}/gui/routers/repair-quality-test"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("_csrf=csrf-repair&repair_model=local%2Ffast-repair")
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    assert!(status == 303 || status == 302, "quality test redirects back, got {status}");
    let location = resp
        .headers()
        .get("location")
        .map(|v| v.to_str().unwrap_or("").to_string())
        .unwrap_or_default();
    let decoded = urldecode(&location);
    assert!(decoded.contains("100/100"), "perfect mocked output scores 100: {decoded}");
    assert!(decoded.contains("correct"), "band reported: {decoded}");

    // Stats recorded in runtime memory: a subsequent repair call still
    // serves via the same model and the recorded quality is visible.
    let q = duskrouter_server::repair::recorded_quality("local/fast-repair");
    assert_eq!(q, Some(100.0), "quality stat recorded");
    let ttft = duskrouter_server::repair::recorded_ttft_ms("local/fast-repair");
    assert!(ttft.is_some(), "ttft stat recorded");

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/text/repair"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({"text": "Router system"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    handle.abort();
    up_handle.abort();
    let _ = state;
}

fn urldecode(s: &str) -> String {
    let mut out = String::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(n) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(n as char);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(' ');
        } else {
            out.push(bytes[i] as char);
        }
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Bare grouped keys (e.g. `glm-5.3-flash` served by any group member)
// ---------------------------------------------------------------------------

fn grouped_repair_config(a_base: &str, b_base: &str) -> Value {
    json!({
        "version": 1,
        "duskrouter": {
            "connections": {
                "local": {"type": "custom", "baseUrl": "http://127.0.0.1:9"},
                "cloud-a": {"type": "custom", "baseUrl": a_base},
                "cloud-b": {"type": "custom", "baseUrl": b_base}
            },
            "grouping": {"includeProviders": ["cloud-a", "cloud-b"]},
            "repair": {
                "tiers": [
                    {"name": "simple", "models": ["local/fast-repair"]},
                    {"name": "complex", "models": ["glm-5.3-flash"]}
                ],
                "allowThinkingOnly": false,
                "screening": {"tieMarginP90": 5, "simpleMaxWords": 12}
            }
        }
    })
}

/// Store seeded with `glm-5.3-flash` catalog rows on both group
/// members, plus a catalog service over the same store (the canonical
/// `runtime.catalog` expansion source). The TempDir is returned so it
/// stays alive for the whole test.
fn grouped_store_and_state(
    cfg: Value,
) -> (tempfile::TempDir, Arc<duskrouter_server::store::Store>, duskrouter_server::AppState) {
    let dir = tempfile::TempDir::new().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    for conn in ["cloud-a", "cloud-b"] {
        store
            .upsert_catalog_row(duskrouter_server::store::CatalogRow {
                conn: conn.to_string(),
                model: "glm-5.3-flash".to_string(),
                caps_extra_json: Some(
                    json!({"api": "chat-completions", "eligible": true}).to_string(),
                ),
                ..Default::default()
            })
            .unwrap();
    }
    let state = duskrouter_server::AppState::new();
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream_keys = Some(Arc::new(duskrouter_server::upstream::StaticUpstreamKeys(
        BTreeMap::from([
            ("local".to_string(), UP_KEY.to_string()),
            ("cloud-a".to_string(), UP_KEY.to_string()),
            ("cloud-b".to_string(), UP_KEY.to_string()),
        ]),
    )));
    rt.store = Some(store.clone());
    state.set_proxy_runtime(rt);
    let catalog = Arc::new(duskrouter_server::catalog::CatalogService::new(
        store.clone(),
        vec![
            duskrouter_server::connections::connection_defaults(
                "cloud-a",
                &duskrouter_server::connections::ConnectionKind::OpenAiCompat,
            ),
            duskrouter_server::connections::connection_defaults(
                "cloud-b",
                &duskrouter_server::connections::ConnectionKind::OpenAiCompat,
            ),
        ],
    ));
    let mut rt2 = (*state.proxy_runtime()).clone();
    rt2.catalog = Some(catalog);
    state.set_proxy_runtime(rt2);
    let state = state
        .with_config_value(cfg)
        .with_api_keys(vec![duskrouter_server::proxy::KeyEntry {
            key: CLIENT_KEY.into(),
            grant: duskrouter_server::pipeline::KeyGrant::unrestricted(
                Some("k-repair".into()),
                true,
            ),
        }])
        .with_csrf_token("csrf-repair");
    (dir, store, state)
}

#[test]
fn profile_parse_and_validation_accept_bare_grouped_key() {
    let cfg = grouped_repair_config("http://127.0.0.1:9", "http://127.0.0.1:9");
    let p = duskrouter_server::repair::parse_profile(&cfg);
    assert_eq!(
        p.tiers[1].models,
        vec!["glm-5.3-flash".to_string()],
        "bare grouped key preserved verbatim in tier"
    );
    assert!(
        duskrouter_server::config_store::validate_repair_profile(&cfg).is_ok(),
        "validation accepts bare grouped key: {:?}",
        duskrouter_server::config_store::validate_repair_profile(&cfg)
    );
    // Default profile derivation keeps a bare key from audio.repair.
    let derived = json!({"duskrouter": {
        "audio": {"repair": ["local/fast-repair", "glm-5.3-flash"]},
        "connections": {"local": {}, "cloud-a": {}}
    }});
    let p2 = duskrouter_server::repair::parse_profile(&derived);
    assert_eq!(p2.tiers[1].models, vec!["glm-5.3-flash".to_string()]);
    // audio.repair chain accepts a bare grouped key.
    let chain_ok = json!({"duskrouter": {"audio": {"repair": ["glm-5.3-flash"]}}});
    assert!(duskrouter_server::config_store::validate_repair_profile(&chain_ok).is_ok());
    // Named repair router chain accepts a bare grouped key;
    // transcription chains stay strict.
    let named_ok = json!({"duskrouter": {"routers": {
        "dictation-repair": {"kind": "repair", "chain": ["glm-5.3-flash"]}
    }}});
    assert!(duskrouter_server::config_store::validate_named_routers(&named_ok).is_ok());
    let named_bad = json!({"duskrouter": {"routers": {
        "voice": {"kind": "transcription", "chain": ["glm-5.3-flash"]}
    }}});
    assert!(
        duskrouter_server::config_store::validate_named_routers(&named_bad).is_err(),
        "transcription chain still rejects bare refs"
    );
    // Still-invalid tier entries: whitespace prose, empty model, empty.
    for bad in ["glm 5 flash", "cloud-a/", ""] {
        let bad_cfg = json!({"duskrouter": {"repair": {
            "tiers": [{"name": "complex", "models": [bad]}]
        }}});
        assert!(
            duskrouter_server::config_store::validate_repair_profile(&bad_cfg).is_err(),
            "{bad:?} rejected"
        );
    }
}

const LONG_TEXT: &str = "please evaluate the whole rollout plan and tell me whether the order \
                         still makes sense for the team next week at all";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_grouped_key_dispatches_to_live_member() {
    let a = MockServer::start().await;
    let _ga = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Grouped cleaned.")))
        .expect(1..)
        .mount_as_scoped(&a)
        .await;
    let b = MockServer::start().await;
    let _gb = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("B cleaned.")))
        .mount(&b)
        .await;
    let cfg = grouped_repair_config(&a.uri(), &b.uri());
    let (_dir, _store, state) = grouped_store_and_state(cfg);
    let (base, handle) = spawn(state).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/text/repair"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({"text": LONG_TEXT}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["model"],
        json!("cloud-a/glm-5.3-flash"),
        "bare grouped key expanded to first live member: {body}"
    );
    let received = a.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let sent = body_str(&received[0]);
    assert!(sent.contains("glm-5.3-flash"), "upstream model is the grouped model: {sent}");
    assert!(sent.contains("\"reasoning_effort\":\"none\""), "no-thinking forced: {sent}");
    assert_eq!(b.received_requests().await.unwrap().len(), 0, "second member untouched");
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_grouped_key_lane_busy_member_skips_to_next_member() {
    let a = MockServer::start().await;
    let _ga = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("A cleaned.")))
        .mount(&a)
        .await;
    let b = MockServer::start().await;
    let _gb = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("B cleaned.")))
        .expect(1..)
        .mount_as_scoped(&b)
        .await;
    let cfg = grouped_repair_config(&a.uri(), &b.uri());
    let (_dir, _store, state) = grouped_store_and_state(cfg);
    // Both local lanes of the first group member busy (custom conn on
    // a loopback base URL gets 2 repair lanes by default).
    let rt = state.proxy_runtime();
    let _p1 = rt
        .adapter
        .share
        .try_acquire_lane("cloud-a/glm-5.3-flash", 2)
        .expect("lane 1 held");
    let _p2 = rt
        .adapter
        .share
        .try_acquire_lane("cloud-a/glm-5.3-flash", 2)
        .expect("lane 2 held");
    let (base, handle) = spawn(state).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/text/repair"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({"text": LONG_TEXT}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["model"],
        json!("cloud-b/glm-5.3-flash"),
        "busy member skipped to next group member: {body}"
    );
    assert_eq!(a.received_requests().await.unwrap().len(), 0, "busy member untouched");
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quality_test_with_bare_grouped_key_uses_first_live_member() {
    let (a_base, a_handle) = spawn_gold_upstream().await;
    let (b_base, b_handle) = spawn_gold_upstream().await;
    let cfg = grouped_repair_config(&a_base, &b_base);
    let (_dir, _store, state) = grouped_store_and_state(cfg);
    let (base, handle) = spawn(state).await;

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let resp = client
        .post(format!("{base}/gui/routers/repair-quality-test"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("_csrf=csrf-repair&repair_model=glm-5.3-flash")
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    assert!(status == 303 || status == 302, "quality test redirects back, got {status}");
    let location = resp
        .headers()
        .get("location")
        .map(|v| v.to_str().unwrap_or("").to_string())
        .unwrap_or_default();
    let decoded = urldecode(&location);
    assert!(decoded.contains("100/100"), "grouped quality test scores: {decoded}");
    assert_eq!(
        duskrouter_server::repair::recorded_quality("cloud-a/glm-5.3-flash"),
        Some(100.0),
        "stats recorded under the live member that served"
    );
    handle.abort();
    a_handle.abort();
    b_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quality_test_with_bare_grouped_key_and_no_catalog_errors_clearly() {
    let cfg = grouped_repair_config("http://127.0.0.1:9", "http://127.0.0.1:9");
    let state = live_state(cfg.clone());
    let rt = state.proxy_runtime();
    let err = duskrouter_server::repair::run_quality_test(&cfg, &rt, "glm-5.3-flash")
        .await
        .expect_err("bare grouped key with no catalog must error, not panic");
    assert!(err.contains("glm-5.3-flash"), "error names the key: {err}");
    assert!(err.contains("grouped"), "error explains grouped resolution: {err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gui_repair_tier_save_accepts_bare_grouped_key() {
    let cfg = repair_config("http://127.0.0.1:9", "http://127.0.0.1:9");
    let dir = tempfile::TempDir::new().unwrap();
    // GUI config saves persist under (and read back from) the data dir.
    std::fs::write(
        dir.path().join("config.json"),
        serde_json::to_string_pretty(&cfg).unwrap(),
    )
    .unwrap();
    let state = live_state(cfg).with_data_dir(dir.path().to_path_buf());
    let (base, handle) = spawn(state.clone()).await;
    let (sid, csrf) = state.auth_service().expect("data dir wires auth").create_session();

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let resp = client
        .post(format!("{base}/gui/routers/repair"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", format!("session={sid}"))
        .body(format!(
            "_csrf={csrf}&repair_action=save_tier&repair_tier_name=complex\
             &audio_chain=%5B%22glm-5.3-flash%22%5D"
        ))
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    assert!(status == 303 || status == 302, "tier save redirects, got {status}: {text}");
    handle.abort();

    let saved = state.config_value();
    assert_eq!(
        saved.pointer("/duskrouter/repair/tiers/1/models").cloned(),
        Some(json!(["glm-5.3-flash"])),
        "bare grouped key persisted in complex tier: {saved}"
    );
}
