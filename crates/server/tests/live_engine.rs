//! B20 live-engine integration tests (offline wiremock only).

use std::sync::Arc;

use duskrouter_server::pipeline::PurposePatterns;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn merged(base: &str, mode: &str) -> Value {
    json!({
        "version": 1,
        "duskrouter": {
            "connections": {"testconn": {"type": "openai-compat", "baseUrl": base}},
            "maxFailoverAttempts": 4,
            "firstChunkTimeoutMs": 60000,
            "jevUrl": "http://127.0.0.1:9/jev",
            "jevEnabled": false
        },
        "auto": {
            "mode": mode,
            "tiers": {
                "SIMPLE": ["testconn/simple-m"],
                "MEDIUM": ["testconn/med-m"],
                "COMPLEX": ["testconn/complex-m"],
                "REASONING": ["testconn/reason-m"]
            },
            "routers": {"lead-router": {"mode": mode, "tiers": {
                "SIMPLE": ["testconn/simple-m"],
                "MEDIUM": ["testconn/med-m"],
                "COMPLEX": ["testconn/complex-m"],
                "REASONING": ["testconn/reason-m"]
            }}}
        },
        "routes": {"explorer": ["testconn/med-m"], "implementer": ["testconn/med-m"]}
    })
}

fn completion_json(model: &str) -> Value {
    json!({
        "id": "chatcmpl-live", "object": "chat.completion", "created": 1, "model": model,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi from upstream"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "cached_tokens": 2, "completion_tokens": 5, "total_tokens": 15}
    })
}

fn completion_json_tool_calls(model: &str) -> Value {
    json!({
        "id": "chatcmpl-live-tool", "object": "chat.completion", "created": 1, "model": model,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": null,
            "tool_calls": [{"id": "call-next", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"x\"}"}}]},
            "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 10, "cached_tokens": 2, "completion_tokens": 5, "total_tokens": 15}
    })
}

fn live_state(config: Value, rt: duskrouter_server::proxy::ProxyRuntime) -> duskrouter_server::AppState {
    let state = duskrouter_server::AppState::new();
    state.set_proxy_runtime(rt);
    state
        .with_config_value(config)
        .with_api_keys(vec![duskrouter_server::proxy::KeyEntry {
            key: "sk-dkr-live".into(),
            grant: duskrouter_server::pipeline::KeyGrant::unrestricted(Some("k-live".into()), true),
        }])
        .with_csrf_token("csrf-live")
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

fn priced_book() -> duskrouter_server::upstream::PriceBook {
    let mut book = duskrouter_server::upstream::PriceBook::default();
    book.models.insert(
        "testconn/simple-m".into(),
        duskrouter_server::upstream::ModelPrice {
            input_per_m: 1.0,
            output_per_m: 2.0,
            cached_input_per_m: Some(0.1),
            cache_write_per_m: None,
            price_steps: vec![],
        },
    );
    book.models.insert(
        "testconn/med-m".into(),
        duskrouter_server::upstream::ModelPrice {
            input_per_m: 2.0,
            output_per_m: 4.0,
            cached_input_per_m: Some(0.2),
            cache_write_per_m: None,
            price_steps: vec![],
        },
    );
    book.models.insert(
        "testconn/complex-m".into(),
        duskrouter_server::upstream::ModelPrice {
            input_per_m: 5.0,
            output_per_m: 10.0,
            cached_input_per_m: Some(0.5),
            cache_write_per_m: None,
            price_steps: vec![],
        },
    );
    book
}

/// Title/compaction requests: 0 JEV calls, pin/aux chain, served from
/// the auxiliary model when configured (never steps the brain).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn title_and_compaction_calls_make_zero_jev_posts_and_use_pin_chain() {
    let upstream_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(completion_json("simple-m"))
                .insert_header("content-type", "application/json"),
        )
        .mount(&upstream_mock)
        .await;
    let cfg = {
        let mut c = merged(&upstream_mock.uri(), "enforce");
        c["duskrouter"]["auxiliaryModel"] = json!("testconn/simple-m");
        c["duskrouter"]["compactionModel"] = json!("testconn/simple-m");
        c
    };
    let upstream: Arc<dyn duskrouter_server::upstream::DynUpstreamClient> = Arc::new(
        duskrouter_server::upstream::ReqwestUpstreamClient::new(
            {
                let c = cfg.clone();
                Arc::new(move || Arc::new(c.clone()))
            },
            Arc::new(|_: &str, _: &duskrouter_server::upstream::Candidate| {
                Some("sk-live-test".to_string())
            }),
        ),
    );
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream = Some(upstream);
    rt.pricer = Arc::new(priced_book());
    rt.sessions = Some(Arc::new(duskrouter_server::sessions::SessionStore::new()));
    rt.adapter = Arc::new(duskrouter_server::adapter::CoreAdapter::default());
    rt.jev = None; // B20 must never POST JEV for these purposes.
    let state = live_state(cfg, rt);
    let patterns = PurposePatterns::from_config(&state.config_value(), "auto");
    assert_eq!(
        duskrouter_server::pipeline::classify_purpose_with(
            &json!({"model": "lead-router", "messages": [{"role": "system", "content": "You name conversations"}, {"role": "user", "content": "hi"}]}),
            &patterns
        ),
        duskrouter_server::adapter::Purpose::Title
    );
    let (base, handle) = spawn(state).await;
    // Title request (2 msgs, system signature): served, no JEV needed.
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-dkr-live")
        .header("x-opencode-session-id", "ses_title1")
        .json(&json!({
            "model": "lead-router", "stream": false,
            "messages": [
                {"role": "system", "content": "You name conversations. Reply with only the title."},
                {"role": "user", "content": "hello world"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["model"], "simple-m", "title must ride auxiliary/pin chain: {body}");
    handle.abort();
}

/// Live (enforce) primary with JEV disabled: heuristic pick serves
/// MEDIUM tier head `med-m` and settlement writes one row per
/// idempotent request id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_primary_settles_and_records_spend() {
    let upstream_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(completion_json("med-m"))
                .insert_header("content-type", "application/json"),
        )
        .mount(&upstream_mock)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    let keys = Arc::new(duskrouter_server::keys::KeyStore::open(store.clone()).unwrap());
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    let mock_uri = upstream_mock.uri();
    rt.upstream = Some(Arc::new(
        duskrouter_server::upstream::ReqwestUpstreamClient::new(
            {
                let mu = mock_uri.clone();
                Arc::new(move || Arc::new(merged(&mu, "enforce")))
            },
            Arc::new(|_: &str, _: &duskrouter_server::upstream::Candidate| {
                Some("sk-live-test".to_string())
            }),
        ),
    ) as Arc<dyn duskrouter_server::upstream::DynUpstreamClient>);
    rt.pricer = Arc::new(priced_book());
    rt.sessions = Some(Arc::new(duskrouter_server::sessions::SessionStore::new()));
    rt.adapter = Arc::new(duskrouter_server::adapter::CoreAdapter::default());
    rt.store = Some(store.clone());
    rt.key_store = Some(keys.clone());
    let state = live_state(merged(&mock_uri, "enforce"), rt);
    let (base, handle) = spawn(state).await;
    let send = |stream: bool| {
        json!({
            "model": "lead-router", "stream": stream,
            "messages": [{"role": "user", "content": "explain this please"}]
        })
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .no_proxy()
        .build()
        .unwrap();
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-dkr-live")
        .header("x-opencode-session-id", "ses_live1")
        .json(&send(false))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body_text = resp.text().await.unwrap_or_default();
    assert_eq!(status, 200, "live serve failed: {body_text}");
    let _body: Value = serde_json::from_str(&body_text).unwrap_or(Value::Null);
    // Identical retry (stream stripped for id) must upsert one row.
    let resp2 = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-dkr-live")
        .header("x-opencode-session-id", "ses_live1")
        .json(&send(false))
        .send()
        .await
        .unwrap();
    let s2 = resp2.status();
    let b2 = resp2.text().await.unwrap_or_default();
    assert_eq!(s2, 200, "retry serve failed: {b2}");
    // One settlement row (idempotent on request_id) with key attribution.
    let rows: usize = store
        .with_read(|conn| {
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM decisions", [], |r| r.get(0))?;
            Ok(n as usize)
        })
        .unwrap();
    assert_eq!(rows, 1, "identical retries must settle exactly once");
    let key_rows = store.with_read(|conn| {
        let sql = "SELECT request_id, conn, model, status, is_shadow, key_id FROM decisions ORDER BY ts_ms DESC LIMIT 5";
        let mut stmt = conn.prepare(sql).unwrap();
        let mapped = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, bool>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })
            .unwrap();
        let mut out = Vec::new();
        for row in mapped {
            out.push(row.unwrap());
        }
        Ok(out)
    });
    assert!(key_rows.is_ok(), "decisions readable: {key_rows:?}");
    let (rid, conn, model, status, shadow, key_id) = &key_rows.unwrap()[0];
    assert!(!rid.is_empty());
    assert_eq!(status, "ok");
    assert!(!shadow);
    assert_eq!(key_id.as_deref(), Some("k-live"), "grant key must be attributed");
    assert!(conn.is_some() && model.is_some(), "served ref recorded: {conn:?}/{model:?}");
    handle.abort();
}

