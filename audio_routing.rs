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

fn audio_config(local_base: &str, el_base: &str, or_base: &str) -> Value {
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
                    "local/dictation-local-cohere",
                    "elevenlabs/scribe_v3",
                    "openrouter/microsoft/mai-transcribe-2.5"
                ],
                "speech": [
                    "local/dictation-local-cohere",
                    "elevenlabs/eleven_multilingual_v2"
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
            grant: duskrouter_server::pipeline::KeyGrant {
                key_id: Some("k-audio".into()),
                can_chat: true,
            },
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
    let cfg = audio_config(&local.uri(), &el.uri(), &or.uri());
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
        "elevenlabs/scribe_v3"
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
    assert!(text.contains("scribe_v3"), "body: {text}");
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
    let cfg = audio_config(&local.uri(), &el.uri(), &or.uri());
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
        "openrouter/microsoft/mai-transcribe-2.5"
    );
    let body = resp.text().await.unwrap();
    assert_eq!(body, "from openrouter");

    let received = or.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let req = &received[0];
    assert_eq!(header_str(req, "authorization"), format!("Bearer {OR_KEY}"));
    let text = body_str(req);
    assert!(text.contains("microsoft/mai-transcribe-2.5"), "body: {text}");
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
    let cfg = audio_config(&local.uri(), &el.uri(), &or.uri());
    let (base, handle) = spawn(live_state(cfg, test_keys())).await;

    let file_part = reqwest::multipart::Part::bytes(b"fakewav".to_vec())
        .file_name("clip.wav")
        .mime_str("audio/wav")
        .unwrap();
    let form = reqwest::multipart::Form::new()
        .part("file", file_part)
        .text("model", "duskrouter/local/dictation-local-cohere");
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
    let cfg = audio_config(&local.uri(), &el.uri(), &or.uri());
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
        "local/dictation-local-cohere"
    );
    assert_eq!(resp.headers().get("content-type").unwrap(), "audio/mpeg");
    let bytes = resp.bytes().await.unwrap();
    assert_eq!(&bytes[..], &[1u8, 2, 3, 4, 5]);

    let received = local.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let req = &received[0];
    assert_eq!(header_str(req, "authorization"), "");
    let body: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(body["model"], "dictation-local-cohere");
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
    let cfg = audio_config(&local.uri(), &el.uri(), &or.uri());
    let (base, handle) = spawn(live_state(cfg, test_keys())).await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/v1/audio/speech"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "elevenlabs/eleven_multilingual_v2",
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
        "elevenlabs/eleven_multilingual_v2"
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
    assert_eq!(body["model_id"], "eleven_multilingual_v2");
    assert_eq!(body["voice_settings"]["speed"], 1.25);

    // Bad voice: 400 and no new upstream call.
    let before = el.received_requests().await.unwrap().len();
    let resp = client
        .post(format!("{base}/v1/audio/speech"))
        .bearer_auth(CLIENT_KEY)
        .json(&json!({
            "model": "elevenlabs/eleven_multilingual_v2",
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
    let cfg = audio_config(&local.uri(), &el.uri(), &or.uri());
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
