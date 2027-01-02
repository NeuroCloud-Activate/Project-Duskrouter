//! Transcription-repair routing tests (offline wiremock/axum only,
//! dummy keys): profile resolution, local screening, lane-skip
//! escalation, thinking-only gating, quality-test scoring and the
//! repair callable name as a regular chat model via
//! `POST /v1/chat/completions`.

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
            },
            "audio": {"repairName": "dictation-repair"}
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
fn screening_defaults_match_gold_v3_calibration() {
    // Absent screening config -> GoldSet v3 anchored defaults.
    let p = duskrouter_server::repair::parse_profile(&json!({}));
    assert_eq!(p.simple_max_words, 12);
    assert_eq!(p.tie_margin_p90, 5);
    // Screen with derived simple/complex tiers (screening still absent,
    // so the same defaults apply): the limit is 12 + 5 = 17 words.
    let cfg = json!({"duskrouter": {"audio": {"repair": ["local/fast-repair", "cloud/big-repair"]}}});
    let p = duskrouter_server::repair::parse_profile(&cfg);
    assert_eq!(p.simple_max_words, 12);
    assert_eq!(p.tie_margin_p90, 5);
    let w17 = "one two three four five six seven eight nine ten eleven twelve \
               thirteen fourteen fifteen sixteen seventeen";
    assert_eq!(w17.split_whitespace().count(), 17);
    assert_eq!(duskrouter_server::repair::screen_tier(w17, &p), "simple");
    let w18 = format!("{w17} today");
    assert_eq!(w18.split_whitespace().count(), 18);
    assert_eq!(duskrouter_server::repair::screen_tier(&w18, &p), "complex");
}

#[test]
fn screening_language_agnostic_fallback_and_english_calibration() {
    let cfg = repair_config("http://127.0.0.1:9", "http://127.0.0.1:9");
    let p = duskrouter_server::repair::parse_profile(&cfg);
    let screen = |s: &str| duskrouter_server::repair::screen_tier(s, &p);

    // CJK (no whitespace word boundaries): short plain -> simple,
    // long -> complex, without miscounting the whole line as 1 word.
    assert_eq!(screen("明天上午十点开会"), "simple");
    let long_cjk = "今晚的部署窗口需要重新确认数据库迁移的顺序因为账单服务还在读取旧的字段并且所有分表都要在切换之前完成校验";
    assert_eq!(screen(long_cjk), "complex");
    // Japanese kana + kanji short dictation stays simple.
    assert_eq!(screen("あしたの会議は十時からです"), "simple");

    // Non-English space-separated scripts: short clean -> simple.
    assert_eq!(screen("reserva la habitación para mañana"), "simple");
    // Near-immediate repetition (dictation self-correction) -> complex.
    assert_eq!(screen("vamos a la reunión, vamos a la reunión de las tres"), "complex");
    // Non-English self-correction discourse markers escalate even
    // without tight word repetition (local model kept both options
    // live on "o sea", "also ich meine" and "то есть").
    assert_eq!(screen("la cita es el lunes o sea el martes a las diez"), "complex");
    assert_eq!(screen("die Rechnung ist falsch, also ich meine die Rechnung fuer Maerz ist falsch"), "complex");
    assert_eq!(screen("мы встретимся в понедельник, то есть во вторник в три часа"), "complex");
    // Number-heavy non-English -> complex.
    assert_eq!(screen("puertos 8080 9090 7070 hoy"), "complex");
    // Dense filler punctuation -> complex.
    assert_eq!(screen("eh, ah, eh... bueno, no, eh... otra vez, eh"), "complex");

    // English remains GoldSet v3 calibrated: a short marker-free filler
    // dictation stays simple, while calibrated markers escalate.
    assert_eq!(screen("um hello world"), "simple");
    assert_eq!(screen("send it to dan sorry dan before lunch"), "complex");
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
    assert_eq!(cases.len(), 24);
    let mut ids = std::collections::HashSet::new();
    let mut families = std::collections::HashSet::new();
    let mut le17 = 0usize;
    for c in &cases {
        assert!(!c.heard.trim().is_empty() && !c.reference.trim().is_empty(), "case {} complete", c.id);
        assert!(
            c.id.len() == 4
                && c.id.starts_with('S')
                && c.id[1..].chars().all(|ch| ch.is_ascii_digit()),
            "case id {} is S###",
            c.id
        );
        assert!(ids.insert(c.id.clone()), "case {} id unique", c.id);
        families.insert(c.family.clone());
        if c.heard.split_whitespace().count() <= 17 {
            le17 += 1;
        }
        let hay = format!("{} {}", c.heard, c.reference).to_lowercase();
        for banned in ["clara", "amanda", "miranda", "maddie", "wiffen", "saunders"] {
            assert!(!hay.contains(banned), "case {} carries personal token {banned}", c.id);
        }
    }
    assert!(
        families.contains("confident") && families.contains("garbled"),
        "both v3 categories present: {families:?}"
    );
    assert_eq!(le17, 12, "12 cases at <=17 words");
    assert_eq!(cases.len() - le17, 12, "12 cases at >17 words");
}

// ---------------------------------------------------------------------------
// End-to-end via POST /v1/chat/completions (repair callable name)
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
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": "um book the room for tomorrow"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "local/fast-repair"
    );
    assert_eq!(
        resp.headers().get("x-duskrouter-repair-tier").unwrap(),
        "simple"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["object"], json!("chat.completion"), "{body}");
    assert_eq!(body["model"], json!("dictation-repair"), "{body}");
    assert_eq!(
        body["choices"][0]["message"]["content"],
        json!("Book the room for tomorrow."),
        "{body}"
    );
    assert_eq!(body["choices"][0]["finish_reason"], json!("stop"), "{body}");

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
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": long}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "cloud/big-repair"
    );
    assert_eq!(
        resp.headers().get("x-duskrouter-repair-tier").unwrap(),
        "complex"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        json!("Cloud cleaned text."),
        "{body}"
    );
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
    // repairName stays "dictation-repair" (from repair_config); the named
    // router key is distinct so the two namespaces do not collide.
    cfg["duskrouter"]["routers"] = json!({
        "named-dictation-repair": {"kind": "repair", "chain": ["local/fast-repair"]}
    });
    let (base, handle) = spawn(live_state(cfg)).await;

    // No key -> 401, upstream untouched.
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({
            "model": "named-dictation-repair",
            "messages": [{"role": "user", "content": "hello there friend"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);

    // Named repair router called by its key via chat completions:
    // the chat interceptor delegates and resolve_tiers picks the
    // named chain first.
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "named-dictation-repair",
            "messages": [{"role": "user", "content": "hello there friend"}]
        }))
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
        body["choices"][0]["message"]["content"],
        json!("Named cleaned."),
        "{body}"
    );

    // Advertised as a regular chat model in the list and by id.
    let resp = reqwest::Client::new()
        .get(format!("{base}/v1/models"))
        .bearer_auth(CLIENT_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let list: Value = resp.json().await.unwrap();
    let row = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == json!("named-dictation-repair"))
        .unwrap_or_else(|| panic!("named repair router advertised: {list}"));
    assert_eq!(row["api"], json!("chat-completions"), "{row}");

    let resp = reqwest::Client::new()
        .get(format!("{base}/v1/models/named-dictation-repair"))
        .bearer_auth(CLIENT_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let one: Value = resp.json().await.unwrap();
    assert_eq!(one["id"], json!("named-dictation-repair"), "{one}");
    assert_eq!(one["api"], json!("chat-completions"), "{one}");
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
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": "book the room tomorrow"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "cloud/big-repair",
        "busy lanes escalate"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        json!("Cloud cleaned."),
        "busy lanes escalate: {body}"
    );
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

    let mk_cfg = |allow: bool, fast_model: &str| {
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
                        {"name": "simple", "models": ["local/thinker-repair", format!("fast/{fast_model}")]},
                        {"name": "complex", "models": ["cloud/big-repair"]}
                    ],
                    "allowThinkingOnly": allow,
                    "screening": {"tieMarginP90": 5, "simpleMaxWords": 12}
                },
                "audio": {"repairName": "dictation-repair"}
            }
        })
    };

    // allowThinkingOnly=false: thinker skipped, fast serves.
    let (base, handle) = spawn(live_state_rt(mk_cfg(false, "plain-repair"), Some(store.clone()))).await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": "book the room tomorrow"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "fast/plain-repair",
        "thinking-only excluded"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        json!("Fast cleaned."),
        "thinking-only excluded: {body}"
    );
    assert_eq!(thinker.received_requests().await.unwrap().len(), 0);
    handle.abort();

    // allowThinkingOnly=true: thinker eligible (first in tier). A fresh
    // fast model ref keeps phase 1's recorded stats out of this phase:
    // routing orders by streaming probe TTFT only (unmeasured first,
    // then configured order), and non-stream calls do not write it.
    let (base, handle) = spawn(live_state_rt(mk_cfg(true, "plain-repair-allowed"), Some(store))).await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": "book the room tomorrow"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "local/thinker-repair",
        "thinking-only allowed"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        json!("Thinker cleaned."),
        "thinking-only allowed: {body}"
    );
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
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": "Router system"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        json!("Router system"),
        "{body}"
    );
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

