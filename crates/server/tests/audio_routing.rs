//! Audio routing integration tests (offline wiremock only, dummy keys).
//!
//! Covers contract cases (a)-(f): local fail -> ElevenLabs translation,
//! local+ElevenLabs fail -> OpenRouter, direct ref no fallback, OpenAI
//! speech bytes identical + default mp3, ElevenLabs speech shape +
//! bad-voice 400, auth/validation 401/400s.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const CLIENT_KEY: &str = "sk-dkr-audio";
const EL_KEY: &str = "sk-el-dummy";
const OR_KEY: &str = "sk-or-dummy";

fn tag_model(base: &str, tag: &str) -> String {
    format!("{base}-{tag}")
}

fn audio_config_tagged(local_base: &str, el_base: &str, or_base: &str, tag: &str) -> Value {
    let local_model = tag_model("dictation-local-cohere", tag);
    let scribe_model = tag_model("scribe_v3", tag);
    let or_model = tag_model("microsoft/mai-transcribe-2.5", tag);
    let speech_model = tag_model("eleven_multilingual_v2", tag);
    json!({
        "version": 1,
        "duskrouter": {
            "connections": {
                "local": {"type": "custom", "baseUrl": local_base},
                "elevenlabs": {"type": "elevenlabs", "baseUrl": el_base},
                "openrouter": {"type": "openrouter", "baseUrl": or_base}
            },
            "audio": {
                "transcription": [
                    format!("local/{local_model}"),
                    format!("elevenlabs/{scribe_model}"),
                    format!("openrouter/{or_model}")
                ],
                "speech": [
                    format!("local/{local_model}"),
                    format!("elevenlabs/{speech_model}")
                ]
            }
        }
    })
}

fn test_keys() -> Arc<dyn duskrouter_server::upstream::UpstreamKeySource> {
    Arc::new(duskrouter_server::upstream::StaticUpstreamKeys(BTreeMap::from([
        ("elevenlabs".to_string(), EL_KEY.to_string()),
        ("openrouter".to_string(), OR_KEY.to_string()),
    ])))
}

fn live_state(
    config: Value,
    keys: Arc<dyn duskrouter_server::upstream::UpstreamKeySource>,
) -> duskrouter_server::AppState {
    let state = duskrouter_server::AppState::new();
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream_keys = Some(keys);
    state.set_proxy_runtime(rt);
    state.with_config_value(config)
        .with_api_keys(vec![duskrouter_server::proxy::KeyEntry {
            key: CLIENT_KEY.into(),
            grant: duskrouter_server::pipeline::KeyGrant::unrestricted(Some("k-audio".into()), true),
        }])
        .with_csrf_token("csrf-audio")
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

fn header_str(req: &Request, name: &str) -> String {
    req.headers
        .get(name)
        .map(|v| v.to_str().unwrap_or("").to_string())
        .unwrap_or_default()
}

fn body_str(req: &Request) -> String {
    String::from_utf8_lossy(&req.body).into_owned()
}

/// (a) local 500 -> ElevenLabs gets translated request with xi-api-key,
/// result maps to {"text": ...}.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transcription_falls_back_to_elevenlabs_with_translation() {
    let local = MockServer::start().await;
    let _guard = Mock::given(method("POST"))
        .and(path("/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&local)
        .await;
    let el = MockServer::start().await;
    let _guard = Mock::given(method("POST"))
        .and(path("/speech-to-text"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "text": "hello world",
            "language_code": "eng",
            "audio_duration_secs": 1.2,
            "words": [
                {"text": "hello", "start": 0.0, "end": 0.4, "type": "word"},
                {"text": " ", "start": 0.4, "end": 0.45, "type": "spacing"},
                {"text": "world", "start": 0.5, "end": 0.9, "type": "word"}
            ]
        })))
        .expect(1..)
        .mount_as_scoped(&el)
        .await;
    let or = MockServer::start().await;
    let cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "a");
    let (base, handle) = spawn(live_state(cfg, test_keys())).await;

    let file_part = reqwest::multipart::Part::bytes(b"fakewav".to_vec())
        .file_name("clip.wav")
        .mime_str("audio/wav")
        .unwrap();
    let form = reqwest::multipart::Form::new()
        .part("file", file_part)
        .text("model", "dictation-local")
        .text("language", "en");
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/audio/transcriptions"))
        .bearer_auth(CLIENT_KEY)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "elevenlabs/scribe_v3-a"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body, json!({"text": "hello world"}));

    let received = el.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let req = &received[0];
    assert_eq!(header_str(req, "xi-api-key"), EL_KEY);
    assert_eq!(header_str(req, "authorization"), "");
    let text = body_str(req);
    assert!(text.contains("name=\"model_id\""), "body: {text}");
    assert!(text.contains("scribe_v3-a"), "body: {text}");
    assert!(text.contains("fakewav"), "body: {text}");
    assert!(text.contains("language_code"), "body: {text}");
    assert!(text.contains("tag_audio_events"), "body: {text}");
    assert!(text.contains("false"), "body: {text}");
    handle.abort();
}