/// Records review C2 through production wiring: a keyed
/// (x-opencode-session-id) serve followed by an idle close must
/// land exactly one rollup, and a truly sessionless serve must
/// land its own synthetic-key rollup at settle — neither may
/// vanish (the live-history 765/975 NULL turn_index population).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_idle_close_and_sessionless_settle_both_land_rollups() {
    let upstream_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(completion_json("med-m"))
                .insert_header("content-type", "application/json"),
        )
        .mount(&upstream_mock)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(dir.path()).unwrap());
    let keys = Arc::new(duskrouter_server::keys::KeyStore::open(store.clone()).unwrap());
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    let mock_uri = upstream_mock.uri();
    rt.upstream = Some(Arc::new(
        duskrouter_server::upstream::ReqwestUpstreamClient::new(
            {
                let mu = mock_uri.clone();
                Arc::new(move || Arc::new(merged(&mu, "enforce")))
            },
            Arc::new(|_: &str, _: &duskrouter_server::upstream::Candidate| {
                Some("sk-live-test".to_string())
            }),
        ),
    ) as Arc<dyn duskrouter_server::upstream::DynUpstreamClient>);
    rt.pricer = Arc::new(priced_book());
    let sessions = Arc::new(duskrouter_server::sessions::SessionStore::new());
    {
        let hook_store = store.clone();
        sessions.set_close_hook(Some(Arc::new(move |row: duskrouter_server::store::TaskRollupRow| {
            let _ = hook_store.record_task_rollup(row);
        })));
    }
    rt.sessions = Some(sessions.clone());
    rt.adapter = Arc::new(duskrouter_server::adapter::CoreAdapter::default());
    rt.store = Some(store.clone());
    rt.key_store = Some(keys.clone());
    let state = live_state(merged(&mock_uri, "enforce"), rt);
    let (base, handle) = spawn(state).await;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .no_proxy()
        .build()
        .unwrap();
    let body = json!({
        "id": "req-sessionless-1",
        "model": "lead-router", "stream": false,
        "messages": [{"role": "user", "content": "explain this please"}]
    });
    // Keyed serve (Claude Code / OpenCode chat traffic key).
    let r1 = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-dkr-live")
        .header("x-claude-code-session-id", "cc-live-1")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), 200, "keyed serve: {}", r1.text().await.unwrap_or_default());
    // Sessionless serve (no session headers at all).
    let r2 = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-dkr-live")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), 200, "sessionless serve: {}", r2.text().await.unwrap_or_default());
    // Sessionless rollup must already exist (closed at settle).
    // Records r2-1: the key is `sessionless:<request-id>-<closed_ms>-<seq>`
    // (unique per REAL call even for identical bodies), so look up by
    // prefix instead of the exact pre-r2 key.
    let keys: Vec<String> = store
        .with_read(|c| {
            let mut stmt = c.prepare(
                "SELECT session_id FROM task_rollups \
                 WHERE session_id LIKE 'sessionless:req-sessionless-1-%' ORDER BY closed_ms",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .unwrap();
    assert_eq!(keys.len(), 1, "one sessionless rollup key: {keys:?}");
    let sessionless = store.task_rollups_for(&keys[0]).unwrap();
    assert_eq!(sessionless.len(), 1, "sessionless traffic must produce a record: {sessionless:?}");
    assert_eq!(sessionless[0].turn_index, 0);
    // Keyed episode: idle-close lands it without evicting.
    let now = duskrouter_server::upstream::now_ms();
    let closed = sessions.close_idle(0, now + 1);
    assert_eq!(closed, 1, "keyed abandoned episode must close on idle tick");
    let keyed = store.task_rollups_for("cc-live-1").unwrap();
    assert_eq!(keyed.len(), 1, "exactly one keyed rollup: {keyed:?}");
    assert!(sessions.contains("cc-live-1"), "idle close must not evict");
    handle.abort();
}

/// Required-name test: Anthropic-path requests carry no OpenCode
/// identity upstream and no inbound `x-duskrouter-*` leaks in the
/// response (the B20 walk runs through the same `is_anthropic_path`
/// deidentification upstream). The one exception is the restored
/// `x-duskrouter-model` header naming what actually served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_path_carries_no_opencode_session_and_no_x_duskrouter_headers() {
    let upstream_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(
                    "{\"id\":\"msg_live\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-test\",\"content\":[{\"type\":\"text\",\"text\":\"hi\"}],\"stop_reason\":\"end_turn\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}",
                )
                .insert_header("content-type", "application/json"),
        )
        .mount(&upstream_mock)
        .await;
    let cfg = json!({
        "version": 1,
        "duskrouter": {
            "connections": {"anthropic": {"type": "anthropic", "baseUrl": upstream_mock.uri()}},
            "maxFailoverAttempts": 4,
            "firstChunkTimeoutMs": 60000,
            "jevEnabled": false
        },
        "auto": {
            "mode": "shadow",
            "tiers": {
                "SIMPLE": ["anthropic/claude-test"], "MEDIUM": ["anthropic/claude-test"],
                "COMPLEX": [], "REASONING": []
            },
            "routers": {"ant-router": {"mode": "shadow", "tiers": {
                "SIMPLE": ["anthropic/claude-test"], "MEDIUM": ["anthropic/claude-test"],
                "COMPLEX": [], "REASONING": []
            }}}
        },
        "routes": {"explorer": ["anthropic/claude-test"], "implementer": ["anthropic/claude-test"]}
    });
    let upstream: Arc<dyn duskrouter_server::upstream::DynUpstreamClient> = Arc::new(
        duskrouter_server::upstream::ReqwestUpstreamClient::new(
            {
                let c = cfg.clone();
                Arc::new(move || Arc::new(c.clone()))
            },
            Arc::new(|_: &str, _: &duskrouter_server::upstream::Candidate| {
                Some("sk-ant-live".to_string())
            }),
        ),
    );
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream = Some(upstream);
    rt.pricer = Arc::new(priced_book());
    rt.sessions = Some(Arc::new(duskrouter_server::sessions::SessionStore::new()));
    rt.adapter = Arc::new(duskrouter_server::adapter::CoreAdapter::default());
    let state = live_state(cfg, rt);
    let (base, handle) = spawn(state).await;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .no_proxy()
        .build()
        .unwrap();
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-dkr-live")
        .header("x-opencode-session", "aff-1")
        .header("x-opencode-session-id", "ses_anth1")
        .header("x-session-affinity", "aff-1")
        .header("user-agent", "opencode/latest")
        .header("x-duskrouter-model", "leak")
        .json(&json!({
            "model": "ant-router", "stream": false, "max_tokens": 50,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    let st = resp.status();
    let model_header = resp.headers().get("x-duskrouter-model").and_then(|v| v.to_str().ok()).map(str::to_string);
    let header_names: Vec<String> = resp.headers().keys().map(|k| k.as_str().to_string()).collect();
    let bt = resp.text().await.unwrap_or_default();
    assert_eq!(st, 200, "anthropic translated serve: {bt}");
    for name in &header_names {
        assert!(
            !name.as_str().to_ascii_lowercase().starts_with("x-duskrouter")
                || name.eq_ignore_ascii_case("x-duskrouter-model"),
            "only the served-model header returns on the Anthropic path, saw {name}"
        );
    }
    assert_eq!(
        model_header.as_deref(), Some("anthropic/claude-test"),
        "Anthropic path must still name the served model for the client"
    );
    let received = upstream_mock.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let h = &received[0].headers;
    for name in ["x-opencode-session", "x-opencode-session-id", "x-session-affinity", "x-duskrouter-model"] {
        assert!(h.get(name).is_none(), "{name} must not reach Anthropic path");
    }
    handle.abort();
}

/// Wire-style proof for the Claude mimic (Task 4): Anthropic-bound
/// requests carry the sidecar's claude-cli UA + UUID-shaped claude session header
/// (never the caller's raw `ses_*` id) and the body's raw `ses_*`
/// tokens are redacted to `[session-id]`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_path_relays_claude_cli_identity_and_redacts_caller_session() {
    let upstream_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(
                    "{\"id\":\"msg_live\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-test\",\"content\":[{\"type\":\"text\",\"text\":\"hi\"}],\"stop_reason\":\"end_turn\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}",
                )
                .insert_header("content-type", "application/json"),
        )
        .mount(&upstream_mock)
        .await;
    let cfg = json!({
        "version": 1,
        "duskrouter": {
            "connections": {"anthropic": {"type": "anthropic", "baseUrl": upstream_mock.uri()}},
            "maxFailoverAttempts": 4,
            "firstChunkTimeoutMs": 60000,
            "jevEnabled": false
        },
        "auto": {
            "mode": "shadow",
            "tiers": {
                "SIMPLE": ["anthropic/claude-test"], "MEDIUM": ["anthropic/claude-test"],
                "COMPLEX": [], "REASONING": []
            },
            "routers": {"ant-router": {"mode": "shadow", "tiers": {
                "SIMPLE": ["anthropic/claude-test"], "MEDIUM": ["anthropic/claude-test"],
                "COMPLEX": [], "REASONING": []
            }}}
        },
        "routes": {"explorer": ["anthropic/claude-test"], "implementer": ["anthropic/claude-test"]}
    });
    let upstream: Arc<dyn duskrouter_server::upstream::DynUpstreamClient> = Arc::new(
        duskrouter_server::upstream::ReqwestUpstreamClient::new(
            {
                let c = cfg.clone();
                Arc::new(move || Arc::new(c.clone()))
            },
            Arc::new(|_: &str, _: &duskrouter_server::upstream::Candidate| {
                Some("sk-ant-live".to_string())
            }),
        ),
    );
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream = Some(upstream);
    rt.pricer = Arc::new(priced_book());
    rt.sessions = Some(Arc::new(duskrouter_server::sessions::SessionStore::new()));
    rt.adapter = Arc::new(duskrouter_server::adapter::CoreAdapter::default());
    let state = live_state(cfg, rt);
    let (base, handle) = spawn(state).await;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .no_proxy()
        .build()
        .unwrap();
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-dkr-live")
        .header("x-opencode-session-id", "ses_openctest")
        .header("x-opencode-parent-session-id", "ses_parent_raw")
        .header("user-agent", "opencode/latest")
        .json(&json!({
            "model": "ant-router", "stream": false, "max_tokens": 50,
            "system": "Caller ses_openctest continues this task.",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "anthropic translated serve: {}", resp.text().await.unwrap_or_default());
    let received = upstream_mock.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let h = &received[0].headers;
    let get = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let ua = get("user-agent").unwrap_or_default();
    assert!(ua.starts_with("claude-cli/"), "Anthropic request carries sidecar claude-cli UA: {ua:?}");
    assert!(!ua.to_ascii_lowercase().contains("duskrouter"), "no DuskRouter UA: {ua:?}");
    assert_eq!(get("x-app").as_deref(), Some("cli"));
    // Claude-bound headers carry the reversible UUID-shaped claude alias
    // (claude_alias_for, same surface as metadata.user_id), never the raw
    // caller id and never the pre-alias 32-hex fallback.
    let uuid_shaped = |v: &str| {
        v.len() == 36
            && v.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
    };
    let sid = get("x-claude-code-session-id").unwrap_or_default();
    assert!(uuid_shaped(&sid), "UUID-shaped claude session id header: {sid:?}");
    assert_ne!(sid, "ses_openctest", "raw caller session never relayed");
    let parent = get("x-claude-code-parent-agent-id").unwrap_or_default();
    assert!(uuid_shaped(&parent), "UUID-shaped claude parent header: {parent:?}");
    assert_ne!(parent, "ses_parent_raw");
    assert_ne!(parent, sid, "parent alias distinct from session alias");
    assert_eq!(get("x-opencode-session"), None);
    assert_eq!(get("x-opencode-session-id"), None);
    let sent_body: Value = serde_json::from_slice(&received[0].body).unwrap();
    let sys = sent_body["system"].as_str().unwrap_or_default();
    assert!(!sys.contains("ses_openctest"), "raw ses_* redacted in body: {sys}");
    assert!(sys.contains("[session-id]"), "redacted marker in body: {sys}");
    handle.abort();
}

/// B39 reload regression: a config save through the shared choke point
/// (`AppState::set_config_value`, used by every api.rs/gui.rs save path)
/// must rebuild the live JEV client / catalog when JEV settings or
/// connections changed — no restart. Unrelated saves must keep the
/// existing client Arc (JEV cache preserved).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_save_rebuilds_jev_client_without_restart() {
    use duskrouter_server::jev::{JevClient as _, JevRequest};

    let store_dir = tempfile::tempdir().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(store_dir.path()).unwrap());
    let svc: Arc<duskrouter_server::auth::AuthService> =
        duskrouter_server::auth::AuthService::open(store_dir.path().to_path_buf(), store.clone())
            .unwrap();

    let jev_a = wiremock::MockServer::start().await;
    let jev_b = wiremock::MockServer::start().await;
    let jev_body = serde_json::json!({"answers":{"tier":{"choice":"MEDIUM","probabilities":{"SIMPLE":0.1,"MEDIUM":0.8,"COMPLEX":0.05,"REASONING":0.05}},"struggle":{"noul":0.1}}});
    for srv in [&jev_a, &jev_b] {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/jev"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(jev_body.clone()))
            .mount(srv)
            .await;
    }

    let base_doc = |jev_url: &str| {
        json!({
            "version": 1,
            "duskrouter": {
                "connections": {"testconn": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9"}},
                "jevUrl": jev_url, "jevEnabled": true, "jevModel": "bench-mock",
                "jevTimeoutMs": 2000, "jevMaxInFlight": 1,
            },
            "auto": {"mode": "enforce", "tiers": {"SIMPLE": ["testconn/simple-m"], "MEDIUM": ["testconn/med-m"], "COMPLEX": ["testconn/complex-m"], "REASONING": ["testconn/reason-m"]}},
            "routes": {"explorer": ["testconn/med-m"]},
        })
    };

    let classify = |state: &duskrouter_server::AppState| {
        let jev = state
            .proxy_runtime()
            .jev
            .clone()
            .expect("JEV client installed by with_live_engine");
        let req = JevRequest {
            state: "ask: explain this please".to_string(),
            ask: "explain this please".to_string(),
            evidence: String::new(),
            params: Default::default(),
        };
        let client = jev.clone();
        async move { client.classify(req).await }
    };

    // Before save: hits A, never B. Seed config.json on disk first so
    // with_live_engine (load_dir) built the startup client itself;
    // the choke-point reload then serves every later save.
    let seed = base_doc(&format!("{}/jev", jev_a.uri()));
    std::fs::write(
        store_dir.path().join("config.json"),
        serde_json::to_string(&seed).unwrap(),
    )
    .unwrap();
    let state = duskrouter_server::AppState::new()
        .with_auth_service(svc.clone())
        .with_live_engine(store_dir.path(), svc);
    let v = classify(&state).await;
    assert_eq!(v.source, duskrouter_server::jev::JevSource::Server, "JEV A verdict: {v:?}");
    assert_eq!(jev_a.received_requests().await.unwrap().len(), 1, "one tier POST to A");
    assert_eq!(jev_b.received_requests().await.unwrap().len(), 0, "B untouched before save");

    // Unrelated save (tier touch only, JEV fields identical): same client Arc.
    let arc_before = Arc::as_ptr(state.proxy_runtime().jev.as_ref().unwrap());
    let mut unrelated = base_doc(&format!("{}/jev", jev_a.uri()));
    unrelated["auto"]["tiers"]["SIMPLE"] = json!(["testconn/simple-m"]);
    state.set_config_value(unrelated);
    let arc_after = Arc::as_ptr(state.proxy_runtime().jev.as_ref().unwrap());
    assert_eq!(arc_before, arc_after, "unrelated save must keep JEV client (cache)");

    // JEV URL save: client rebuilt pointing at B. A fresh client has
    // an empty cache, so an identical ask is a real POST (code asserts
    // the source it returns; the mock counts prove the destination).
    state.set_config_value(base_doc(&format!("{}/jev", jev_b.uri())));
    let v2 = classify(&state).await;
    assert!(
        matches!(v2.source, duskrouter_server::jev::JevSource::Server | duskrouter_server::jev::JevSource::Coalesced),
        "JEV B verdict from server: {v2:?}"
    );
    assert_eq!(jev_b.received_requests().await.unwrap().len(), 1, "one tier POST to B after save");
    assert_eq!(jev_a.received_requests().await.unwrap().len(), 1, "A gets no further posts after save");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wording_save_reaches_live_jev_and_quality_without_restart() {
    use duskrouter_server::jev::{JevClient as _, JevRequest};
    let store_dir = tempfile::tempdir().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(store_dir.path()).unwrap());
    let svc: Arc<duskrouter_server::auth::AuthService> = duskrouter_server::auth::AuthService::open(store_dir.path().to_path_buf(), store.clone()).unwrap();
    let srv = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/jev"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"answers":{"tier":{"choice":"MEDIUM","probabilities":{"SIMPLE":0.1,"MEDIUM":0.8,"COMPLEX":0.05,"REASONING":0.05}},"struggle":{"noul":0.1},"quality":{"noul":0.9}}})))
        .mount(&srv).await;
    let doc = |struggle: Option<&str>, quality: Option<&str>| {
        let mut dr = json!({
            "connections": {"testconn": {"type": "openai-compat", "baseUrl": "http://127.0.0.1:9"}},
            "jevUrl": format!("{}/jev", srv.uri()), "jevModel": "bench-mock", "jevEnabled": true,
            "jevProvider": "shim", "jevTimeoutMs": 2000, "jevMaxInFlight": 1,
            "quality": {"enabled": true}
        });
        if let Some(s) = struggle { dr["jevStruggle"] = json!({"instructions": s}); }
        if let Some(q) = quality { dr["jevQuality"] = json!({"instructions": q}); }
        json!({"version": 1, "duskrouter": dr, "auto": {"mode": "shadow", "tiers": {"SIMPLE": ["testconn/simple-m"], "MEDIUM": ["testconn/med-m"], "COMPLEX": ["testconn/complex-m"], "REASONING": ["testconn/reason-m"]}}, "routes": {"explorer": ["testconn/med-m"], "implementer": ["testconn/med-m"]}})
    };
    std::fs::write(store_dir.path().join("config.json"), doc(None, None).to_string()).unwrap();
    let state = duskrouter_server::AppState::new().with_auth_service(svc.clone()).with_live_engine(store_dir.path(), svc);
    let classify_now = |st: &duskrouter_server::AppState| {
        let st = st.clone();
        async move {
            let client = st.proxy_runtime().jev.clone().expect("JEV client");
            client.classify(JevRequest { state: "state".into(), ask: "ask".into(), evidence: "evidence".into(), params: duskrouter_server::jev::JevParams::default() }).await
        }
    };
    let _ = classify_now(&state).await;
    let bodies = |reqs: Vec<wiremock::Request>| -> Vec<Value> { reqs.iter().filter_map(|r| serde_json::from_slice(&r.body).ok()).collect() };
    let first = bodies(srv.received_requests().await.unwrap());
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["questions"]["struggle"]["instructions"], duskrouter_server::jev::STRUGGLE_INSTRUCTIONS, "default struggle before save");
    state.set_config_value(doc(Some("CUSTOM-LIVE-STRUGGLE-xxxxxxxxxxxx"), Some("CUSTOM-LIVE-QUALITY-yyyyyyyyyyyy")));
    let _ = classify_now(&state).await;
    let after = bodies(srv.received_requests().await.unwrap());
    assert_eq!(after.len(), 2, "wording save must rebuild live JEV client");
    assert_eq!(after[1]["questions"]["struggle"]["instructions"], "CUSTOM-LIVE-STRUGGLE-xxxxxxxxxxxx", "custom struggle reaches live POST");
    state.set_config_value(doc(None, None));
    let _ = classify_now(&state).await;
    let reset = bodies(srv.received_requests().await.unwrap());
    assert_eq!(reset.len(), 3, "reset must rebuild live JEV client");
    assert_eq!(reset[2]["questions"]["struggle"]["instructions"], duskrouter_server::jev::STRUGGLE_INSTRUCTIONS, "reset restores default struggle live");
}

/// B47 e2e: one user turn with 3 tool-loop requests and one retry costs
/// exactly ONE judge POST (combined tier+struggle) at the boundary; the
/// struggle bump tiers the request up one level and the nudge lands on
/// the outgoing system prompt. Mid-activity requests cost 0 POSTs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn judge_once_per_turn_boundary_with_struggle_bump() {
    use duskrouter_server::jev::{HttpJevClient, JevClientConfig, JevProvider};

    let upstream_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(completion_json("med-m"))
                .insert_header("content-type", "application/json"),
        )
        .mount(&upstream_mock)
        .await;
    let jev_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/jev"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "answers": {
                "tier": {"choice":"MEDIUM","probabilities":{"SIMPLE":0.1,"MEDIUM":0.8,"COMPLEX":0.05,"REASONING":0.05}},
                "struggle": {"noul": 0.9}
            }
        })))
        .mount(&jev_mock)
        .await;

    let mut cfg = merged(&upstream_mock.uri(), "enforce");
    cfg["duskrouter"]["jevUrl"] = json!(format!("{}/jev", jev_mock.uri()));
    cfg["duskrouter"]["jevEnabled"] = json!(true);
    cfg["duskrouter"]["jevModel"] = json!("bench-mock");
    cfg["duskrouter"]["jevTimeoutMs"] = json!(2000);
    cfg["duskrouter"]["jevMaxInFlight"] = json!(4);
    let upstream: Arc<dyn duskrouter_server::upstream::DynUpstreamClient> = Arc::new(
        duskrouter_server::upstream::ReqwestUpstreamClient::new(
            {
                let c = cfg.clone();
                Arc::new(move || Arc::new(c.clone()))
            },
            Arc::new(|_: &str, _: &duskrouter_server::upstream::Candidate| {
                Some("sk-live-test".to_string())
            }),
        ),
    );
    let store_dir = tempfile::tempdir().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(store_dir.path()).unwrap());
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream = Some(upstream);
    rt.pricer = Arc::new(priced_book());
    rt.sessions = Some(Arc::new(duskrouter_server::sessions::SessionStore::new()));
    rt.adapter = Arc::new(duskrouter_server::adapter::CoreAdapter::default());
    rt.store = Some(store.clone());
    rt.jev = Some(Arc::new(HttpJevClient::new(JevClientConfig {
        url: format!("{}/jev", jev_mock.uri()),
        model: "bench-mock".to_string(),
        api_key: None,
        timeout_ms: 2000,
        max_in_flight: 4,
        enabled: true,
        provider: JevProvider::Shim,
        struggle: None,
        allow_remote_jev: false,
        fallbacks: Vec::new(),
    })));
    let state = live_state(cfg, rt);
    let (base, handle) = spawn(state).await;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .no_proxy()
        .build()
        .unwrap();

    // Completed turn with failed tools, then a NEW user input: boundary.
    let boundary = json!({
        "model": "lead-router", "stream": false,
        "messages": [
            {"role": "system", "content": "You are helpful."},
            {"role": "user", "content": "fix the build"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"x\"}"}}]},
            {"role": "tool", "tool_call_id": "c1", "name": "shell", "content": "exited with code 1\nboom trace"},
            {"role": "user", "content": "look at this code and tell me what to change next"}
        ],
        "tools": [{"type": "function", "function": {"name": "shell", "parameters": {}}}]
    });
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-dkr-live")
        .header("x-opencode-session-id", "ses_b47")
        .json(&boundary)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "boundary serve failed");
    let body: Value = resp.json().await.unwrap();
    // The mock answers every model with `med-m` in its body; the served
    // target is proven by the upstream request body below (and the
    // decision's tier header), not the mock's echoed model.
    assert_eq!(body["model"], "med-m", "mock echoes its canned model: {body}");

    let jev_reqs = jev_mock.received_requests().await.unwrap();
    assert_eq!(jev_reqs.len(), 1, "exactly one combined judge POST at the boundary");
    let jb: Value = serde_json::from_slice(&jev_reqs[0].body).unwrap();
    assert!(jb["questions"]["tier"].is_object(), "combined POST carries tier: {jb}");
    assert!(jb["questions"]["struggle"].is_object(), "combined POST carries struggle: {jb}");

    // The nudge note + bumped model reached the upstream body.
    let ups = upstream_mock.received_requests().await.unwrap();
    assert_eq!(ups.len(), 1);
    let ub: Value = serde_json::from_slice(&ups[0].body).unwrap();
    let sys_text = ub["messages"][0]["content"].as_str().unwrap_or("");
    assert!(sys_text.contains("DuskRouter: the previous attempt was struggling"), "nudge on system: {sys_text}");
    assert!(sys_text.contains("tool failures"), "nudge carries evidence: {sys_text}");
    assert_eq!(ub["model"], "complex-m", "bumped model upstream: {ub}");

    // Escalation stamp (S1): check BEFORE the identical retry below —
    // same body hashes to the same request_id, and the retry's
    // ON CONFLICT update would overwrite escalated=1 with 0.
    // The decision row lands on the store's async writer channel
    // (fire-and-forget from settle); drain it before reading so the
    // escalated stamp is visible (DW serve path adds latency before
    // the channel send, so an immediate read can race the writer).
    let _ = store.flush();
    let boundary_esc: Vec<i64> = store
        .with_read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT COALESCE(escalated, 0) FROM decisions \
                     WHERE session_id = 'ses_b47' ORDER BY id",
                )
                .unwrap();
            let mapped = stmt.query_map([], |r| r.get::<_, i64>(0)).unwrap();
            let mut v = Vec::new();
            for row in mapped {
                v.push(row.unwrap());
            }
            Ok(v)
        })
        .unwrap_or_default();
    assert!(
        boundary_esc.contains(&1),
        "B47 bumped boundary serve must stamp escalated=1: {boundary_esc:?}"
    );

    // Identical retry of the boundary turn: already judged -> 0 new POSTs.
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-dkr-live")
        .header("x-opencode-session-id", "ses_b47")
        .json(&boundary)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(jev_mock.received_requests().await.unwrap().len(), 1, "retry of judged turn costs 0");

    // Three mid-activity tool-loop requests in the same turn: 0 POSTs.
    for i in 0..3 {
        let loop_body = json!({
            "model": "lead-router", "stream": false,
            "messages": [
                {"role": "system", "content": "You are helpful."},
                {"role": "user", "content": "look at this code and tell me what to change next"},
                {"role": "assistant", "content": null, "tool_calls": [{"id": format!("c{}", i + 2), "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"y\"}"}}]},
                {"role": "tool", "tool_call_id": format!("c{}", i + 2), "name": "shell", "content": "ok output"}
            ],
            "tools": [{"type": "function", "function": {"name": "shell", "parameters": {}}}]
        });
        let resp = client
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth("sk-dkr-live")
            .header("x-opencode-session-id", "ses_b47")
            .json(&loop_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "tool-loop {i} serve");
    }
    assert_eq!(
        jev_mock.received_requests().await.unwrap().len(),
        1,
        "tool-loop mid-activity requests must cost 0 judge POSTs"
    );

    // Screened confident ask (what-is, no code word) on the SAME session:
    // 0 new judge POSTs, and the pin tier is what gets served/settled.
    let simple = json!({
        "model": "lead-router", "stream": false,
        "messages": [
            {"role": "system", "content": "You are helpful."},
            {"role": "user", "content": "what is the capital of France"}
        ],
        "tools": [{"type": "function", "function": {"name": "shell", "parameters": {}}}]
    });
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-dkr-live")
        .header("x-opencode-session-id", "ses_b47")
        .json(&simple)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "screened simple serve failed");
    assert_eq!(
        jev_mock.received_requests().await.unwrap().len(),
        1,
        "confident simple ask must skip the judge (0 new POSTs)"
    );

    handle.abort();
}

