use duskrouter_server::{AppState, build_router, healthcheck_url};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

async fn spawn_router(state: AppState) -> (SocketAddr, JoinHandle<std::io::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(state);
    let handle = tokio::spawn(async move { axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await });
    (addr, handle)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

fn assert_status_body_is_leak_free(body: &str) {
    let value: serde_json::Value = serde_json::from_str(body).unwrap();
    let object = value.as_object().unwrap();
    let keys: Vec<&str> = object.keys().map(String::as_str).collect();
    assert_eq!(keys, ["status", "version"]);

    let lowered = body.to_ascii_lowercase();
    for forbidden in ["model", "key", "token", "secret", "password"] {
        assert!(
            !lowered.contains(forbidden),
            "health response leaked {forbidden}: {body}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn healthz_ok_no_leak() {
    let (addr, handle) = spawn_router(AppState::new()).await;

    let response = client()
        .get(format!("http://{addr}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body = response.text().await.unwrap();

    assert_eq!(body, r#"{"status":"ok","version":"0.1.0"}"#);
    assert_status_body_is_leak_free(&body);

    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readyz_503_before_config_then_200() {
    let state = AppState::new();
    let (addr, handle) = spawn_router(state.clone()).await;
    let client = client();

    let response = client
        .get(format!("http://{addr}/readyz"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let body = response.text().await.unwrap();
    assert_eq!(body, r#"{"status":"not_ready","version":"0.1.0"}"#);
    assert_status_body_is_leak_free(&body);

    state.mark_ready();

    let response = client
        .get(format!("http://{addr}/readyz"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body = response.text().await.unwrap();
    assert_eq!(body, r#"{"status":"ok","version":"0.1.0"}"#);
    assert_status_body_is_leak_free(&body);

    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readyz_reflects_real_setup_state() {
    let dir = tempfile::TempDir::new().unwrap();
    let state = AppState::new().with_data_dir(dir.path().to_path_buf());
    let (addr, handle) = spawn_router(state.clone()).await;
    let client = client();

    let before = client
        .get(format!("http://{addr}/readyz"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        before.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
        "readyz must be 503 before first-run bootstrap completes"
    );
    before.text().await.unwrap();

    let svc = state.auth_service().unwrap();
    let token = std::fs::read_to_string(dir.path().join("setup-token")).unwrap();
    svc.bootstrap(token.trim(), "admin", "test-password-123").unwrap();

    let after = client
        .get(format!("http://{addr}/readyz"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        after.status(),
        reqwest::StatusCode::OK,
        "readyz must be 200 once the store is open, config loaded, and setup completed"
    );
    after.text().await.unwrap();

    handle.abort();
}

#[test]
fn healthcheck_maps_zero_host() {
    assert_eq!(
        healthcheck_url("0.0.0.0:4141"),
        "http://127.0.0.1:4141/healthz"
    );
    assert_eq!(
        healthcheck_url("[::]:4141"),
        "http://127.0.0.1:4141/healthz"
    );
    assert_eq!(
        healthcheck_url("::4141"),
        "http://127.0.0.1:4141/healthz"
    );
    assert_eq!(
        healthcheck_url("127.0.0.1:4141"),
        "http://127.0.0.1:4141/healthz"
    );
    assert_eq!(
        healthcheck_url("localhost:4141"),
        "http://localhost:4141/healthz"
    );
}