/// (b) local+ElevenLabs fail -> OpenRouter gets model
/// microsoft/mai-transcribe-2.5 with Bearer; text format maps to plain
/// text (upstream asked for json).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transcription_falls_back_to_openrouter_with_bearer_and_model() {
    let local = MockServer::start().await;
    let _guard = Mock::given(method("POST"))
        .and(path("/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&local)
        .await;
    let el = MockServer::start().await;
    let _guard = Mock::given(method("POST"))
        .and(path("/speech-to-text"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&el)
        .await;
    let or = MockServer::start().await;
    let _guard = Mock::given(method("POST"))
        .and(path("/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "from openrouter"})))
        .expect(1..)
        .mount_as_scoped(&or)
        .await;
    let cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "b");
    let (base, handle) = spawn(live_state(cfg, test_keys())).await;

    let file_part = reqwest::multipart::Part::bytes(b"fakewav".to_vec())
        .file_name("clip.wav")
        .mime_str("audio/wav")
        .unwrap();
    let form = reqwest::multipart::Form::new()
        .part("file", file_part)
        .text("model", "transcribe")
        .text("response_format", "text");
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/audio/transcriptions"))
        .bearer_auth(CLIENT_KEY)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "openrouter/microsoft/mai-transcribe-2.5-b"
    );
    let body = resp.text().await.unwrap();
    assert_eq!(body, "from openrouter");

    let received = or.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let req = &received[0];
    assert_eq!(header_str(req, "authorization"), format!("Bearer {OR_KEY}"));
    let text = body_str(req);
    assert!(text.contains("microsoft/mai-transcribe-2.5-b"), "body: {text}");
    assert!(text.contains("name=\"response_format\""), "body: {text}");
    handle.abort();
}

/// (c) direct ref: no fallback past the named candidate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_ref_means_no_fallback() {
    let local = MockServer::start().await;
    let _guard = Mock::given(method("POST"))
        .and(path("/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&local)
        .await;
    let el = MockServer::start().await;
    let _guard = Mock::given(method("POST"))
        .and(path("/speech-to-text"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "should not happen"})))
        .mount(&el)
        .await;
    let or = MockServer::start().await;
    let cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "c");
    let (base, handle) = spawn(live_state(cfg, test_keys())).await;

    let file_part = reqwest::multipart::Part::bytes(b"fakewav".to_vec())
        .file_name("clip.wav")
        .mime_str("audio/wav")
        .unwrap();
    let form = reqwest::multipart::Form::new()
        .part("file", file_part)
        .text("model", "duskrouter/local/dictation-local-cohere-c");
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/audio/transcriptions"))
        .bearer_auth(CLIENT_KEY)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_ne!(resp.status(), 200);
    let _ = resp.text().await;
    assert_eq!(el.received_requests().await.unwrap().len(), 0);
    handle.abort();
}