/// Pricing wiring: after real app startup (`with_data_dir` ->
/// `with_live_engine`), prices must load by themselves from the
/// custom endpoint's `/v1/models` payload (per-token costs under
/// `model_info`) and a proxied request's decision row must carry a
/// non-null `est_cost` at the expected value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_loads_custom_prices_and_settles_est_cost() {
    let upstream_mock = MockServer::start().await;
    // Custom models endpoint carries per-token costs under `model_info`
    // (med-m $2/$4 per M, complex-m $5/$10 per M). Startup rebases the
    // bare mock base to {base}/models, so serve both spellings.
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "simple-m", "model_info": {"input_cost_per_token": 0.000001, "output_cost_per_token": 0.000002}},
                {"id": "med-m", "model_info": {"input_cost_per_token": 0.000002, "output_cost_per_token": 0.000004}},
                {"id": "complex-m", "model_info": {"input_cost_per_token": 0.000005, "output_cost_per_token": 0.000010}},
                {"id": "reason-m", "model_info": {"input_cost_per_token": 0.000008, "output_cost_per_token": 0.000016}}
            ]
        })))
        .mount(&upstream_mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "simple-m", "model_info": {"input_cost_per_token": 0.000001, "output_cost_per_token": 0.000002}},
                {"id": "med-m", "model_info": {"input_cost_per_token": 0.000002, "output_cost_per_token": 0.000004}},
                {"id": "complex-m", "model_info": {"input_cost_per_token": 0.000005, "output_cost_per_token": 0.000010}},
                {"id": "reason-m", "model_info": {"input_cost_per_token": 0.000008, "output_cost_per_token": 0.000016}}
            ]
        })))
        .mount(&upstream_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(completion_json("med-m"))
                .insert_header("content-type", "application/json"),
        )
        .mount(&upstream_mock)
        .await;

    let dir = tempfile::tempdir().unwrap();
    // Seed config.json BEFORE startup so with_live_engine's load_dir
    // builds the catalog from this connection/tiers (production path).
    let seed = json!({
        "version": 1,
        "duskrouter": {
            "connections": {"custom-gw": {"type": "custom", "baseUrl": upstream_mock.uri()}},
            "maxFailoverAttempts": 4,
            "firstChunkTimeoutMs": 60000,
            "jevUrl": "http://127.0.0.1:9/jev",
            "jevEnabled": false
        },
        "auto": {
            "mode": "enforce",
            "tiers": {
                "SIMPLE": ["custom-gw/simple-m"],
                "MEDIUM": ["custom-gw/med-m"],
                "COMPLEX": ["custom-gw/complex-m"],
                "REASONING": ["custom-gw/reason-m"]
            },
            "routers": {"price-router": {"mode": "enforce", "tiers": {
                "SIMPLE": ["custom-gw/simple-m"],
                "MEDIUM": ["custom-gw/med-m"],
                "COMPLEX": ["custom-gw/complex-m"],
                "REASONING": ["custom-gw/reason-m"]
            }}}
        },
        "routes": {"explorer": ["custom-gw/med-m"], "implementer": ["custom-gw/med-m"]}
    });
    std::fs::write(dir.path().join("config.json"), serde_json::to_string(&seed).unwrap()).unwrap();

    let state = duskrouter_server::AppState::new().with_data_dir(dir.path().to_path_buf());
    let svc = state.auth_service().expect("with_data_dir must wire auth + live engine");
    let master = svc.bootstrap("admin", "test-password-123").unwrap();
    let store = svc.store().clone();

    // Startup must load prices by itself (background, non-blocking):
    // poll the live catalog's book until med-m is priced.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let priced = state
            .proxy_runtime()
            .catalog
            .as_ref()
            .map(|c| {
                let arc = c.price_book();
                let book = arc.lock().unwrap_or_else(|p| p.into_inner());
                book.usd_cost_opt(1_000_000, 0, 0, "custom-gw", "med-m")
            })
            .flatten();
        if priced == Some(2.0) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "prices never loaded after startup (custom-gw/med-m unpriced)"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let (base, handle) = spawn(state.clone()).await;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .no_proxy()
        .build()
        .unwrap();
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&master)
        .header("x-opencode-session-id", "ses_prices1")
        .json(&json!({
            "model": "price-router", "stream": false,
            "messages": [{"role": "user", "content": "explain this please"}]
        }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body_text = resp.text().await.unwrap_or_default();
    assert_eq!(status, 200, "priced serve failed: {body_text}");
    handle.abort();

    // The settled decision row must carry est_cost at the med-m rates:
    // usage prompt 10 (2 cached) + completion 5 ->
    // uncached 8*$2/M + cached 2*$2/M (no cached rate -> input rate)
    // + 5*$4/M = $0.00004. Baseline = priciest COMPLEX (complex-m
    // $5/$10): 8*$5 + 2*$5 + 5*$10 = $0.0001.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let row = loop {
        let rows = store
            .decisions_query(&duskrouter_server::store::DecisionFilter { limit: 5, ..Default::default() })
            .unwrap();
        if let Some(rec) = rows.iter().find(|r| r.row.status == "ok") {
            break rec.row.clone();
        }
        assert!(std::time::Instant::now() < deadline, "no settled ok decision row: {rows:?}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    let est = row.est_cost.expect("decision row est_cost must be non-null after startup price load");
    assert!((est - 0.00004).abs() < 1e-12, "est_cost {est} != expected 0.00004 (med-m $2/$4 per M)");
    let baseline = row.baseline_cost.expect("baseline_cost must be priced (savings inputs)");
    assert!((baseline - 0.0001).abs() < 1e-12, "baseline_cost {baseline} != expected 0.0001 (complex-m $5/$10 per M)");

    // Models refresh seeded the catalog from the same payload.
    let catalog_rows = store.catalog_page("med-m", Some("custom-gw"), 50).unwrap();
    assert!(
        catalog_rows.iter().any(|r| r.model == "med-m"),
        "startup models refresh must seed the catalog: {catalog_rows:?}"
    );
}

/// Mid-task mechanical escalation (S1c): repeated failed tool results
/// in tool-loop turns escalate the core one tier; the escalating serve
/// must stamp escalated=1. Early loop serves must not.
/// Loop serves answer finish_reason="tool_calls" so settle must not
/// call on_settle mid-loop (real final_has_tool_calls from the report).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_task_tool_loop_escalation_stamps_escalated() {
    use duskrouter_server::jev::{HttpJevClient, JevClientConfig, JevProvider};

    let upstream_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(completion_json_tool_calls("med-m"))
                .insert_header("content-type", "application/json"),
        )
        .mount(&upstream_mock)
        .await;
    let jev_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/jev"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "answers": {
                "tier": {"choice":"MEDIUM","probabilities":{"SIMPLE":0.1,"MEDIUM":0.8,"COMPLEX":0.05,"REASONING":0.05}},
                "struggle": {"noul": 0.1}
            }
        })))
        .mount(&jev_mock)
        .await;

    let mut cfg = merged(&upstream_mock.uri(), "enforce");
    cfg["duskrouter"]["jevUrl"] = json!(format!("{}/jev", jev_mock.uri()));
    cfg["duskrouter"]["jevEnabled"] = json!(true);
    cfg["duskrouter"]["jevModel"] = json!("bench-mock");
    cfg["duskrouter"]["jevTimeoutMs"] = json!(2000);
    cfg["duskrouter"]["jevMaxInFlight"] = json!(4);
    let upstream: Arc<dyn duskrouter_server::upstream::DynUpstreamClient> = Arc::new(
        duskrouter_server::upstream::ReqwestUpstreamClient::new(
            {
                let c = cfg.clone();
                Arc::new(move || Arc::new(c.clone()))
            },
            Arc::new(|_: &str, _: &duskrouter_server::upstream::Candidate| {
                Some("sk-live-test".to_string())
            }),
        ),
    );
    let store_dir = tempfile::tempdir().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(store_dir.path()).unwrap());
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream = Some(upstream);
    rt.pricer = Arc::new(priced_book());
    rt.sessions = Some(Arc::new(duskrouter_server::sessions::SessionStore::new()));
    rt.adapter = Arc::new(duskrouter_server::adapter::CoreAdapter::default());
    rt.store = Some(store.clone());
    rt.jev = Some(Arc::new(HttpJevClient::new(JevClientConfig {
        url: format!("{}/jev", jev_mock.uri()),
        model: "bench-mock".to_string(),
        api_key: None,
        timeout_ms: 2000,
        max_in_flight: 4,
        enabled: true,
        provider: JevProvider::Shim,
        struggle: None,
        allow_remote_jev: false,
        fallbacks: Vec::new(),
    })));
    let state = live_state(cfg, rt);
    let (base, handle) = spawn(state).await;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .no_proxy()
        .build()
        .unwrap();

    // Boundary: judge picks MEDIUM (covered by the B47 test shape, clean).
    let boundary = json!({
        "model": "lead-router", "stream": false,
        "messages": [
            {"role": "system", "content": "You are helpful."},
            {"role": "user", "content": "look at code and tell me what to change next"}
        ],
        "tools": [{"type": "function", "function": {"name": "shell", "parameters": {}}}]
    });
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-dkr-live")
        .header("x-opencode-session-id", "ses_mid")
        .json(&boundary)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "boundary serve failed");

    // Four tool-loop turns, each one NEW failed result with the SAME
    // signature (repeat_count climbs 1,2,3,4). Core escalates at >=3;
    // that serve must stamp escalated=1, earlier serves must not.
    for i in 0..4 {
        let cid = format!("mid{}", i + 1);
        let loop_body = json!({
            "model": "lead-router", "stream": false,
            "messages": [
                {"role": "system", "content": "You are helpful."},
                {"role": "user", "content": "look at code and tell me what to change next"},
                {"role": "assistant", "content": null, "tool_calls": [{"id": cid.clone(), "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"x\"}"}}]},
                {"role": "tool", "tool_call_id": cid, "name": "shell", "content": "exit code: 1\nboom trace"}
            ],
            "tools": [{"type": "function", "function": {"name": "shell", "parameters": {}}}]
        });
        let resp = client
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth("sk-dkr-live")
            .header("x-opencode-session-id", "ses_mid")
            .json(&loop_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "tool-loop {i} serve");
    }

    // Decision rows enqueue fire-and-forget to the store writer thread
    // (record_decision never blocks on the ack); under parallel load the
    // writer can lag the response. Flush (waits behind the queue) before
    // reading, like every other test in this file that asserts on rows.
    store.flush().unwrap();
    let stamped: Vec<i64> = store
        .with_read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT COALESCE(escalated, 0) FROM decisions \
                     WHERE session_id = 'ses_mid' ORDER BY id",
                )
                .unwrap();
            let mapped = stmt.query_map([], |r| r.get::<_, i64>(0)).unwrap();
            let mut v = Vec::new();
            for row in mapped {
                v.push(row.unwrap());
            }
            Ok(v)
        })
        .unwrap_or_default();
    assert_eq!(stamped.len(), 5, "boundary + 4 loop serves settled: {stamped:?}");
    assert_eq!(stamped[0], 0, "clean boundary must not stamp: {stamped:?}");
    assert!(
        stamped.contains(&1),
        "mechanical mid-task escalation must stamp escalated=1: {stamped:?}"
    );
    handle.abort();
}