fn grouped_repair_config(a_base: &str, b_base: &str, group_key: &str) -> Value {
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
                    {"name": "complex", "models": [group_key]}
                ],
                "allowThinkingOnly": false,
                "screening": {"tieMarginP90": 5, "simpleMaxWords": 12}
            },
            "audio": {"repairName": "dictation-repair"}
        }
    })
}

/// Store seeded with `group_key` catalog rows on both group
/// members, plus a catalog service over the same store (the canonical
/// `runtime.catalog` expansion source). The TempDir is returned so it
/// stays alive for the whole test.
fn grouped_store_and_state(
    cfg: Value,
    group_key: &str,
) -> (tempfile::TempDir, Arc<duskrouter_server::store::Store>, duskrouter_server::AppState) {
    let dir = tempfile::TempDir::new().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    for conn in ["cloud-a", "cloud-b"] {
        store
            .upsert_catalog_row(duskrouter_server::store::CatalogRow {
                conn: conn.to_string(),
                model: group_key.to_string(),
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
    let cfg = grouped_repair_config("http://127.0.0.1:9", "http://127.0.0.1:9", "glm-5.3-flash");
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
    let cfg = grouped_repair_config(&a.uri(), &b.uri(), "glm-5.3-flash-dispatch");
    let (_dir, _store, state) = grouped_store_and_state(cfg, "glm-5.3-flash-dispatch");
    let (base, handle) = spawn(state).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": LONG_TEXT}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "cloud-a/glm-5.3-flash-dispatch",
        "bare grouped key expanded to first live member"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        json!("Grouped cleaned."),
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
    let cfg = grouped_repair_config(&a.uri(), &b.uri(), "glm-5.3-flash-lane");
    let (_dir, _store, state) = grouped_store_and_state(cfg, "glm-5.3-flash-lane");
    // Both local lanes of the first group member busy (custom conn on
    // a loopback base URL gets 2 repair lanes by default).
    let rt = state.proxy_runtime();
    let _p1 = rt
        .adapter
        .share
        .try_acquire_lane("cloud-a/glm-5.3-flash-lane", 2)
        .expect("lane 1 held");
    let _p2 = rt
        .adapter
        .share
        .try_acquire_lane("cloud-a/glm-5.3-flash-lane", 2)
        .expect("lane 2 held");
    let (base, handle) = spawn(state).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": LONG_TEXT}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "cloud-b/glm-5.3-flash-lane",
        "busy member skipped to next group member"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        json!("B cleaned."),
        "busy member skipped to next group member: {body}"
    );
    assert_eq!(a.received_requests().await.unwrap().len(), 0, "busy member untouched");
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quality_test_with_bare_grouped_key_uses_first_live_member() {
    let (a_base, a_handle) = spawn_gold_upstream().await;
    let (b_base, b_handle) = spawn_gold_upstream().await;
    let cfg = grouped_repair_config(&a_base, &b_base, "glm-5.3-flash-quality");
    let (_dir, _store, state) = grouped_store_and_state(cfg, "glm-5.3-flash-quality");
    let (base, handle) = spawn(state).await;

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let resp = client
        .post(format!("{base}/gui/routers/repair-quality-test"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("_csrf=csrf-repair&repair_model=glm-5.3-flash-quality")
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
        duskrouter_server::repair::recorded_quality("cloud-a/glm-5.3-flash-quality"),
        Some(100.0),
        "stats recorded under the live member that served"
    );
    handle.abort();
    a_handle.abort();
    b_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quality_test_with_bare_grouped_key_and_no_catalog_errors_clearly() {
    let cfg = grouped_repair_config("http://127.0.0.1:9", "http://127.0.0.1:9", "glm-5.3-flash");
    let state = live_state(cfg.clone());
    let rt = state.proxy_runtime();
    let err = duskrouter_server::repair::run_quality_test(&cfg, &rt, "glm-5.3-flash", None)
        .await
        .expect_err("bare grouped key with no catalog must error, not panic");
    assert!(err.contains("glm-5.3-flash"), "error names the key: {err}");
    assert!(err.contains("grouped"), "error explains grouped resolution: {err}");
}

/// S012/glm-5.3-flash live failure shape: the endpoint rejects
/// `reasoning_effort: "none"` with 400 (model offers low/high only).
/// The quality test must omit the parameter (not send an unsupported
/// effort value) and score the gold set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quality_test_endpoint_rejecting_none_effort_still_scores() {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::Router;
    async fn glm_style(axum::Json(body): axum::Json<Value>) -> axum::response::Response {
        if body.get("reasoning_effort").and_then(Value::as_str) == Some("none") {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": {"message": "invalid reasoning_effort"}})),
            )
                .into_response();
        }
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
        axum::Json(chat_json(&reference)).into_response()
    }
    let app = Router::new().route("/v1/chat/completions", post(glm_style));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let up_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let up_base = format!("http://{addr}");
    let cfg = json!({
        "version": 1,
        "duskrouter": {
            "connections": {"cloud": {"type": "custom", "baseUrl": up_base}},
            "repair": {
                "tiers": [{"name": "complex", "models": ["cloud/glm-5.3-flash"]}],
                "allowThinkingOnly": false,
                "screening": {"tieMarginP90": 5, "simpleMaxWords": 12}
            }
        }
    });
    let dir = tempfile::TempDir::new().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    store
        .upsert_catalog_row(duskrouter_server::store::CatalogRow {
            conn: "cloud".to_string(),
            model: "glm-5.3-flash".to_string(),
            supports_reasoning: Some(true),
            caps_extra_json: Some(
                json!({"api": "chat-completions", "effortVariants": ["low", "high"]}).to_string(),
            ),
            ..Default::default()
        })
        .unwrap();
    let state = live_state_rt(cfg.clone(), Some(store));
    let rt = state.proxy_runtime();
    let result =
        duskrouter_server::repair::run_quality_test(&cfg, &rt, "cloud/glm-5.3-flash", None).await;
    up_handle.abort();
    let v = result.unwrap_or_else(|e| panic!("glm-style endpoint must score, got error: {e}"));
    assert_eq!(v["score"], json!(100), "gold upstream answers references: {v}");
    assert_eq!(v["model"], json!("cloud/glm-5.3-flash"));
}

/// I1/I2/I3: with NO catalog row (unknown caps), the gate cannot omit
/// `reasoning_effort: "none"` up front, so the endpoint 400s attempt 1
/// and 200s the parameter-less retry. The retry must be remembered
/// per-candidate (later cases/runs send no doomed first attempt), and
/// the stored fingerprint must reflect the EFFECTIVE omitted effort
/// (so it is not instantly stale against the intent-based recompute).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quality_test_unknown_caps_retry_remembers_omit_and_fingerprints_effective() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::Router;

    static REQUESTS: AtomicUsize = AtomicUsize::new(0);
    static NONE_REQUESTS: AtomicUsize = AtomicUsize::new(0);
    static FLAGS: std::sync::Mutex<Vec<bool>> = std::sync::Mutex::new(Vec::new());

    async fn rejecting(axum::Json(body): axum::Json<Value>) -> axum::response::Response {
        let has_none = body.get("reasoning_effort").and_then(Value::as_str) == Some("none");
        REQUESTS.fetch_add(1, Ordering::SeqCst);
        if has_none {
            NONE_REQUESTS.fetch_add(1, Ordering::SeqCst);
        }
        FLAGS.lock().unwrap().push(has_none);
        if has_none {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": {"message": "invalid reasoning_effort"}})),
            )
                .into_response();
        }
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
        axum::Json(chat_json(&reference)).into_response()
    }
    let app = Router::new().route("/v1/chat/completions", post(rejecting));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let up_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let up_base = format!("http://{addr}");
    let model_ref = "cloud/unknown-caps-omit-1";
    let cfg = json!({
        "version": 1,
        "duskrouter": {
            "connections": {"cloud": {"type": "custom", "baseUrl": up_base}},
            "repair": {
                "tiers": [{"name": "complex", "models": [model_ref]}],
                "allowThinkingOnly": false,
                "screening": {"tieMarginP90": 5, "simpleMaxWords": 12}
            }
        }
    });
    // No catalog row for this model: caps unknown, gate sends "none".
    let state = live_state(cfg.clone());
    let rt = state.proxy_runtime();
    let dir = tempfile::TempDir::new().unwrap();
    let store = Arc::new(duskrouter_server::quality::QualityStore::open(
        dir.path().join("q.sqlite"),
    ).unwrap());
    let cases = duskrouter_server::repair::gold_cases().len();
    let fp_before = duskrouter_server::repair::repair_quality_fingerprint(&cfg, &rt, model_ref)
        .expect("fingerprint computable before run");
    let v = duskrouter_server::repair::run_quality_test(&cfg, &rt, model_ref, Some(store.clone()))
        .await
        .unwrap_or_else(|e| panic!("unknown-caps 400-then-200 endpoint must score via retry, got error: {e}"));
    assert_eq!(v["score"], json!(100), "retry path scores the gold set: {v}");
    let flags = FLAGS.lock().unwrap().clone();
    assert!(flags.len() >= 2 && flags[0] && !flags[1], "attempt 2 lacks reasoning_effort=none: {flags:?}");
    assert_eq!(
        NONE_REQUESTS.load(Ordering::SeqCst),
        1,
        "omit-none remembered after first retry: only the first attempt carried the parameter (requests={})",
        REQUESTS.load(Ordering::SeqCst)
    );
    assert_eq!(
        REQUESTS.load(Ordering::SeqCst),
        cases + 1,
        "one 400+retry pair, then one request per remaining case"
    );
    // I2: fingerprint after the run reflects the effective (omitted)
    // effort, so it differs from the pre-run intent fingerprint and
    // the stored row matches the recomputed one (not stale).
    let fp_after = duskrouter_server::repair::repair_quality_fingerprint(&cfg, &rt, model_ref)
        .expect("fingerprint computable after run");
    assert_ne!(fp_before, fp_after, "fingerprint must change once omit-none is effective");
    let row = store.latest_repair_quality(model_ref).ok().flatten().expect("stored quality row");
    assert_eq!(row.fingerprint, fp_after, "stored row fingerprints the effective effort");
    assert!(
        duskrouter_server::repair::recorded_ttft_ms(model_ref).is_some(),
        "recorded TTFT from the successful attempt"
    );
    // I3 across runs: a second quality test pays no 400 retry at all.
    REQUESTS.store(0, Ordering::SeqCst);
    NONE_REQUESTS.store(0, Ordering::SeqCst);
    FLAGS.lock().unwrap().clear();
    let v2 = duskrouter_server::repair::run_quality_test(&cfg, &rt, model_ref, None)
        .await
        .expect("second run succeeds");
    assert_eq!(v2["score"], json!(100), "second run scores: {v2}");
    assert_eq!(NONE_REQUESTS.load(Ordering::SeqCst), 0, "remembered omit: no doomed none attempt on rerun");
    assert_eq!(REQUESTS.load(Ordering::SeqCst), cases, "rerun sends exactly one request per case");
    up_handle.abort();
}

/// Persisted repair quality rows survive a fresh store open, the
/// label prefers the stored row over in-memory stats, and a config
/// change (different base URL -> different fingerprint) marks stale.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quality_test_row_survives_reopen_and_label_prefers_stored_and_marks_stale() {
    let (up_base, up_handle) = spawn_gold_upstream().await;
    let cfg = repair_config(&up_base, "http://127.0.0.1:9");
    let state = live_state(cfg.clone());
    let rt = state.proxy_runtime();
    let dir = tempfile::TempDir::new().unwrap();
    let db_path = dir.path().join("quality.sqlite");
    let store = Arc::new(duskrouter_server::quality::QualityStore::open(db_path.clone()).unwrap());
    let v = duskrouter_server::repair::run_quality_test(
        &cfg,
        &rt,
        "local/fast-repair",
        Some(store.clone()),
    )
    .await
    .expect("quality test against gold upstream succeeds");
    assert_eq!(v["score"], json!(100), "perfect mocked output: {v}");
    drop(store);

    let reopened = duskrouter_server::quality::QualityStore::open(db_path).unwrap();
    let row = reopened
        .latest_repair_quality("local/fast-repair")
        .unwrap()
        .expect("stored row survives reopen");
    assert_eq!(row.score, 100, "stored score: {row:?}");
    assert_eq!(row.band, "correct", "stored band: {row:?}");
    assert_eq!(row.resolved_ref, "local/fast-repair");
    assert!(!row.fingerprint.is_empty(), "fingerprint stored: {row:?}");

    // Stored row wins over the in-memory stat (also 100 from the run
    // above): overwrite with 73 under the current fingerprint.
    let fp = duskrouter_server::repair::repair_quality_fingerprint(&cfg, &rt, "local/fast-repair")
        .expect("fingerprint computable");
    assert_eq!(row.fingerprint, fp, "stored fingerprint matches recomputed");
    reopened
        .upsert_repair_quality(&duskrouter_server::quality::RepairQualityRow {
            ref_str: "local/fast-repair".to_string(),
            resolved_ref: "local/fast-repair".to_string(),
            score: 73,
            band: "acceptable".to_string(),
            cases: row.cases,
            ttft_ms: 11,
            ttlt_ms: 22,
            tested_at_ms: row.tested_at_ms,
            fingerprint: fp,
            scorer_version: duskrouter_server::repair::REPAIR_SCORER_VERSION,
        })
        .unwrap();
    let label = duskrouter_server::repair::repair_quality_label(
        &cfg,
        &rt,
        Some(&reopened),
        "local/fast-repair",
    );
    assert!(label.contains("73/100"), "label prefers stored row: {label}");
    assert!(label.contains("acceptable"), "label shows stored band: {label}");

    // Config change (base URL) changes the fingerprint -> stale.
    let mut cfg2 = cfg.clone();
    cfg2["duskrouter"]["connections"]["local"]["baseUrl"] = json!("http://127.0.0.1:9");
    let stale = duskrouter_server::repair::repair_quality_label(
        &cfg2,
        &rt,
        Some(&reopened),
        "local/fast-repair",
    );
    assert!(stale.contains("stale"), "fingerprint mismatch marks stale: {stale}");
    assert!(stale.contains("config changed"), "stale reason named: {stale}");
    up_handle.abort();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gui_repair_save_tier_none_persists_empty_simple_tier() {
    let cfg = repair_config("http://127.0.0.1:9", "http://127.0.0.1:9");
    let dir = tempfile::TempDir::new().unwrap();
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
            "_csrf={csrf}&repair_action=save_tier&repair_tier_name=simple&audio_chain=%5B%5D"
        ))
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    assert!(status == 303 || status == 302, "set-none save redirects, got {status}: {text}");
    let saved = state.config_value();
    assert_eq!(
        saved.pointer("/duskrouter/repair/tiers/0/models").cloned(),
        Some(json!([])),
        "empty simple tier persisted: {saved}"
    );
    assert_eq!(
        saved.pointer("/duskrouter/repair/tiers/0/name"),
        Some(&json!("simple")),
        "simple tier kept (none, not removed): {saved}"
    );
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_repair_skips_none_simple_tier_to_complex() {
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
    // Simple tier set to none (empty models, as persisted by the GUI
    // set-none save above); short text screens to simple, so dispatch
    // must fall through to the complex tier.
    let mut cfg = repair_config(&local.uri(), &cloud.uri());
    cfg["duskrouter"]["repair"]["tiers"][0]["models"] = json!([]);
    let (base, handle) = spawn(live_state(cfg)).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": "um book the room for tomorrow"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "cloud/big-repair",
        "empty simple tier skipped to complex"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], json!("Cloud cleaned text."), "{body}");
    assert_eq!(local.received_requests().await.unwrap().len(), 0, "none tier model untouched");
    handle.abort();
}

