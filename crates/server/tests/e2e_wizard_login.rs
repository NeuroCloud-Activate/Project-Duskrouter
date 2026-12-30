//! E2E walk of the first-run flow over HTTP with a temp data dir:
//! setup-token bootstrap (username + password + confirm) -> API and
//! GUI login with username+password -> wrong username rejected with
//! the same generic error -> `reset-login` re-arms setup -> create
//! again with a new username. No live container or real data dir.

use std::net::SocketAddr;

use duskrouter_server::{build_router, AppState};

async fn spawn_router(state: AppState) -> (SocketAddr, tokio::task::JoinHandle<std::io::Result<()>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(state);
    let handle = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
    });
    (addr, handle)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap()
}

fn cookie_value_of(headers: &reqwest::header::HeaderMap, name: &str) -> String {
    for v in headers.get_all("set-cookie").iter() {
        let s = v.to_str().unwrap_or("");
        if let Some(rest) = s.strip_prefix(&format!("{name}=")) {
            return rest.split(';').next().unwrap_or("").to_string();
        }
    }
    String::new()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_create_login_wrong_user_reset_login_recreate() {
    let dir = tempfile::TempDir::new().unwrap();
    let state = AppState::new().with_data_dir(dir.path().to_path_buf());
    let (addr, handle) = spawn_router(state.clone()).await;
    let base = format!("http://{addr}");
    let http = client();

    // First run: needs setup, token present in the temp data dir.
    let resp = http
        .get(format!("{base}/api/setup/status"))
        .send()
        .await
        .unwrap();
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["needsSetup"], true, "fresh install must need setup");

    let token = std::fs::read_to_string(dir.path().join("setup-token")).unwrap();
    let token = token.trim().to_string();
    assert!(token.len() >= 32, "setup token present");

    // Create the admin account over the API: username + password.
    let resp = http
        .post(format!("{base}/api/auth/bootstrap"))
        .json(&serde_json::json!({
            "token": token,
            "username": "Matt",
            "password": "correct horse battery",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "bootstrap with username must succeed");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(
        body["masterKey"].as_str().unwrap().starts_with("sk-dkr-admin-"),
        "master key shown once at setup"
    );
    assert_eq!(v["needsSetup"], true);
    let status: serde_json::Value = http
        .get(format!("{base}/api/setup/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["needsSetup"], false, "setup complete after bootstrap");

    // Login with the correct username + password (case-insensitive user).
    let resp = http
        .post(format!("{base}/api/auth/login"))
        .json(&serde_json::json!({"username": "matt", "password": "correct horse battery"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "correct username (any case) + password must log in");

    // Wrong username + correct password: same generic 401 as a wrong password.
    let resp = http
        .post(format!("{base}/api/auth/login"))
        .json(&serde_json::json!({"username": "nobody", "password": "correct horse battery"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401, "wrong username must be rejected");
    let wrong_user: serde_json::Value = resp.json().await.unwrap();
    let resp = http
        .post(format!("{base}/api/auth/login"))
        .json(&serde_json::json!({"username": "Matt", "password": "definitely-wrong-password"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
    let wrong_pass: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        wrong_user["error"]["message"], wrong_pass["error"]["message"],
        "wrong username and wrong password must share one generic error"
    );
    assert_eq!(
        wrong_user["error"]["code"], "invalid_credentials",
        "generic credential error code"
    );

    // GUI sign-in page carries a username field and the header sits on
    // the flat page background (no separate --bg-bar fill).
    let login_html = http
        .get(format!("{base}/gui/login"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(login_html.contains("name=\"username\""), "GUI login has a username field");
    let app_css = http
        .get(format!("{base}/assets/app.css"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        app_css.contains("background: var(--bg-page)"),
        ".top-bar must use the flat page background"
    );
    assert!(
        !app_css.contains("background: var(--bg-bar)"),
        "no header/bottom-nav fill may remain on the page background token"
    );

    // GUI form login with username + password (no redirect following:
    // reqwest follows the 303 to /gui/home by default, so read the
    // redirect directly to prove the form path accepted the login).
    let no_redirect = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();
    let resp = no_redirect
        .post(format!("{base}/gui/login"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("username=Matt&password=correct%20horse%20battery")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 303, "GUI username+password login must redirect");
    let sid = cookie_value_of(resp.headers(), "session");
    assert!(!sid.is_empty(), "GUI login must set a session cookie");

    // Recovery: reset-login drops the credentials and re-arms setup.
    let svc = state.auth_service().unwrap();
    let token_path = svc.reset_admin_login().unwrap();
    assert!(token_path.exists(), "reset writes a fresh setup token");
    assert!(svc.needs_setup(), "reset re-arms first-run setup");
    assert!(svc.admin_username().is_none(), "reset drops the username");
    let fresh_token = std::fs::read_to_string(&token_path).unwrap();
    let fresh_token = fresh_token.trim().to_string();

    // Old credentials no longer work (setup incomplete -> login refused).
    let resp = http
        .post(format!("{base}/api/auth/login"))
        .json(&serde_json::json!({"username": "Matt", "password": "correct horse battery"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 403, "login refused while setup is pending again");

    // Create again with a new username via the GUI bootstrap form
    // (token + username + password + confirm).
    let form = format!(
        "token={fresh_token}&username=Boss&password=new%20pass%20phrase&confirm_password=new%20pass%20phrase"
    );
    let resp = no_redirect
        .post(format!("{base}/gui/bootstrap"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 303, "GUI bootstrap with confirm must succeed");
    assert_eq!(
        svc.admin_username().as_deref(),
        Some("Boss"),
        "new username stored after reset + recreate"
    );

    // New credentials log in; the old username does not.
    let resp = http
        .post(format!("{base}/api/auth/login"))
        .json(&serde_json::json!({"username": "boss", "password": "new pass phrase"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "recreated username + password must log in");
    let resp = http
        .post(format!("{base}/api/auth/login"))
        .json(&serde_json::json!({"username": "Matt", "password": "new pass phrase"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401, "pre-reset username must not log in");

    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_password_only_install_still_logs_in_until_reset() {
    // Pre-username installs (password hash, no username) keep working
    // with password-only sign-in so nobody is locked out by this change.
    let dir = tempfile::TempDir::new().unwrap();
    let state = AppState::new().with_data_dir(dir.path().to_path_buf());
    {
        let svc = state.auth_service().unwrap();
        let token = std::fs::read_to_string(dir.path().join("setup-token")).unwrap();
        svc.bootstrap(token.trim(), "admin", "test-password-123").unwrap();
        // Simulate a legacy install: drop the stored username so only
        // the password hash remains (as written before this change).
        // secrets.json is now an AES-256-GCM envelope, so editing the
        // outer JSON would be a no-op (no top-level adminUsername). Load
        // the decrypted plaintext, then write a LEGACY plaintext file
        // (no envelope) — exactly the pre-envelope on-disk shape.
        let secrets_path = dir.path().join("secrets.json");
        let mut secrets = duskrouter_server::auth::load_secrets_file(dir.path()).unwrap();
        secrets.as_object_mut().unwrap().remove("adminUsername");
        std::fs::write(&secrets_path, serde_json::to_string_pretty(&secrets).unwrap()).unwrap();
    }
    // Re-open so the in-memory service reloads the legacy secrets file.
    let state2 = AppState::new().with_data_dir(dir.path().to_path_buf());
    let svc2 = state2.auth_service().unwrap();
    assert!(svc2.admin_username().is_none(), "legacy install has no username");
    assert!(
        svc2.verify_login("", "test-password-123").await,
        "legacy password-only login still works"
    );
    assert!(
        !svc2.verify_login("", "definitely-wrong-password").await,
        "legacy wrong password still fails"
    );
}