/// (d) speech OpenAI-shaped: bytes identical, default response_format mp3,
/// keyless local sends no Authorization.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn speech_openai_shaped_bytes_and_default_mp3() {
    let local = MockServer::start().await;
    let _guard = Mock::given(method("POST"))
        .and(path("/audio/speech"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(vec![1u8, 2, 3, 4, 5], "audio/mpeg"),
        )
        .expect(1..)
        .mount_as_scoped(&local)
        .await;
    let el = MockServer::start().await;
    let or = MockServer::start().await;
    let cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "d");
    let (base, handle) = spawn(live_state(cfg, test_keys())).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/audio/speech"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({"model": "dictation-local", "input": "say this", "voice": "alloy"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "local/dictation-local-cohere-d"
    );
    assert_eq!(resp.headers().get("content-type").unwrap(), "audio/mpeg");
    let bytes = resp.bytes().await.unwrap();
    assert_eq!(&bytes[..], &[1u8, 2, 3, 4, 5]);

    let received = local.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let req = &received[0];
    assert_eq!(header_str(req, "authorization"), "");
    let body: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(body["model"], "dictation-local-cohere-d");
    assert_eq!(body["response_format"], "mp3");
    assert_eq!(body["input"], "say this");
    handle.abort();
}

/// (e) ElevenLabs speech: path/query/body translation; bad voice -> 400
/// with no upstream call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn speech_elevenlabs_translation_and_bad_voice() {
    let local = MockServer::start().await;
    let _guard = Mock::given(method("POST"))
        .and(path("/audio/speech"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&local)
        .await;
    let el = MockServer::start().await;
    let _guard = Mock::given(method("POST"))
        .and(path("/text-to-speech/voice42"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![9u8, 9, 9], "audio/mpeg"))
        .expect(1..)
        .mount_as_scoped(&el)
        .await;
    let or = MockServer::start().await;
    let cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "e");
    let (base, handle) = spawn(live_state(cfg, test_keys())).await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/v1/audio/speech"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "elevenlabs/eleven_multilingual_v2-e",
            "input": "hello there",
            "voice": "voice42",
            "response_format": "wav",
            "speed": 1.25
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-duskrouter-model").unwrap(),
        "elevenlabs/eleven_multilingual_v2-e"
    );
    let bytes = resp.bytes().await.unwrap();
    assert_eq!(&bytes[..], &[9u8, 9, 9]);

    let received = el.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let req = &received[0];
    assert_eq!(header_str(req, "xi-api-key"), EL_KEY);
    let url = req.url.to_string();
    assert!(url.contains("output_format=wav_24000"), "url: {url}");
    let body: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(body["text"], "hello there");
    assert_eq!(body["model_id"], "eleven_multilingual_v2-e");
    assert_eq!(body["voice_settings"]["speed"], 1.25);

    // Bad voice: 400 and no new upstream call.
    let before = el.received_requests().await.unwrap().len();
    let resp = client
        .post(format!("{base}/v1/audio/speech"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "elevenlabs/eleven_multilingual_v2-e",
            "input": "hello there",
            "voice": "bad/voice",
            "response_format": "mp3"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let _ = resp.text().await;
    assert_eq!(el.received_requests().await.unwrap().len(), before);
    handle.abort();
}

/// (f) no bearer -> 401; response_format=srt -> 400; missing file -> 400.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_auth_and_validation_errors() {
    let local = MockServer::start().await;
    let el = MockServer::start().await;
    let or = MockServer::start().await;
    let cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "f");
    let (base, handle) = spawn(live_state(cfg, test_keys())).await;
    let client = reqwest::Client::new();

    // No bearer -> 401.
    let resp = client
        .post(format!("{base}/v1/audio/speech"))
        .json(&json!({"model": "dictation-local", "input": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let _ = resp.text().await;

    // response_format=srt -> 400, no upstream call.
    let resp = client
        .post(format!("{base}/v1/audio/transcriptions"))
        .bearer_auth(CLIENT_KEY)
        .multipart(
            reqwest::multipart::Form::new()
                .part(
                    "file",
                    reqwest::multipart::Part::bytes(b"fakewav".to_vec())
                        .file_name("clip.wav")
                        .mime_str("audio/wav")
                        .unwrap(),
                )
                .text("model", "dictation-local")
                .text("response_format", "srt"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let _ = resp.text().await;
    assert_eq!(local.received_requests().await.unwrap().len(), 0);

    // Missing file -> 400.
    let form = reqwest::multipart::Form::new().text("model", "dictation-local");
    let resp = client
        .post(format!("{base}/v1/audio/transcriptions"))
        .bearer_auth(CLIENT_KEY)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let _ = resp.text().await;
    assert_eq!(local.received_requests().await.unwrap().len(), 0);
    handle.abort();
}

/// Empty chain -> 400 no-capacity (no fallback possible) AND the
/// vtt passthrough: OpenAI-shaped upstream WEBVTT bytes come back
/// byte-identical as plain text, not wrapped in {text} JSON.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_chain_400_and_vtt_plain_passthrough() {
    let local = MockServer::start().await;
    let _g0 = Mock::given(method("POST"))
        .and(path("/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&local)
        .await;
    let el = MockServer::start().await;
    let or = MockServer::start().await;
    let cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "g");
    let (base, handle) = spawn(live_state(cfg.clone(), test_keys())).await;
    let client = reqwest::Client::new();
    let mk_form = |format: &str| {
        reqwest::multipart::Form::new()
            .part(
                "file",
                reqwest::multipart::Part::bytes(b"fakewav".to_vec())
                    .file_name("clip.wav")
                    .mime_str("audio/wav")
                    .unwrap(),
            )
            .text("model", "dictation-local")
            .text("response_format", format.to_string())
    };

    // Empty chain: strip both audio chains from config -> 400.
    let mut empty = cfg.clone();
    empty["duskrouter"]["audio"]["transcription"] = json!([]);
    empty["duskrouter"]["audio"]["speech"] = json!([]);
    let (base2, handle2) = spawn(live_state(empty, test_keys())).await;
    let resp = client
        .post(format!("{base2}/v1/audio/transcriptions"))
        .bearer_auth(CLIENT_KEY)
        .multipart(mk_form("json"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "empty chain must 400 no-capacity");
    let _ = resp.text().await;
    assert_eq!(local.received_requests().await.unwrap().len(), 0);
    handle2.abort();

    // vtt: local upstream returns plain WEBVTT bytes -> passthrough.
    let vtt_local = MockServer::start().await;
    let _g1 = Mock::given(method("POST"))
        .and(path("/audio/transcriptions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("WEBVTT\n\n00:00.000 --> 00:01.000\nhello vtt\n", "text/vtt"),
        )
        .mount(&vtt_local)
        .await;
    let cfg2 = audio_config_tagged(&vtt_local.uri(), &el.uri(), &or.uri(), "g-vtt");
    let (base3, handle3) = spawn(live_state(cfg2, test_keys())).await;
    let resp = client
        .post(format!("{base3}/v1/audio/transcriptions"))
        .bearer_auth(CLIENT_KEY)
        .multipart(mk_form("vtt"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let ct = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(ct.starts_with("text/"), "vtt must not be JSON-labelled: {ct}");
    let body = resp.text().await.unwrap();
    assert!(body.starts_with("WEBVTT"), "vtt bytes pass through: {body:?}");
    assert!(!body.trim_start().starts_with('{'), "vtt must not be {{text}} JSON: {body:?}");
    handle3.abort();
    handle.abort();
}

/// Bad voice / bad response_format on the ElevenLabs speech branch must
/// still record exactly one decision row per request (one row per
/// request contract), while the 400 body stays unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn speech_bad_voice_and_format_record_decision_rows() {
    let local = MockServer::start().await;
    let el = MockServer::start().await;
    let _guard = Mock::given(method("POST"))
        .and(path("/text-to-speech/voice42"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![9u8, 9, 9], "audio/mpeg"))
        .mount(&el)
        .await;
    let or = MockServer::start().await;
    let cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "h");

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    let state = duskrouter_server::AppState::new();
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream_keys = Some(test_keys());
    rt.store = Some(store.clone());
    state.set_proxy_runtime(rt);
    let state = state
        .with_config_value(cfg)
        .with_api_keys(vec![duskrouter_server::proxy::KeyEntry {
            key: CLIENT_KEY.into(),
            grant: duskrouter_server::pipeline::KeyGrant::unrestricted(Some("k-audio".into()), true),
        }])
        .with_csrf_token("csrf-audio");
    let (base, handle) = spawn(state).await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/v1/audio/speech"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "elevenlabs/eleven_multilingual_v2-h",
            "input": "say this",
            "voice": "bad/voice"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let _ = resp.text().await;

    let resp = client
        .post(format!("{base}/v1/audio/speech"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "elevenlabs/eleven_multilingual_v2-h",
            "input": "say this",
            "voice": "voice42",
            "response_format": "bogusfmt"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let _ = resp.text().await;
    handle.abort();

    assert_eq!(el.received_requests().await.unwrap().len(), 0);
    store.flush().unwrap();
    let rows = store
        .decisions_query(&duskrouter_server::store::DecisionFilter {
            tier: Some("speech".into()),
            limit: 50,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(rows.len(), 2, "one row per bad request: {:?}", rows.iter().map(|r| &r.row.request_id).collect::<Vec<_>>());
    for rec in &rows {
        assert_eq!(rec.row.status, "error");
        assert_eq!(rec.row.error_class.as_deref(), Some("bad_request"));
        assert_eq!(rec.row.prompt_tokens, Some(0));
        assert_eq!(rec.row.completion_tokens, Some(0));
        assert_eq!(rec.row.est_cost, None);
    }
    store.shutdown().unwrap();
}

// ------------------------------------------------------------------
// FIX-B (security audit): fail-closed budget grant, capped upstream
// transcription body, secret-free error surface, SSRF-block /
// cross-host redirect, >32 MiB request -> 413.

fn state_with_key(
    config: Value,
    keys: Arc<dyn duskrouter_server::upstream::UpstreamKeySource>,
    key: &str,
    can_chat: bool,
) -> duskrouter_server::AppState {
    let state = duskrouter_server::AppState::new();
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream_keys = Some(keys);
    state.set_proxy_runtime(rt);
    state
        .with_config_value(config)
        .with_api_keys(vec![duskrouter_server::proxy::KeyEntry {
            key: key.into(),
            grant: duskrouter_server::pipeline::KeyGrant::unrestricted(Some("k-audio".into()), can_chat),
        }])
        .with_csrf_token("csrf-audio")
}

struct AlwaysOverBudget;

impl duskrouter_server::pipeline::BudgetChecker for AlwaysOverBudget {
    fn check_budget(
        &self,
        _grant: &duskrouter_server::pipeline::KeyGrant,
    ) -> Result<(), u64> {
        Err(3600)
    }
}

fn state_with_budget(config: Value) -> duskrouter_server::AppState {
    let state = duskrouter_server::AppState::new();
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream_keys = Some(test_keys());
    rt.budget = Arc::new(AlwaysOverBudget);
    state.set_proxy_runtime(rt);
    state
        .with_config_value(config)
        .with_api_keys(vec![duskrouter_server::proxy::KeyEntry {
            key: CLIENT_KEY.into(),
            grant: duskrouter_server::pipeline::KeyGrant::unrestricted(Some("k-audio".into()), true),
        }])
        .with_csrf_token("csrf-audio")
}

fn speech_json(base: &str) -> Value {
    json!({"model": "dictation-local", "input": "say this"})
}

/// can_chat=false -> 403 on /v1/* (auth middleware), zero upstream calls.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_chat_key_forbidden_on_audio() {
    let local = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/audio/speech"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![1u8], "audio/mpeg"))
        .mount(&local)
        .await;
    let el = MockServer::start().await;
    let or = MockServer::start().await;
    let cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "i");
    let state = state_with_key(cfg, test_keys(), "sk-dkr-nochat", false);
    let (base, handle) = spawn(state).await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/audio/speech"))
        .bearer_auth("sk-dkr-nochat")
        .json(&speech_json(&base))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
    let _ = resp.text().await;
    assert_eq!(local.received_requests().await.unwrap().len(), 0);
    handle.abort();
}

/// Budget exhausted -> 402, zero upstream calls.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn budget_exhausted_returns_402() {
    let local = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/audio/speech"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![1u8], "audio/mpeg"))
        .mount(&local)
        .await;
    let el = MockServer::start().await;
    let or = MockServer::start().await;
    let cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "j");
    let (base, handle) = spawn(state_with_budget(cfg)).await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/audio/speech"))
        .bearer_auth(CLIENT_KEY)
        .json(&speech_json(&base))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 402);
    let _ = resp.text().await;
    assert_eq!(local.received_requests().await.unwrap().len(), 0);
    handle.abort();
}

/// >32 MiB request body -> 413 from the body-cap middleware.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_request_body_rejected_413() {
    let local = MockServer::start().await;
    let el = MockServer::start().await;
    let or = MockServer::start().await;
    let cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "k");
    let (base, handle) = spawn(live_state(cfg, test_keys())).await;
    let big = vec![b'a'; 33 * 1024 * 1024];
    // Race: body-cap middleware may 413 and close before reqwest finishes
    // writing 33 MiB, so send() can Err (connection reset) instead of
    // returning the 413 — both mean the over-cap request was rejected.
    match reqwest::Client::new()
        .post(format!("{base}/v1/audio/speech"))
        .bearer_auth(CLIENT_KEY)
        .body(big)
        .send()
        .await
    {
        Ok(resp) => {
            assert_eq!(resp.status(), 413, "over-cap audio request must 413");
            let _ = resp.text().await;
        }
        Err(_early_close) => {}
    }
    assert_eq!(local.received_requests().await.unwrap().len(), 0);
    handle.abort();
}

/// Upstream 500 carrying secret-shaped body -> client error is
/// secret-free (never forwards upstream body or raw reqwest text).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upstream_secret_body_never_echoed() {
    const SECRET: &str = "sk-secret-leak-1234567890";
    let local = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/audio/transcriptions"))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_raw(format!("fatal: key {SECRET} revoked"), "text/plain"),
        )
        .mount(&local)
        .await;
    let el = MockServer::start().await;
    let or = MockServer::start().await;
    let _g2 = Mock::given(method("POST"))
        .and(path("/speech-to-text"))
        .respond_with(ResponseTemplate::new(500).set_body_raw(format!("el {SECRET}"), "text/plain"))
        .mount(&el)
        .await;
    let _g3 = Mock::given(method("POST"))
        .and(path("/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(500).set_body_raw(format!("or {SECRET}"), "text/plain"))
        .mount(&or)
        .await;
    let cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "l");
    let (base, handle) = spawn(live_state(cfg, test_keys())).await;
    let form = reqwest::multipart::Form::new()
        .part(
            "file",
            reqwest::multipart::Part::bytes(b"fakewav".to_vec())
                .file_name("clip.wav")
                .mime_str("audio/wav")
                .unwrap(),
        )
        .text("model", "dictation-local");
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/audio/transcriptions"))
        .bearer_auth(CLIENT_KEY)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_ne!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(!body.contains(SECRET), "client error must not echo upstream secret: {body}");
    assert!(!body.contains("fatal"), "client error must not echo upstream body: {body}");
    handle.abort();
}

/// Oversized upstream transcription body (>32 MiB) rejected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_upstream_transcription_rejected() {
    let local = MockServer::start().await;
    let _g = Mock::given(method("POST"))
        .and(path("/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            vec![b'x'; 33 * 1024 * 1024],
            "application/json",
        ))
        .mount(&local)
        .await;
    let el = MockServer::start().await;
    let or = MockServer::start().await;
    let _g2 = Mock::given(method("POST"))
        .and(path("/speech-to-text"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "should not reach"})))
        .mount(&el)
        .await;
    let cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "m");
    let (base, handle) = spawn(live_state(cfg, test_keys())).await;
    let form = reqwest::multipart::Form::new()
        .part(
            "file",
            reqwest::multipart::Part::bytes(b"fakewav".to_vec())
                .file_name("clip.wav")
                .mime_str("audio/wav")
                .unwrap(),
        )
        .text("model", "duskrouter/local/dictation-local-cohere-m");
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/audio/transcriptions"))
        .bearer_auth(CLIENT_KEY)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_ne!(resp.status(), 200, "oversized upstream transcription must be rejected");
    let _ = resp.text().await;
    assert_eq!(el.received_requests().await.unwrap().len(), 0, "direct ref: no fallback past capped candidate");
    handle.abort();
}