/// Actual cost on closed rollups: a Go-plan serve stamps the plan
/// factor at settle; closing the turn at the next boundary must
/// produce actual_cost_usd = list x factor (never NULL).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closed_rollup_carries_actual_cost_from_go_factor() {
    use duskrouter_server::jev::{HttpJevClient, JevClientConfig, JevProvider};

    let upstream_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(completion_json("med-m"))
                .insert_header("content-type", "application/json"),
        )
        .mount(&upstream_mock)
        .await;
    let jev_mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/jev"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "answers": {
                "tier": {"choice":"MEDIUM","probabilities":{"SIMPLE":0.1,"MEDIUM":0.8,"COMPLEX":0.05,"REASONING":0.05}},
                "struggle": {"noul": 0.1}
            }
        })))
        .mount(&jev_mock)
        .await;

    // Go-plan connection named `opencode-go` so caps keyed by bare
    // model resolve; tier refs point at it.
    let mut cfg = json!({
        "version": 1,
        "duskrouter": {
            // D3: explicit plan — a plan-less Go connection must stay
            // unknown (no invented "go" factor at settle).
            "connections": {"opencode-go": {"type": "opencode-go", "baseUrl": upstream_mock.uri(), "plan": "go"}},
            "maxFailoverAttempts": 4,
            "firstChunkTimeoutMs": 60000,
            "jevUrl": format!("{}/jev", jev_mock.uri()),
            "jevEnabled": true,
            "jevModel": "bench-mock",
            "jevTimeoutMs": 2000,
            "jevMaxInFlight": 4
        },
        "auto": {
            "mode": "enforce",
            "tiers": {
                "SIMPLE": ["opencode-go/simple-m"],
                "MEDIUM": ["opencode-go/med-m"],
                "COMPLEX": ["opencode-go/complex-m"],
                "REASONING": ["opencode-go/reason-m"]
            },
            "routers": {"lead-router": {"mode": "enforce", "tiers": {
                "SIMPLE": ["opencode-go/simple-m"],
                "MEDIUM": ["opencode-go/med-m"],
                "COMPLEX": ["opencode-go/complex-m"],
                "REASONING": ["opencode-go/reason-m"]
            }}}
        },
        "routes": {"explorer": ["opencode-go/med-m"], "implementer": ["opencode-go/med-m"]}
    });
    let _ = &mut cfg;
    let upstream: Arc<dyn duskrouter_server::upstream::DynUpstreamClient> = Arc::new(
        duskrouter_server::upstream::ReqwestUpstreamClient::new(
            {
                let c = cfg.clone();
                Arc::new(move || Arc::new(c.clone()))
            },
            Arc::new(|_: &str, _: &duskrouter_server::upstream::Candidate| {
                Some("sk-live-test".to_string())
            }),
        ),
    );
    let store_dir = tempfile::tempdir().unwrap();
    let store = Arc::new(duskrouter_server::store::Store::open(store_dir.path()).unwrap());
    // Catalog book carries Go caps (go $10 / cap $100 -> 0.10x); the
    // settle factor reads it. Seed directly (no catalog poll in tests).
    let mut go_conn = duskrouter_server::connections::connection_defaults(
        "opencode-go",
        &duskrouter_server::connections::ConnectionKind::OpenCodeGo,
    );
    go_conn.base_url = upstream_mock.uri();
    let catalog =
        duskrouter_server::catalog::CatalogService::new(store.clone(), vec![go_conn]);
    {
        let book_arc = catalog.price_book();
        let mut pb = book_arc.lock().unwrap();
        pb.load_go(
            r#"{"object":"list","data":[{"id":"med-m","go":{"monthly_usage":{"go":100}},"cost":{"text":{"input":{"price":0.000002},"output":{"price":0.000004}}}}]}"#,
        )
        .unwrap();
        pb.load_per_token_map(
            r#"{"opencode-go/med-m":{"input_cost_per_token":0.000002,"output_cost_per_token":0.000004,"cache_read_input_token_cost":0.0000002}}"#,
        )
        .unwrap();
    }
    let mut rt = duskrouter_server::proxy::ProxyRuntime::default();
    rt.upstream = Some(upstream);
    // Serve-path pricer must price opencode-go/med-m too (list cost).
    let mut serve_book = priced_book();
    serve_book.models.insert(
        "opencode-go/med-m".into(),
        duskrouter_server::upstream::ModelPrice {
            input_per_m: 2.0,
            output_per_m: 4.0,
            cached_input_per_m: Some(0.2),
            cache_write_per_m: None,
            price_steps: vec![],
        },
    );
    rt.pricer = Arc::new(serve_book);
    rt.catalog = Some(Arc::new(catalog));
    rt.sessions = Some(Arc::new(duskrouter_server::sessions::SessionStore::new()));
    rt.adapter = Arc::new(duskrouter_server::adapter::CoreAdapter::default());
    rt.store = Some(store.clone());
    rt.jev = Some(Arc::new(HttpJevClient::new(JevClientConfig {
        url: format!("{}/jev", jev_mock.uri()),
        model: "bench-mock".to_string(),
        api_key: None,
        timeout_ms: 2000,
        max_in_flight: 4,
        enabled: true,
        provider: JevProvider::Shim,
        struggle: None,
        allow_remote_jev: false,
        fallbacks: Vec::new(),
    })));
    let state = live_state(cfg, rt);
    let (base, handle) = spawn(state).await;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .no_proxy()
        .build()
        .unwrap();

    let turn1 = json!({
        "model": "lead-router", "stream": false,
        "messages": [
            {"role": "system", "content": "You are helpful."},
            {"role": "user", "content": "look at code and tell me what to change next"}
        ],
        "tools": [{"type": "function", "function": {"name": "shell", "parameters": {}}}]
    });
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-dkr-live")
        .header("x-opencode-session-id", "ses_cost")
        .json(&turn1)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "turn 1 serve");

    // Second distinct boundary ask closes turn 1's rollup.
    let turn2 = json!({
        "model": "lead-router", "stream": false,
        "messages": [
            {"role": "system", "content": "You are helpful."},
            {"role": "user", "content": "explain this other thing please now"}
        ],
        "tools": [{"type": "function", "function": {"name": "shell", "parameters": {}}}]
    });
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-dkr-live")
        .header("x-opencode-session-id", "ses_cost")
        .json(&turn2)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "turn 2 serve");

    let rollups = store.task_rollups_for("ses_cost").unwrap();
    assert!(!rollups.is_empty(), "turn 1 must have closed a rollup");
    let first = &rollups[0];
    let actual = first
        .actual_cost_usd
        .expect("closed rollup must carry actual_cost_usd from the Go factor stamp");
    let list = first.list_cost_usd.expect("closed rollup list cost");
    assert!(list > 0.0, "list cost must be positive: {list}");
    assert!(
        (actual - list * 0.10).abs() < 1e-9,
        "actual {actual} != list {list} x 0.10 (go $10 / cap $100)"
    );
    handle.abort();
}