// ---------------------------------------------------------------------------
// Cloud/local TTFT polling + probe-TTFT selection (quality ignored for ordering)
// ---------------------------------------------------------------------------

#[test]
fn ttft_poll_interval_default_explicit_and_round_trip() {
    // Absent key -> default 300.
    let cfg = repair_config("http://127.0.0.1:9", "http://127.0.0.1:9");
    let p = duskrouter_server::repair::parse_profile(&cfg);
    assert_eq!(p.ttft_poll_interval_secs, 300, "default TTFT poll interval");

    // Explicit value parses and serializes back.
    let mut cfg42 = repair_config("http://127.0.0.1:9", "http://127.0.0.1:9");
    cfg42["duskrouter"]["repair"]["ttftPollIntervalSecs"] = json!(42);
    let p42 = duskrouter_server::repair::parse_profile(&cfg42);
    assert_eq!(p42.ttft_poll_interval_secs, 42);
    assert_eq!(p42.to_json()["ttftPollIntervalSecs"], json!(42), "to_json emits ttftPollIntervalSecs");

    // Round-trip through to_json -> config -> parse_profile.
    let round = json!({"duskrouter": {"repair": p42.to_json()}});
    assert_eq!(duskrouter_server::repair::parse_profile(&round).ttft_poll_interval_secs, 42);

    // 0 is preserved (polling disabled).
    let mut cfg0 = repair_config("http://127.0.0.1:9", "http://127.0.0.1:9");
    cfg0["duskrouter"]["repair"]["ttftPollIntervalSecs"] = json!(0);
    assert_eq!(duskrouter_server::repair::parse_profile(&cfg0).ttft_poll_interval_secs, 0);
}