/// SSRF-block: metadata-literal connection URL never fetched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ssrf_metadata_connection_blocked() {
    let local = MockServer::start().await;
    let el = MockServer::start().await;
    let or = MockServer::start().await;
    let mut cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "n");
    cfg["duskrouter"]["connections"]["local"]["baseUrl"] =
        json!("http://169.254.169.254/latest/meta-data");
    let (base, handle) = spawn(live_state(cfg, test_keys())).await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/audio/speech"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({"model": "duskrouter/local/dictation-local-cohere-n", "input": "say this"}))
        .send()
        .await
        .unwrap();
    assert_ne!(resp.status(), 200, "metadata-literal connection must be blocked");
    let body = resp.text().await.unwrap();
    assert!(!body.contains("169.254"), "client error must not echo resolver detail: {body}");
    assert_eq!(local.received_requests().await.unwrap().len(), 0);
    assert_eq!(el.received_requests().await.unwrap().len(), 0);
    handle.abort();
}

/// Cross-host redirect -> rejected/downgraded (never followed to the
/// other host; client gets failure, second host sees zero calls).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_host_redirect_not_followed() {
    let local = MockServer::start().await;
    let other = MockServer::start().await;
    let _g2 = Mock::given(method("POST"))
        .and(path("/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "other-host"})))
        .mount(&other)
        .await;
    let _g = Mock::given(method("POST"))
        .and(path("/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(302).append_header("Location", other.uri()))
        .mount(&local)
        .await;
    let el = MockServer::start().await;
    let or = MockServer::start().await;
    let cfg = audio_config_tagged(&local.uri(), &el.uri(), &or.uri(), "o");
    let (base, handle) = spawn(live_state(cfg, test_keys())).await;
    let form = reqwest::multipart::Form::new()
        .part(
            "file",
            reqwest::multipart::Part::bytes(b"fakewav".to_vec())
                .file_name("clip.wav")
                .mime_str("audio/wav")
                .unwrap(),
        )
        .text("model", "duskrouter/local/dictation-local-cohere-o");
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/audio/transcriptions"))
        .bearer_auth(CLIENT_KEY)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_ne!(resp.status(), 200, "cross-host redirect must not yield other-host body");
    let _ = resp.text().await;
    assert_eq!(other.received_requests().await.unwrap().len(), 0, "cross-host redirect never followed");
    handle.abort();
}