#[test]
fn ttft_poll_interval_validation() {
    let with_ttft = |v: Value| {
        json!({"duskrouter": {"repair": {
            "tiers": [{"name": "simple", "models": ["local/fast-repair"]}],
            "ttftPollIntervalSecs": v
        }}})
    };
    for ok in [json!(0), json!(300), json!(3600)] {
        assert!(
            duskrouter_server::config_store::validate_repair_profile(&with_ttft(ok.clone())).is_ok(),
            "ttftPollIntervalSecs {ok} accepted"
        );
    }
    for bad in [json!(-1), json!("300"), json!(3601), json!(1.5)] {
        assert!(
            duskrouter_server::config_store::validate_repair_profile(&with_ttft(bad.clone())).is_err(),
            "ttftPollIntervalSecs {bad} rejected"
        );
    }
    // Unknown top-level repair keys stay rejected.
    let unknown = json!({"duskrouter": {"repair": {
        "tiers": [{"name": "simple", "models": ["local/fast-repair"]}],
        "bogusKey": 1
    }}});
    assert!(duskrouter_server::config_store::validate_repair_profile(&unknown).is_err());
}

#[test]
fn order_by_ttft_lowest_ttft_first_unmeasured_first_config_ties() {
    use duskrouter_server::repair::{order_by_quality_ttft, record_quality, record_ttft};
    // Fast lower-band quality beats slow >=90: probe TTFT only, quality
    // (and its full-response latency) ignored for ordering.
    let fast89 = "ordlat2/fast89";
    let slow90 = "ordlat2/slow90";
    record_ttft(fast89, 10);
    record_quality(fast89, 89.0, 9999, 9999);
    record_ttft(slow90, 999);
    record_quality(slow90, 90.0, 1, 1);
    assert_eq!(
        order_by_quality_ttft(&[slow90.to_string(), fast89.to_string()]),
        vec![fast89.to_string(), slow90.to_string()],
        "lowest probe TTFT wins regardless of quality score"
    );
    // Proven <60 with fast probe TTFT beats proven >=95 with slow probe TTFT.
    let poor20 = "ordlat2/poor20";
    let high95 = "ordlat2/high95";
    record_ttft(poor20, 40);
    record_quality(poor20, 20.0, 4000, 4000);
    record_ttft(high95, 400);
    record_quality(high95, 95.0, 4, 4);
    assert_eq!(
        order_by_quality_ttft(&[high95.to_string(), poor20.to_string()]),
        vec![poor20.to_string(), high95.to_string()],
        "proven poor but fast (probe) beats proven excellent but slow (probe)"
    );
    // Unmeasured (None) sorts before measured; unmeasured keep input order.
    let u1 = "ordlat2/u1";
    let u2 = "ordlat2/u2";
    let m50 = "ordlat2/m50";
    record_ttft(m50, 50);
    assert_eq!(
        order_by_quality_ttft(&[m50.to_string(), u2.to_string(), u1.to_string()]),
        vec![u2.to_string(), u1.to_string(), m50.to_string()],
        "unmeasured first, in input order"
    );
    // Equal probe TTFT keeps input order, not higher quality.
    let t95 = "ordlat2/t95";
    let t92 = "ordlat2/t92";
    record_ttft(t95, 100);
    record_quality(t95, 95.0, 100, 0);
    record_ttft(t92, 100);
    record_quality(t92, 92.0, 100, 0);
    assert_eq!(
        order_by_quality_ttft(&[t92.to_string(), t95.to_string()]),
        vec![t92.to_string(), t95.to_string()],
        "equal TTFT keeps config order, quality ignored"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_grouped_tier_picks_lowest_ttft_provider_over_quality_test() {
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
        .mount(&b)
        .await;
    let group_key = "glm-lat-e2e-grp-2";
    let mut cfg = grouped_repair_config(&a.uri(), &b.uri(), group_key);
    cfg["duskrouter"]["repair"]["tiers"][0]["models"] = json!([group_key]);
    duskrouter_server::repair::record_ttft("cloud-a/glm-lat-e2e-grp-2", 900);
    duskrouter_server::repair::record_quality("cloud-a/glm-lat-e2e-grp-2", 95.0, 900, 0);
    duskrouter_server::repair::record_ttft("cloud-b/glm-lat-e2e-grp-2", 50);
    duskrouter_server::repair::record_quality("cloud-b/glm-lat-e2e-grp-2", 40.0, 50, 0);
    let (_dir, _store, state) = grouped_store_and_state(cfg, group_key);
    let (base, handle) = spawn(state).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": "hello world"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "cloud-b/glm-lat-e2e-grp-2",
        "fastest TTFT provider wins over proven-quality slow provider"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        json!("B cleaned."),
        "{body}"
    );
    assert_eq!(
        a.received_requests().await.unwrap().len(),
        0,
        "slower probe-TTFT provider never called"
    );
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_tier_models_pick_lowest_measured_ttft_over_quality_and_list_order() {
    let a = MockServer::start().await;
    let _ga = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Explicit A.")))
        .mount(&a)
        .await;
    let b = MockServer::start().await;
    let _gb = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Explicit B.")))
        .mount(&b)
        .await;
    let mut cfg = repair_config(&a.uri(), &b.uri());
    cfg["duskrouter"]["repair"]["tiers"][0]["models"] =
        json!(["local/lat-explicit-slow", "cloud/lat-explicit-fast"]);
    duskrouter_server::repair::record_ttft("local/lat-explicit-slow", 500);
    duskrouter_server::repair::record_quality("local/lat-explicit-slow", 95.0, 500, 0);
    duskrouter_server::repair::record_ttft("cloud/lat-explicit-fast", 30);
    duskrouter_server::repair::record_quality("cloud/lat-explicit-fast", 40.0, 30, 0);
    let (base, handle) = spawn(live_state(cfg)).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": "hello world"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "cloud/lat-explicit-fast",
        "lowest measured TTFT wins over quality and list order"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        json!("Explicit B."),
        "{body}"
    );
    assert_eq!(
        a.received_requests().await.unwrap().len(),
        0,
        "slower probe-TTFT member never called"
    );
    handle.abort();
}

#[test]
fn cloud_repair_collector_includes_cloud_excludes_local_private_missing() {
    // Synthetic https bases for cloud connections (no network: the
    // collector only inspects configured base URLs).
    let cfg = json!({
        "version": 1,
        "duskrouter": {
            "connections": {
                "cloudcoll": {"type": "custom", "baseUrl": "https://api.example.com/v1"},
                "localcoll": {"type": "custom", "baseUrl": "http://127.0.0.1:9"},
                "privcoll": {"type": "custom", "baseUrl": "http://192.168.55.10:1234"}
            },
            "repair": {
                "tiers": [
                    {"name": "simple", "models": ["cloudcoll/coll-tier1", "localcoll/coll-local", "privcoll/coll-priv", "ghostcoll/coll-missing"]},
                    {"name": "complex", "models": ["cloudcoll/coll-tier2"]}
                ],
                "allowThinkingOnly": false,
                "screening": {"tieMarginP90": 5, "simpleMaxWords": 12}
            },
            "routers": {
                "coll-repair": {"kind": "repair", "chain": ["cloudcoll/coll-named", "cloudcoll/coll-tier1"]},
                "coll-voice": {"kind": "transcription", "chain": ["cloudcoll/coll-nonrepair"]}
            }
        }
    });
    let rt = duskrouter_server::proxy::ProxyRuntime::default();
    let refs = duskrouter_server::repair::collect_cloud_repair_ref_strings(&cfg, &rt);
    // tier1 + tier2 + named (deduped); local, private, missing-conn and
    // the non-repair router's ref are all excluded.
    assert_eq!(
        refs,
        vec![
            "cloudcoll/coll-tier1".to_string(),
            "cloudcoll/coll-tier2".to_string(),
            "cloudcoll/coll-named".to_string(),
        ],
        "only the three unique cloud refs are collected"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_repair_ttft_measures_first_chunk_and_500_preserves_prior() {
    let mock = MockServer::start().await;
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n";
    let _g = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(sse))
        .expect(1..)
        .mount_as_scoped(&mock)
        .await;
    let cfg = json!({
        "version": 1,
        "duskrouter": {
            "connections": {"cloud": {"type": "custom", "baseUrl": mock.uri()}},
            "repair": {"tiers": [{"name": "simple", "models": ["cloud/probe-ok-ttft-model"]}]}
        }
    });
    let state = live_state(cfg.clone());
    let rt = state.proxy_runtime();
    let ms = duskrouter_server::repair::probe_repair_ttft_ref(
        &cfg,
        &rt,
        "cloud/probe-ok-ttft-model",
        true,
    )
    .await
    .expect("probe succeeds against the SSE mock");
    assert!(ms < 10_000, "probe ttft within the probe timeout, got {ms}");
    assert_eq!(
        duskrouter_server::repair::recorded_ttft_ms("cloud/probe-ok-ttft-model"),
        Some(ms),
        "successful probe records TTFT"
    );
    let received = mock.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let sent = body_str(&received[0]);
    assert!(sent.contains("\"stream\":true"), "streaming probe: {sent}");
    assert!(sent.contains("\"max_tokens\":16"), "small probe budget: {sent}");
    assert!(sent.contains("\"reasoning_effort\":\"none\""), "no-thinking forced: {sent}");
    assert!(sent.contains("Reply with exactly: ok"), "probe prompt: {sent}");
    assert!(sent.contains("probe-ok-ttft-model"), "probe model: {sent}");
    let auth = received[0]
        .headers
        .get("authorization")
        .map(|v| v.to_str().unwrap_or("").to_string())
        .unwrap_or_default();
    assert_eq!(auth, format!("Bearer {UP_KEY}"), "dummy upstream auth header present");

    // A 500 returns Err and leaves the prior recorded TTFT untouched.
    let mock500 = MockServer::start().await;
    let _g500 = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&mock500)
        .await;
    let cfg500 = json!({
        "version": 1,
        "duskrouter": {
            "connections": {"cloud": {"type": "custom", "baseUrl": mock500.uri()}},
            "repair": {"tiers": [{"name": "simple", "models": ["cloud/probe-fail-model"]}]}
        }
    });
    let state500 = live_state(cfg500.clone());
    let rt500 = state500.proxy_runtime();
    duskrouter_server::repair::record_ttft("cloud/probe-fail-model", 777);
    let err = duskrouter_server::repair::probe_repair_ttft_ref(
        &cfg500,
        &rt500,
        "cloud/probe-fail-model",
        true,
    )
    .await;
    assert!(err.is_err(), "500 probe errors");
    assert_eq!(
        duskrouter_server::repair::recorded_ttft_ms("cloud/probe-fail-model"),
        Some(777),
        "failed probe records nothing"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poll_repair_ttft_once_skips_loopback_only_refs() {
    // Test seam: one poll round over a loopback-only profile collects
    // no cloud refs, succeeds zero times and never calls upstream.
    // (No test spawns the live background poller.)
    let mock = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string("data: {}\n\n"))
        .mount(&mock)
        .await;
    let cfg = repair_config(&mock.uri(), &mock.uri());
    let state = live_state(cfg.clone());
    let rt = state.proxy_runtime();
    let n = duskrouter_server::repair::poll_repair_ttft_once(&cfg, &rt).await;
    assert_eq!(n, 0, "loopback refs are not cloud-probed");
    assert_eq!(mock.received_requests().await.unwrap().len(), 0, "upstream untouched");
}

#[test]
fn record_quality_does_not_change_probe_ttft_routing() {
    use duskrouter_server::repair::{
        order_by_quality_ttft, record_quality, record_ttft, recorded_probe_ttft_ms,
        recorded_ttft_ms,
    };
    // Unique refs: stats are process-global across parallel tests.
    let a = "probettfix1/a";
    let b = "probettfix1/b";
    record_ttft(a, 100);
    record_ttft(b, 200);
    assert_eq!(
        order_by_quality_ttft(&[b.to_string(), a.to_string()]),
        vec![a.to_string(), b.to_string()],
        "lowest probe TTFT first"
    );
    // Quality-test full-response latencies must not overwrite probe TTFT:
    // b's quality-test mean (50) is lower than a's probe (100), yet a stays
    // first because b's probe TTFT is still 200.
    record_quality(a, 95.0, 9000, 9000);
    record_quality(b, 99.0, 50, 50);
    assert_eq!(recorded_probe_ttft_ms(a), Some(100), "a probe TTFT unchanged by quality test");
    assert_eq!(recorded_probe_ttft_ms(b), Some(200), "b probe TTFT unchanged by quality test");
    assert_eq!(recorded_ttft_ms(a), Some(9000), "badge ttft follows the quality test");
    assert_eq!(recorded_ttft_ms(b), Some(50), "badge ttft follows the quality test");
    assert_eq!(
        order_by_quality_ttft(&[b.to_string(), a.to_string()]),
        vec![a.to_string(), b.to_string()],
        "routing still follows probe TTFT, not quality-test latency"
    );
    // A fresh quality-only ref has a badge TTFT but no probe TTFT.
    let c = "probettfix1/quality-only";
    record_quality(c, 88.0, 42, 42);
    assert_eq!(recorded_ttft_ms(c), Some(42));
    assert_eq!(recorded_probe_ttft_ms(c), None, "quality test never writes probe TTFT");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poll_local_repair_ttft_once_probes_loopback_refs_cloud_poll_skips() {
    let mock = MockServer::start().await;
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n";
    let _g = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(sse))
        .expect(1..)
        .mount_as_scoped(&mock)
        .await;
    // Unique model ref (no other test uses it): loopback conn `local`
    // (key wired by live_state) with a private/loopback base URL.
    let cfg = json!({
        "version": 1,
        "duskrouter": {
            "connections": {"local": {"type": "custom", "baseUrl": mock.uri()}},
            "repair": {"tiers": [{"name": "simple", "models": ["local/poll-local-ttftfix1"]}]}
        }
    });
    let state = live_state(cfg.clone());
    let rt = state.proxy_runtime();
    assert_eq!(
        duskrouter_server::repair::recorded_probe_ttft_ms("local/poll-local-ttftfix1"),
        None,
        "unique ref starts unmeasured"
    );
    let n_cloud = duskrouter_server::repair::poll_repair_ttft_once(&cfg, &rt).await;
    assert_eq!(n_cloud, 0, "cloud poll leaves loopback refs alone");
    assert_eq!(mock.received_requests().await.unwrap().len(), 0, "cloud poll never calls upstream");
    let n_local = duskrouter_server::repair::poll_local_repair_ttft_once(&cfg, &rt).await;
    assert!(n_local >= 1, "local poll probes the loopback ref, got {n_local}");
    let probe = duskrouter_server::repair::recorded_probe_ttft_ms("local/poll-local-ttftfix1");
    assert!(probe.is_some(), "local poll records probe TTFT");
    assert_eq!(
        duskrouter_server::repair::recorded_ttft_ms("local/poll-local-ttftfix1"),
        probe,
        "probe also records the badge TTFT"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gui_repair_save_options_ttft_poll_interval_and_reject_over_max() {
    let cfg = repair_config("http://127.0.0.1:9", "http://127.0.0.1:9");
    let dir = tempfile::TempDir::new().unwrap();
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
    let post = |body: String| {
        let client = client.clone();
        let base = base.clone();
        let sid = sid.clone();
        async move {
            client
                .post(format!("{base}/gui/routers/repair"))
                .header("content-type", "application/x-www-form-urlencoded")
                .header("cookie", format!("session={sid}"))
                .body(body)
                .send()
                .await
                .unwrap()
        }
    };

    // Valid value persists (and round-trips through the profile rewrite).
    let resp = post(format!(
        "_csrf={csrf}&repair_action=save_options&simple_max_words=12&tie_margin_p90=5&ttft_poll_interval_secs=123"
    ))
    .await;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    assert!(status == 303 || status == 302, "save_options redirects, got {status}: {text}");
    assert_eq!(
        state.config_value().pointer("/duskrouter/repair/ttftPollIntervalSecs").cloned(),
        Some(json!(123)),
        "ttft poll interval persisted"
    );

    // Over-max value is rejected and nothing is saved.
    let resp = post(format!(
        "_csrf={csrf}&repair_action=save_options&simple_max_words=12&tie_margin_p90=5&ttft_poll_interval_secs=3601"
    ))
    .await;
    assert_eq!(resp.status().as_u16(), 422, "over-max ttft poll interval rejected");
    assert_eq!(
        state.config_value().pointer("/duskrouter/repair/ttftPollIntervalSecs").cloned(),
        Some(json!(123)),
        "rejected save leaves config unchanged"
    );
    handle.abort();
}

// ---------------------------------------------------------------------------
// Custom callable names (transcriptionName / repairName)
// ---------------------------------------------------------------------------

#[test]
fn repair_name_validation_and_callable_name() {
    let doc = |name: Value, extra: Value| {
        let mut audio = json!({"repair": ["local/fast-repair"], "repairName": name});
        if let Some(obj) = extra.as_object() {
            for (k, v) in obj {
                audio[k] = v.clone();
            }
        }
        json!({"duskrouter": {"audio": audio}})
    };
    // Valid custom name accepted; absent/null accepted.
    assert!(duskrouter_server::config_store::validate_repair_profile(&doc(json!("dictation-cleanup"), json!({}))).is_ok());
    assert!(duskrouter_server::config_store::validate_repair_profile(&doc(Value::Null, json!({}))).is_ok());
    let no_name = json!({"duskrouter": {"audio": {"repair": ["local/fast-repair"]}}});
    assert!(duskrouter_server::config_store::validate_repair_profile(&no_name).is_ok());
    // Rejected: slash, whitespace, empty/blank, reserved, non-string.
    for bad in [json!("x/y"), json!("a b"), json!(""), json!("   "), json!("auto"), json!("judge"), json!(7)] {
        let err = duskrouter_server::config_store::validate_repair_profile(&doc(bad.clone(), json!({})))
            .expect_err("bad repairName rejected");
        assert!(err.contains("repairName"), "names field: {err} (bad={bad})");
    }
    // Rejected: case-insensitive collision with a duskrouter.routers key.
    let colliding = json!({"duskrouter": {
        "audio": {"repair": ["local/fast-repair"], "repairName": "Dictation-Cleanup"},
        "routers": {"dictation-cleanup": {"kind": "repair", "chain": ["local/fast-repair"]}}
    }});
    let err = duskrouter_server::config_store::validate_repair_profile(&colliding).expect_err("router-key collision rejected");
    assert!(err.contains("repairName"), "names field: {err}");
    // Rejected: case-insensitive collision with transcriptionName.
    let cross = doc(json!("DICTATION-LOCAL"), json!({"transcriptionName": "dictation-local"}));
    let err = duskrouter_server::config_store::validate_repair_profile(&cross).expect_err("transcriptionName collision rejected");
    assert!(err.contains("repairName"), "names field: {err}");
    // repair_callable_name: trimmed explicit override, else empty.
    assert_eq!(
        duskrouter_server::repair::repair_callable_name(&doc(json!("  dictation-cleanup  "), json!({}))),
        "dictation-cleanup"
    );
    assert_eq!(duskrouter_server::repair::repair_callable_name(&no_name), "");
    assert_eq!(duskrouter_server::repair::repair_callable_name(&doc(json!("   "), json!({}))), "");
}

#[test]
fn callable_model_objects_explicit_names_only_deduped() {
    let both = json!({"duskrouter": {"audio": {
        "transcription": ["local/whisper-x"],
        "transcriptionName": "dictation-local",
        "repairName": "dictation-cleanup"
    }}});
    let objs = duskrouter_server::audio::callable_model_objects(&both);
    assert_eq!(objs.len(), 2, "both custom names advertised: {objs:?}");
    let by_id: BTreeMap<&str, &Value> = objs.iter().map(|o| (o["id"].as_str().unwrap(), o)).collect();
    let tr = by_id["dictation-local"];
    assert_eq!(tr["object"], json!("model"));
    assert_eq!(tr["owned_by"], json!("duskrouter"));
    assert_eq!(tr["provider"], json!("duskrouter"));
    // Transcription row shape is owned by the sibling audio strand
    // (api "audio" + audioKind/capabilities); repair advertises as a
    // regular text chat model (Spokenly custom provider posts to
    // /v1/chat/completions).
    assert_eq!(tr["api"], json!("audio"));
    assert_eq!(tr["audioKind"], json!("transcription"));
    assert_eq!(tr["capabilities"]["supportsAudio"], json!(true));
    assert!(tr["created"].as_i64().is_some());
    let rp = by_id["dictation-cleanup"];
    assert_eq!(rp["api"], json!("chat-completions"));
    assert_eq!(rp["name"], json!("dictation-cleanup"));
    assert_eq!(rp["capabilities"]["inputModalities"], json!(["text"]));
    assert_eq!(rp["capabilities"]["outputModalities"], json!(["text"]));
    assert_eq!(rp["owned_by"], json!("duskrouter"));
    assert_eq!(rp["provider"], json!("duskrouter"));
    // No explicit override -> the sibling-owned transcription row
    // advertises the derived callable name (first-ref tail) only.
    let fallback_only = json!({"duskrouter": {"audio": {"transcription": ["local/whisper-x"]}}});
    let fallback_objs = duskrouter_server::audio::callable_model_objects(&fallback_only);
    assert_eq!(fallback_objs.len(), 1, "derived transcription callable advertised: {fallback_objs:?}");
    assert_eq!(fallback_objs[0]["id"], json!("whisper-x"));
    assert_eq!(fallback_objs[0]["api"], json!("audio"));
    // Case-insensitive duplicate ids collapse to one object.
    let dup = json!({"duskrouter": {"audio": {"transcriptionName": "Same-Name", "repairName": "same-name"}}});
    let objs = duskrouter_server::audio::callable_model_objects(&dup);
    assert_eq!(objs.len(), 1, "duplicate ids deduped: {objs:?}");
}

fn live_state_key(config: Value, key_id: &str, allowed: Vec<String>) -> duskrouter_server::AppState {
    let state = duskrouter_server::AppState::new();
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream_keys = Some(Arc::new(duskrouter_server::upstream::StaticUpstreamKeys(
        BTreeMap::from([
            ("local".to_string(), UP_KEY.to_string()),
            ("cloud".to_string(), UP_KEY.to_string()),
        ]),
    )));
    state.set_proxy_runtime(rt);
    state
        .with_config_value(config)
        .with_api_keys(vec![duskrouter_server::proxy::KeyEntry {
            key: "sk-dkr-callable-test".into(),
            grant: duskrouter_server::pipeline::KeyGrant {
                key_id: Some(key_id.into()),
                can_chat: true,
                allowed_models: allowed,
            },
        }])
        .with_csrf_token("csrf-repair")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_callable_names_advertised_and_repair_resolves() {
    let local = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Cleaned via custom name.")))
        .mount(&local)
        .await;
    let cloud = MockServer::start().await;
    let mut cfg = repair_config(&local.uri(), &cloud.uri());
    cfg["duskrouter"]["audio"] = json!({
        "transcription": ["local/whisper-x"],
        "transcriptionName": "dictation-local",
        "repairName": "dictation-cleanup"
    });
    let (base, handle) = spawn(live_state(cfg.clone())).await;
    let client = reqwest::Client::new();

    // /v1/models advertises both custom names with endpoint api fields.
    let resp = client.get(format!("{base}/v1/models")).bearer_auth(CLIENT_KEY).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let list: Value = resp.json().await.unwrap();
    let data = list["data"].as_array().expect("models list");
    let find = |id: &str| data.iter().find(|o| o["id"] == json!(id)).cloned();
    let tr = find("dictation-local").expect("transcription callable listed");
    assert_eq!(tr["api"], json!("audio"));
    assert_eq!(tr["provider"], json!("duskrouter"));
    let rp = find("dictation-cleanup").expect("repair callable listed");
    assert_eq!(rp["api"], json!("chat-completions"));
    assert_eq!(rp["name"], json!("dictation-cleanup"));
    assert_eq!(rp["capabilities"]["inputModalities"], json!(["text"]));
    assert_eq!(rp["capabilities"]["outputModalities"], json!(["text"]));
    assert_eq!(rp["provider"], json!("duskrouter"));

    // Single-model lookup agrees.
    for (id, api) in [("dictation-local", "audio"), ("dictation-cleanup", "chat-completions")] {
        let resp = client.get(format!("{base}/v1/models/{id}")).bearer_auth(CLIENT_KEY).send().await.unwrap();
        assert_eq!(resp.status(), 200, "lookup {id}");
        let obj: Value = resp.json().await.unwrap();
        assert_eq!(obj["id"], json!(id));
        assert_eq!(obj["api"], json!(api));
    }

    // Repair resolves the custom name (case-insensitive, prefix allowed)
    // to the profile tiers (simple tier here).
    for model in ["dictation-cleanup", "Dictation-Cleanup", "duskrouter/dictation-cleanup"] {
        let resp = client
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(CLIENT_KEY)
            .json(&json!({
                "model": model,
                "messages": [{"role": "user", "content": "book the room tomorrow"}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "repair via {model}");
        assert_eq!(
            resp.headers().get("x-duskrouter-model").unwrap(),
            "local/fast-repair",
            "custom name resolves to profile tiers"
        );
        let body: Value = resp.json().await.unwrap();
        assert_eq!(
            body["choices"][0]["message"]["content"],
            json!("Cleaned via custom name."),
            "custom name resolves to profile tiers: {body}"
        );
    }
    handle.abort();

    // Restricted key: only the ticked callable name is listed/lookupable.
    let state = live_state_key(cfg, "k-restricted", vec!["dictation-cleanup".to_string()]);
    let (base, handle) = spawn(state).await;
    let resp = client.get(format!("{base}/v1/models")).bearer_auth("sk-dkr-callable-test").send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let list: Value = resp.json().await.unwrap();
    let ids: Vec<&str> = list["data"].as_array().unwrap().iter().filter_map(|o| o["id"].as_str()).collect();
    assert!(ids.contains(&"dictation-cleanup"), "ticked callable listed: {ids:?}");
    assert!(!ids.contains(&"dictation-local"), "unticked callable hidden: {ids:?}");
    let resp = client.get(format!("{base}/v1/models/dictation-local")).bearer_auth("sk-dkr-callable-test").send().await.unwrap();
    assert_eq!(resp.status(), 404, "unticked callable lookup 404s (list/lookup parity)");
    let resp = client.get(format!("{base}/v1/models/dictation-cleanup")).bearer_auth("sk-dkr-callable-test").send().await.unwrap();
    assert_eq!(resp.status(), 200, "ticked callable lookup succeeds");
    handle.abort();
}

// ---------------------------------------------------------------------------
// Spokenly custom provider: repair callable name as a regular chat model
// ---------------------------------------------------------------------------

fn repair_chat_config(local_base: &str, cloud_base: &str) -> Value {
    let mut cfg = repair_config(local_base, cloud_base);
    cfg["duskrouter"]["audio"] = json!({"repairName": "dictation-repair"});
    cfg
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_completions_repair_callable_name_nonstream_and_models() {
    let local = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Hello world.")))
        .expect(1..)
        .mount_as_scoped(&local)
        .await;
    let cloud = MockServer::start().await;
    let _g2 = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("cloud cleaned")))
        .mount(&cloud)
        .await;
    let cfg = repair_chat_config(&local.uri(), &cloud.uri());
    let (base, handle) = spawn(live_state(cfg)).await;
    let client = reqwest::Client::new();

    // Advertised as a regular text chat model in list + lookup.
    let resp = client.get(format!("{base}/v1/models")).bearer_auth(CLIENT_KEY).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let list: Value = resp.json().await.unwrap();
    let rp = list["data"]
        .as_array()
        .expect("models list")
        .iter()
        .find(|o| o["id"] == json!("dictation-repair"))
        .expect("repair callable listed")
        .clone();
    assert_eq!(rp["api"], json!("chat-completions"));
    assert_eq!(rp["name"], json!("dictation-repair"));
    assert_eq!(rp["capabilities"]["inputModalities"], json!(["text"]));
    assert_eq!(rp["capabilities"]["outputModalities"], json!(["text"]));
    let resp = client
        .get(format!("{base}/v1/models/dictation-repair"))
        .bearer_auth(CLIENT_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "single-model lookup");
    let obj: Value = resp.json().await.unwrap();
    assert_eq!(obj["api"], json!("chat-completions"));
    assert_eq!(obj["name"], json!("dictation-repair"));
    assert_eq!(obj["capabilities"]["inputModalities"], json!(["text"]));
    assert_eq!(obj["capabilities"]["outputModalities"], json!(["text"]));

    // Exact live repro shape: chat completions with the custom name.
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": "um hello world"}],
            "stream": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "chat completions via repair callable name");
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "local/fast-repair"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["object"], json!("chat.completion"), "{body}");
    assert_eq!(body["model"], json!("dictation-repair"), "{body}");
    assert!(body["id"].as_str().is_some_and(|s| !s.is_empty()), "{body}");
    assert!(body["created"].as_i64().is_some(), "{body}");
    assert_eq!(body["choices"][0]["message"]["role"], json!("assistant"), "{body}");
    assert_eq!(body["choices"][0]["message"]["content"], json!("Hello world."), "{body}");
    assert_eq!(body["choices"][0]["finish_reason"], json!("stop"), "{body}");

    // Case-insensitive name and optional duskrouter/ prefix also delegate.
    for model in ["Dictation-Repair", "duskrouter/dictation-repair"] {
        let resp = client
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(CLIENT_KEY)
            .json(&json!({
                "model": model,
                "messages": [{"role": "user", "content": "um hello world"}],
                "stream": false
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "chat completions via {model}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["object"], json!("chat.completion"), "{body}");
        assert_eq!(body["choices"][0]["message"]["content"], json!("Hello world."), "{body}");
    }

    let received = local.received_requests().await.unwrap();
    assert_eq!(received.len(), 3, "all chat calls reached the repair upstream");
    for req in &received {
        let sent = body_str(req);
        assert!(sent.contains("\"reasoning_effort\":\"none\""), "no-thinking forced: {sent}");
        assert!(sent.contains("fast-repair"), "upstream model set: {sent}");
        assert!(sent.contains("hello world"), "dictated text forwarded: {sent}");
    }
    handle.abort();
}

// ---------------------------------------------------------------------------
// Decision recording: a repair execution must land in the Activity table
// (decision rows), with the served repair ref as the row model.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_repair_records_decision_row_for_served_model() {
    let local = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Cleaned text.")))
        .mount(&local)
        .await;
    let cloud = MockServer::start().await;
    // Unique model ref: repair rest/stats are process-global, so a
    // ref shared with parallel tests could be skipped as resting.
    let mut cfg = repair_config(&local.uri(), &cloud.uri());
    cfg["duskrouter"]["repair"]["tiers"][0]["models"] = json!(["local/decrow-model"]);
    cfg["duskrouter"]["repair"]["tiers"][1]["models"] = json!(["cloud/decrow-big"]);
    let dir = tempfile::TempDir::new().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    let (base, handle) = spawn(live_state_rt(cfg, Some(store.clone()))).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": "um book the room for tomorrow"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "local/decrow-model",
        "short text screens to the simple tier"
    );
    handle.abort();

    // record_decision is fire-and-forget; flush, then poll briefly for
    // the async writer under parallel-test load.
    store.flush().unwrap();
    let filter = duskrouter_server::store::DecisionFilter {
        router: Some("dictation-repair".to_string()),
        limit: 10,
        ..Default::default()
    };
    let mut rows = Vec::new();
    for _ in 0..50 {
        rows = store.decisions_query(&filter).unwrap();
        if !rows.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(rows.len(), 1, "one decision row for the repair execution");
    // Regression: repair rows must not break savings (NULL token columns
    // read as i64 errored the whole query) and must store the bare model
    // with conn separately (full ref made analytics{conn}/{model} double).
    let savings = store
        .savings_rows(None, None)
        .expect("savings_rows over a repair row");
    assert_eq!(savings.len(), 1);
    assert_eq!(savings[0].prompt_tokens, 0);
    assert_eq!(savings[0].cached_tokens, 0);
    assert_eq!(savings[0].completion_tokens, 0);
    assert_eq!(savings[0].model.as_deref(), Some("decrow-model"));
    assert_eq!(savings[0].conn.as_deref(), Some("local"));
    let by_conn = store
        .savings_rows_conn("local", None, None)
        .expect("savings_rows_conn over a repair row");
    assert_eq!(by_conn.len(), 1);
    assert_eq!(by_conn[0].prompt_tokens, 0);
    assert_eq!(by_conn[0].cached_tokens, 0);
    assert_eq!(by_conn[0].completion_tokens, 0);
    let row = &rows[0].row;
    assert_eq!(row.model.as_deref(), Some("decrow-model"));
    assert_eq!(row.conn.as_deref(), Some("local"));
    assert_eq!(row.prompt_tokens, Some(0));
    assert_eq!(row.cached_tokens, Some(0));
    assert_eq!(row.completion_tokens, Some(0));
    assert_eq!(row.status, "ok");
    assert_eq!(row.tier.as_deref(), Some("SIMPLE"));
    // Legacy NULL-token rows also survive via COALESCE in the savings queries.
    store
        .record_decision(duskrouter_server::store::DecisionRow {
            ts_ms: row.ts_ms,
            request_id: "repair-legacy-null-tokens".to_string(),
            conn: Some("local".to_string()),
            model: Some("decrow-model".to_string()),
            status: "ok".to_string(),
            attempts_json: "{}".to_string(),
            ..Default::default()
        })
        .unwrap();
    store.flush().unwrap();
    let mut all = Vec::new();
    for _ in 0..50 {
        all = store
            .savings_rows(None, None)
            .expect("savings_rows over a legacy NULL-token row");
        if all.iter().any(|r| r.request_id == "repair-legacy-null-tokens") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let legacy = all
        .iter()
        .find(|r| r.request_id == "repair-legacy-null-tokens")
        .expect("legacy row survives savings_rows");
    assert_eq!(legacy.prompt_tokens, 0);
    assert_eq!(legacy.cached_tokens, 0);
    assert_eq!(legacy.completion_tokens, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_completions_repair_callable_name_stream_sse() {
    let local = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Hello world.")))
        .expect(1..)
        .mount_as_scoped(&local)
        .await;
    let cloud = MockServer::start().await;
    let _g2 = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("cloud cleaned")))
        .mount(&cloud)
        .await;
    let cfg = repair_chat_config(&local.uri(), &cloud.uri());
    let (base, handle) = spawn(live_state(cfg)).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": "um hello world"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "streaming chat completions via repair callable name");
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "local/fast-repair"
    );
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.contains("text/event-stream"), "content-type: {ct}");
    let text = resp.text().await.unwrap();
    assert!(text.contains("chat.completion.chunk"), "chunk object: {text}");
    assert!(text.contains("\"role\":\"assistant\""), "delta role: {text}");
    assert!(text.contains("\"content\":\"Hello world.\""), "cleaned delta: {text}");
    assert!(text.contains("data: [DONE]"), "stream terminator: {text}");

    let received = local.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let sent = body_str(&received[0]);
    assert!(sent.contains("\"reasoning_effort\":\"none\""), "no-thinking forced: {sent}");
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_repair_endpoint_removed_returns_404() {
    let local = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Cleaned.")))
        .mount(&local)
        .await;
    let cloud = MockServer::start().await;
    let cfg = repair_config(&local.uri(), &cloud.uri());
    let (base, handle) = spawn(live_state(cfg)).await;
    let client = reqwest::Client::new();

    // The non-standard endpoint is gone: no route is registered.
    let resp = client
        .post(format!("{base}/v1/text/repair"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "dictation-repair",
            "messages": [{"role": "user", "content": "book the room tomorrow"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "removed endpoint must 404");

    // The legacy `{"text": ...}` shape is not accepted on chat
    // completions either: standard `messages` are required.
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({"model": "dictation-repair", "text": "book the room tomorrow"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "text-only body rejected, messages required");
    handle.abort();
}

// ---------------------------------------------------------------------------
// Connection-aware headers (live v0.1.12/0.1.13 regression)
// ---------------------------------------------------------------------------

/// Live bug: Go/Zen-backed repair candidates 400 `MissingSessionID`
/// because the repair path sent only Bearer + node-fetch UA. The
/// repair/quality call must carry the connection-aware headers the
/// chat router sends (`x-opencode-session` + duskrouter UA for Go),
/// while a non-Go kind keeps its existing headers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quality_test_go_candidate_sends_session_header_and_plain_kind_unchanged() {
    use wiremock::matchers::header_regex;

    // Go candidate: the mock only matches when the Go session header is
    // present (an unmatched request gets wiremock's 404, mirroring the
    // upstream `MissingSessionID` 400 that failed case S012 live).
    let go = MockServer::start().await;
    let _go_mock = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header_regex("x-opencode-session", ".+"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Go cleaned.")))
        .mount_as_scoped(&go)
        .await;
    let cfg = json!({
        "version": 1,
        "duskrouter": {
            "connections": {"local": {"type": "opencode-go", "baseUrl": go.uri()}},
            "repair": {
                "tiers": [{"name": "simple", "models": ["local/glm-5.3-flash"]}],
                "allowThinkingOnly": false,
                "screening": {"tieMarginP90": 5, "simpleMaxWords": 12}
            }
        }
    });
    let state = live_state(cfg.clone());
    let rt = state.proxy_runtime();
    let out = duskrouter_server::repair::run_quality_test(&cfg, &rt, "local/glm-5.3-flash", None)
        .await
        .unwrap_or_else(|e| panic!("Go repair quality test must carry x-opencode-session: {e}"));
    assert_eq!(out["model"], json!("local/glm-5.3-flash"), "request reached the Go upstream: {out}");

    let received = go.received_requests().await.unwrap();
    assert!(!received.is_empty(), "Go upstream was called");
    let req = &received[0];
    let header = |name: &str| {
        req.headers
            .get(name)
            .map(|v| v.to_str().unwrap_or("").to_string())
            .unwrap_or_default()
    };
    assert!(
        !header("x-opencode-session").is_empty(),
        "Go request must carry x-opencode-session"
    );
    assert_eq!(header("user-agent"), "duskrouter/1.0", "Go request uses duskrouter UA");
    assert_eq!(header("authorization"), format!("Bearer {UP_KEY}"), "Go API key still sent");

    // Non-Go kind keeps the previous repair headers: Bearer + node-fetch
    // UA and no Go session header.
    let cloud = MockServer::start().await;
    let _cloud_mock = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_json("Cloud cleaned.")))
        .mount(&cloud)
        .await;
    let cfg2 = json!({
        "version": 1,
        "duskrouter": {
            "connections": {"cloud": {"type": "openrouter", "baseUrl": cloud.uri()}},
            "repair": {
                "tiers": [{"name": "simple", "models": ["cloud/z-ai/glm-5.3-flash"]}],
                "allowThinkingOnly": false,
                "screening": {"tieMarginP90": 5, "simpleMaxWords": 12}
            }
        }
    });
    let state2 = live_state(cfg2.clone());
    let rt2 = state2.proxy_runtime();
    duskrouter_server::repair::run_quality_test(&cfg2, &rt2, "cloud/z-ai/glm-5.3-flash", None)
        .await
        .expect("non-Go repair quality test succeeds");
    let received2 = cloud.received_requests().await.unwrap();
    assert!(!received2.is_empty(), "non-Go upstream was called");
    let req2 = &received2[0];
    let header2 = |name: &str| {
        req2.headers
            .get(name)
            .map(|v| v.to_str().unwrap_or("").to_string())
            .unwrap_or_default()
    };
    assert_eq!(header2("user-agent"), "node-fetch/2.6.9", "non-Go keeps node-fetch UA");
    assert_eq!(header2("authorization"), format!("Bearer {UP_KEY}"));
    assert!(
        req2.headers.get("x-opencode-session").is_none(),
        "non-Go must not send the Go session header"
    );
}
