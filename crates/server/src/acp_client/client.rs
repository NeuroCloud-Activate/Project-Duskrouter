//! Long-lived ACP client owning one harness child process.
//!
//! Ported from the sidecar's `AcpConn`/`spawn_acp`/`run_acp_turn`
//! (`crates/gemini-sidecar/src/spawn.rs`): stdio spawn with piped
//! stdin/stdout, `initialize` -> `session/new` ->
//! `session/set_config_option` -> `session/prompt` flow, and
//! `session/update` streaming. Two deliberate differences from the
//! sidecar: no MCP bridge wiring, and permission requests are always
//! DENIED (never grant host filesystem/terminal access implicitly).
//!
//! The fake ACP agent used by the tests is this very test binary
//! re-executed with `DUSKROUTER_ACP_FAKE_AGENT=<mode>` (see
//! `acp_fake_agent_main` in the test module) — no external harness,
//! no real credentials.

use super::framing::{classify, encode_frame, encode_notification, encode_request, encode_result, FrameDecoder, Inbound, MAX_FRAME_BUFFER};
use super::{HarnessSpec, ACP_PROTOCOL_VERSION};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Bound on one request/response round-trip (initialize probe, prompt
/// turn). Matches the sidecar's per-turn timeout posture, kept finite so
/// a silent harness fails fast instead of hanging a caller forever.
/// Bound on one request/response round-trip (initialize, session/new,
/// set_model). Kept at 10s: handshakes should stay fast so a silent
/// harness fails fast instead of hanging the caller forever.
#[cfg(not(test))]
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Default bound on a `session/prompt` turn (slow `session/update`
/// notifications plus the final response). Real Claude Code /
/// Antigravity turns routinely take >10s before first output; 330s
/// matches the former sidecar bridge first-chunk timeout.
pub const DEFAULT_PROMPT_TIMEOUT: Duration = Duration::from_secs(330);

/// Additive spawn options for [`AcpClient`]. `spawn` keeps the
/// [`DEFAULT_PROMPT_TIMEOUT`] default; tests can pass a short
/// `prompt_timeout` instead of waiting minutes.
#[derive(Debug, Clone, Copy)]
pub struct AcpClientOptions {
    pub prompt_timeout: Duration,
}

impl Default for AcpClientOptions {
    fn default() -> Self {
        Self {
            prompt_timeout: DEFAULT_PROMPT_TIMEOUT,
        }
    }
}
/// Bound on the `probe_handshake` initialize round-trip specifically.
#[cfg(not(test))]
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Test builds: the fake agent is this very test binary starting up
/// under full-suite CPU load; 10s is intermittently too tight there
/// (the connect test copies and spawns the whole binary). Production
/// keeps the fail-fast 10s above.
#[cfg(test)]
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// Test builds: `initialize`'s own wait gets the same headroom so
/// the outer probe bound above is the only one that can fire.
#[cfg(test)]
const IO_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub struct AcpError(pub String);

impl std::fmt::Display for AcpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for AcpError {}

impl From<std::io::Error> for AcpError {
    fn from(e: std::io::Error) -> Self {
        AcpError(format!("acp io error: {e}"))
    }
}

#[derive(Debug, Clone)]
pub struct AcpInitialize {
    pub protocol_version: u32,
    pub agent_name: String,
    pub agent_version: String,
    pub capabilities_json: Value,
}

#[derive(Debug, Clone)]
pub struct AcpPromptResult {
    pub stop_reason: String,
    pub text: String,
}

/// Long-lived ACP client owning one child process.
pub struct AcpClient {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    decoder: FrameDecoder,
    prompt_timeout: Duration,
    ids: AtomicI64,
    stderr_task: Option<tokio::task::JoinHandle<String>>,
}

impl AcpClient {
    /// Spawn the harness described by `spec` as a stdio ACP child.
    /// Does not send `initialize` yet; call [`Self::initialize`].
    pub async fn spawn(spec: &HarnessSpec) -> Result<Self, AcpError> {
        Self::spawn_with_options(spec, &AcpClientOptions::default()).await
    }

    /// Like [`Self::spawn`] but with explicit `prompt_timeout` for
    /// `session/prompt` turns (see [`AcpClientOptions`]).
    pub async fn spawn_with_options(
        spec: &HarnessSpec,
        options: &AcpClientOptions,
    ) -> Result<Self, AcpError> {
        let mut cmd = tokio::process::Command::new(&spec.command);
        cmd.args(&spec.args);
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // CREATE_NO_WINDOW (0x08000000): harness children must never pop
        // a console window on Windows (sidecar parity).
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let mut child = cmd
            .spawn()
            .map_err(|e| AcpError(format!("failed to spawn {}: {e}", spec.command)))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AcpError("acp child stdin unavailable".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AcpError("acp child stdout unavailable".to_string()))?;
        let stderr_task = child.stderr.take().map(spawn_stderr_task);
        Ok(AcpClient {
            child,
            stdin,
            stdout,
            decoder: FrameDecoder::new(),
            prompt_timeout: options.prompt_timeout,
            ids: AtomicI64::new(1),
            stderr_task,
        })
    }

    /// Send `initialize` and validate the negotiated protocol version.
    pub async fn initialize(&mut self) -> Result<AcpInitialize, AcpError> {
        let init_id = self.next_id();
        self.send(&encode_request(init_id, "initialize", initialize_params())).await?;
        let (result, error) = self.await_response(init_id, IO_TIMEOUT).await?;
        if let Some(e) = error {
            return Err(AcpError(format!("initialize failed: {}", error_message(&e))));
        }
        let result = result.unwrap_or(Value::Null);
        let version = result
            .get("protocolVersion")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32;
        if version < ACP_PROTOCOL_VERSION {
            return Err(AcpError(format!(
                "unsupported ACP protocolVersion {version} (need >= {ACP_PROTOCOL_VERSION})"
            )));
        }
        Ok(AcpInitialize {
            protocol_version: version,
            agent_name: result
                .pointer("/agentInfo/name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            agent_version: result
                .pointer("/agentInfo/version")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            capabilities_json: result
                .get("agentCapabilities")
                .cloned()
                .unwrap_or(Value::Null),
        })
    }

    /// Create a session; returns its sessionId. `cwd` defaults to a
    /// temp dir (ACP requires an absolute cwd).
    pub async fn new_session(&mut self, cwd: Option<&std::path::Path>) -> Result<String, AcpError> {
        let cwd = cwd
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| std::env::temp_dir().to_string_lossy().into_owned());
        let id = self.next_id();
        self.send(&encode_request(id, "session/new", json!({"cwd": cwd, "mcpServers": []})))
            .await?;
        let (result, error) = self.await_response(id, IO_TIMEOUT).await?;
        if let Some(e) = error {
            return Err(AcpError(format!("session/new failed: {}", error_message(&e))));
        }
        let result = result.unwrap_or(Value::Null);
        let session_id = result
            .get("sessionId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if session_id.is_empty() {
            return Err(AcpError("session/new returned no sessionId".to_string()));
        }
        Ok(session_id)
    }

    /// Select a model via the `model` config option
    /// (`session/set_config_option`), as the sidecar does for `agy acp`.
    pub async fn set_model(&mut self, session_id: &str, model: &str) -> Result<(), AcpError> {
        let id = self.next_id();
        self.send(&encode_request(
            id,
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "model", "value": model}),
        ))
        .await?;
        let (_result, error) = self.await_response(id, IO_TIMEOUT).await?;
        match error {
            Some(e) => Err(AcpError(format!(
                "session/set_config_option failed: {}",
                error_message(&e)
            ))),
            None => Ok(()),
        }
    }

    /// Send `session/prompt` and invoke `on_update` for each
    /// `session/update` notification until the prompt response arrives.
    /// Denies any `session/request_permission` by default.
    ///
    /// `result.text` accumulates `agent_message_chunk` text seen during
    /// the turn; `result.stop_reason` is the agent's `stopReason`
    /// (defaulting to `end_turn`).
    pub async fn prompt<F>(&mut self, session_id: &str, text: &str, mut on_update: F) -> Result<AcpPromptResult, AcpError>
    where
        F: FnMut(Value),
    {
        let prompt_id = self.next_id();
        let content = json!([{"type": "text", "text": text}]);
        self.send(&encode_request(
            prompt_id,
            "session/prompt",
            json!({"sessionId": session_id, "prompt": content}),
        ))
        .await?;
        let deadline = std::time::Instant::now() + self.prompt_timeout;
        let mut stop_reason: Option<String> = None;
        let mut text_out = String::new();
        loop {
            if std::time::Instant::now() >= deadline {
                let _ = self.cancel(session_id).await;
                return Err(AcpError(format!(
                    "session/prompt timed out after {}s",
                    self.prompt_timeout.as_secs()
                )));
            }
            let msg = match tokio::time::timeout(Duration::from_millis(200), self.recv()).await {
                Ok(Some(v)) => v,
                Ok(None) => {
                    return Err(AcpError(
                        "acp agent exited (EOF) before prompt completed".to_string(),
                    ))
                }
                Err(_) => continue,
            };
            match classify(&msg) {
                Inbound::Response { id, result, error } => {
                    if id.as_i64() != Some(prompt_id) {
                        continue;
                    }
                    if let Some(e) = error {
                        return Err(AcpError(format!("session/prompt failed: {}", error_message(&e))));
                    }
                    stop_reason = result
                        .as_ref()
                        .and_then(|r| r.get("stopReason"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    break;
                }
                Inbound::Request { id, method, params } if method == "session/request_permission" => {
                    self.deny_permission(&id, &params).await;
                }
                Inbound::Request { id, .. } => {
                    let _ = self
                        .send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not found"}}))
                        .await;
                }
                Inbound::Notification { method, params } if method == "session/update" => {
                    let update = params.get("update").cloned().unwrap_or(Value::Null);
                    if update.get("sessionUpdate").and_then(|v| v.as_str()) == Some("agent_message_chunk") {
                        if let Some(t) = update
                            .pointer("/content/text")
                            .and_then(|v| v.as_str())
                        {
                            text_out.push_str(t);
                        }
                    }
                    on_update(update);
                }
                _ => {}
            }
        }
        Ok(AcpPromptResult {
            stop_reason: stop_reason.unwrap_or_else(|| "end_turn".to_string()),
            text: text_out,
        })
    }

    /// Send a `session/cancel` notification for `session_id`.
    pub async fn cancel(&mut self, session_id: &str) -> Result<(), AcpError> {
        self.send(&encode_notification(
            "session/cancel",
            json!({"sessionId": session_id}),
        ))
        .await
    }

    /// Terminate the child (best-effort) and reap it.
    pub async fn shutdown(&mut self) {
        let _ = self.stdin.shutdown().await;
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        if let Some(t) = self.stderr_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
        }
    }

    fn next_id(&self) -> i64 {
        self.ids.fetch_add(1, Ordering::SeqCst)
    }

    async fn send(&mut self, msg: &Value) -> Result<(), AcpError> {
        let frame = encode_frame(msg);
        self.stdin.write_all(frame.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    /// Next decoded inbound message, or `None` on EOF / buffer-cap kill.
    async fn recv(&mut self) -> Option<Value> {
        loop {
            if let Some(v) = self.decoder.next_value() {
                return Some(v);
            }
            // SEC: never buffer unbounded agent output; past the cap the
            // child is hopeless — kill it and report EOF.
            if self.decoder.buffered() >= MAX_FRAME_BUFFER {
                let _ = self.child.kill().await;
                return None;
            }
            let mut buf = [0u8; 8192];
            match self.stdout.read(&mut buf).await {
                Ok(0) | Err(_) => {
                    if let Some(v) = self.decoder.next_value() {
                        return Some(v);
                    }
                    return None;
                }
                Ok(n) => self.decoder.feed(&buf[..n]),
            }
        }
    }

    /// Wait for the response to `want_id`, answering (denying)
    /// permission requests and dropping notifications on the way.
    async fn await_response(&mut self, want: i64, timeout: Duration) -> Result<(Option<Value>, Option<Value>), AcpError> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if std::time::Instant::now() >= deadline {
                let _ = self.child.kill().await;
                return Err(AcpError(format!(
                    "acp request timed out after {}s (agent silent)",
                    timeout.as_secs()
                )));
            }
            let msg = match tokio::time::timeout(Duration::from_millis(200), self.recv()).await {
                Ok(Some(v)) => v,
                Ok(None) => {
                    return Err(AcpError(
                        "acp agent exited (EOF) during handshake".to_string(),
                    ))
                }
                Err(_) => continue,
            };
            match classify(&msg) {
                Inbound::Response { id, result, error } => {
                    if id.as_i64() == Some(want) {
                        return Ok((result, error));
                    }
                }
                Inbound::Request { id, method, params } if method == "session/request_permission" => {
                    self.deny_permission(&id, &params).await;
                }
                Inbound::Request { id, .. } => {
                    let _ = self
                        .send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not found"}}))
                        .await;
                }
                _ => {}
            }
        }
    }

    /// Reply `{"outcome": {"outcome": "cancelled"}}` to a permission
    /// request. Security: this client never grants host
    /// filesystem/terminal access implicitly (deny-by-default).
    async fn deny_permission(&mut self, id: &Value, _params: &Value) {
        let _ = self
            .send(&encode_result(id, json!({"outcome": {"outcome": "cancelled"}})))
            .await;
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        let _ = self.child.try_wait();
    }
}

/// Spawn the harness, send `initialize`, validate
/// `protocolVersion >= 1`, then terminate the child. The whole probe is
/// bounded by [`PROBE_TIMEOUT`] so a silent or hung harness fails fast.
pub async fn probe_handshake(spec: &HarnessSpec) -> Result<AcpInitialize, AcpError> {
    let mut client = AcpClient::spawn(spec).await?;
    let result = tokio::time::timeout(PROBE_TIMEOUT, client.initialize()).await;
    client.shutdown().await;
    match result {
        Ok(r) => r,
        Err(_) => Err(AcpError(format!(
            "acp initialize timed out after {}s (agent silent)",
            PROBE_TIMEOUT.as_secs()
        ))),
    }
}

pub(crate) fn initialize_params() -> Value {
    json!({
        "protocolVersion": ACP_PROTOCOL_VERSION,
        "clientCapabilities": {},
        "clientInfo": {
            "name": "claude-cli",
            "version": crate::claude_sidecar::claude_cli_version(),
        },
    })
}

fn error_message(err: &Value) -> String {
    err.get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("acp error")
        .to_string()
}

/// Drain child stderr into a bounded tail string (kept for diagnostics;
/// never forwarded to callers).
fn spawn_stderr_task(mut stderr: tokio::process::ChildStderr) -> tokio::task::JoinHandle<String> {
    tokio::spawn(async move {
        let mut out = String::new();
        let mut buf = [0u8; 4096];
        loop {
            match stderr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    out.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if out.len() > 64 * 1024 {
                        let cut = out.len() - 64 * 1024;
                        out.drain(..cut);
                    }
                }
            }
        }
        out
    })
}

/// One process-wide lock for every test that touches process-global
/// state the fake agent depends on: the `PATH` env var (harness
/// detection) and `DUSKROUTER_ACP_FAKE_AGENT` (the re-executed fake
/// agent's mode). Held for the whole span in which that state must
/// stay stable — including any child fake agent spawned meanwhile.
/// `#[cfg(test)]` because production code never needs it.
#[cfg(test)]
pub(crate) static FAKE_AGENT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::io::{BufRead, Write};
    /// Spec pointing at this test binary running the fake-agent entry.
    fn fake_spec(mode: &str) -> HarnessSpec {
        let exe = std::env::current_exe().expect("current exe");
        let mut env: BTreeMap<String, String> = BTreeMap::new();
        env.insert("DUSKROUTER_ACP_FAKE_AGENT".to_string(), mode.to_string());
        HarnessSpec {
            kind: super::super::AcpHarnessKind::Antigravity,
            command: exe.to_string_lossy().into_owned(),
            args: vec!["--nocapture".to_string(), "acp_fake_agent_main".to_string()],
            env,
            available: true,
            detail: format!("fake agent mode={mode}"),
        }
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    #[test]
    fn probe_handshake_succeeds_against_fake_agent() {
        let _guard = super::FAKE_AGENT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        rt().block_on(async {
            let spec = fake_spec("ok");
            let init = probe_handshake(&spec).await.expect("handshake succeeds");
            assert_eq!(init.protocol_version, 1);
            assert_eq!(init.agent_name, "fake-acp");
            assert_eq!(init.agent_version, "0-test");
            assert_eq!(init.capabilities_json["loadSession"], true);
        });
    }

    #[test]
    fn probe_handshake_rejects_bad_protocol_version() {
        let _guard = super::FAKE_AGENT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        rt().block_on(async {
            let spec = fake_spec("badversion");
            let err = probe_handshake(&spec).await.expect_err("bad version must fail");
            assert!(
                err.0.to_ascii_lowercase().contains("protocol"),
                "error names protocol version: {}",
                err.0
            );
        });
    }

    #[test]
    fn probe_handshake_rejects_premature_eof_within_timeout() {
        let _guard = super::FAKE_AGENT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        rt().block_on(async {
            let spec = fake_spec("eof");
            let started = std::time::Instant::now();
            let err = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                probe_handshake(&spec),
            )
            .await
            .expect("probe must return promptly, not hang")
            .expect_err("premature EOF must fail");
            assert!(started.elapsed() < std::time::Duration::from_secs(10));
            assert!(
                err.0.to_ascii_lowercase().contains("eof")
                    || err.0.to_ascii_lowercase().contains("exit"),
                "error names EOF/exit: {}",
                err.0
            );
        });
    }

    #[test]
    fn probe_handshake_times_out_when_agent_silent() {
        let _guard = super::FAKE_AGENT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        rt().block_on(async {
            let spec = fake_spec("silent");
            let started = std::time::Instant::now();
            let err = tokio::time::timeout(
                std::time::Duration::from_secs(90),
                probe_handshake(&spec),
            )
            .await
            .expect("probe must apply its own timeout and return")
            .expect_err("silent agent must time out");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(75),
                "probe timeout must be well under 90s, waited {:?}",
                started.elapsed()
            );
            assert!(
                err.0.to_ascii_lowercase().contains("timed out")
                    || err.0.to_ascii_lowercase().contains("timeout"),
                "error names timeout: {}",
                err.0
            );
        });
    }

    #[test]
    fn client_full_flow_with_permission_denied_and_cancel() {
        let _guard = super::FAKE_AGENT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        rt().block_on(async {
            let spec = fake_spec("ok");
            let mut client = AcpClient::spawn(&spec).await.expect("spawn");
            let init = client.initialize().await.expect("initialize");
            assert_eq!(init.protocol_version, 1);
            assert_eq!(init.agent_name, "fake-acp");

            let session_id = client.new_session(None).await.expect("new_session");
            assert_eq!(session_id, "sess_fake1");

            client
                .set_model(&session_id, "fake-model-1")
                .await
                .expect("set_model");

            let mut updates: Vec<Value> = Vec::new();
            let result = client
                .prompt(&session_id, "hello acp", |u| updates.push(u))
                .await
                .expect("prompt");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(
                result.text.contains("hello"),
                "prompt text accumulates agent_message_chunk text: {:?}",
                result.text
            );
            assert_eq!(updates.len(), 2, "two session/update notifications streamed: {updates:?}");
            assert_eq!(updates[0]["sessionUpdate"], "agent_message_chunk");
            // The fake agent sends a permission request mid-prompt; the
            // client must deny it by default (outcome cancelled) and the
            // prompt must still complete.
            assert_eq!(updates[1]["sessionUpdate"], "permission_denied_marker");

            client.cancel(&session_id).await.expect("cancel");
        });
    }

    #[test]
    fn client_prompt_surfaces_agent_error() {
        let _guard = super::FAKE_AGENT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        rt().block_on(async {
            let spec = fake_spec("prompterror");
            let mut client = AcpClient::spawn(&spec).await.expect("spawn");
            client.initialize().await.expect("initialize");
            let session_id = client.new_session(None).await.expect("new_session");
            let err = client
                .prompt(&session_id, "boom", |_| {})
                .await
                .expect_err("agent error must surface");
            assert!(err.0.contains("prompt refused"), "error carries agent message: {}", err.0);
        });
    }

    #[test]
    fn client_prompt_honors_configured_timeout_for_slow_agent() {
        let _guard = super::FAKE_AGENT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        rt().block_on(async {
            let spec = fake_spec("slowprompt");

            // 200ms configured timeout: the fake agent's 1.2s-slow
            // prompt response must time out.
            let mut client = AcpClient::spawn_with_options(
                &spec,
                &AcpClientOptions {
                    prompt_timeout: std::time::Duration::from_millis(200),
                },
            )
            .await
            .expect("spawn");
            client.initialize().await.expect("initialize");
            let session_id = client.new_session(None).await.expect("new_session");
            let err = client
                .prompt(&session_id, "slow please", |_| {})
                .await
                .expect_err("slow prompt must time out under a 200ms configured timeout");
            assert!(
                err.0.to_ascii_lowercase().contains("timed out")
                    || err.0.to_ascii_lowercase().contains("timeout"),
                "error names timeout: {}",
                err.0
            );
            client.shutdown().await;

            // 5s configured timeout: the same slow response succeeds.
            let mut client = AcpClient::spawn_with_options(
                &spec,
                &AcpClientOptions {
                    prompt_timeout: std::time::Duration::from_secs(5),
                },
            )
            .await
            .expect("spawn");
            client.initialize().await.expect("initialize");
            let session_id = client.new_session(None).await.expect("new_session");
            let result = client
                .prompt(&session_id, "slow please", |_| {})
                .await
                .expect("slow prompt must succeed under a 5s configured timeout");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(
                result.text.contains("hello"),
                "slow prompt still streams updates: {:?}",
                result.text
            );
            client.shutdown().await;
        });
    }

    // ------------------------------------------------------------------
    // Fake ACP agent: runs as a child process when the test binary is
    // re-executed with `DUSKROUTER_ACP_FAKE_AGENT=<mode>`. It speaks
    // NDJSON over stdio like real `agy acp` / claude-agent-acp.
    // ------------------------------------------------------------------

    // Serialized (like the PATH-mutating detect tests): the env var is
    // process-global, so the fake-agent child must run while this test
    // holds the lock, and the parent-side tests must hold it too while
    // their children are alive. Parent tests that spawn a fake agent
    // take `FAKE_AGENT_LOCK` for their whole block_on scope.
    #[test]
    fn acp_fake_agent_main() {
        let _guard = super::FAKE_AGENT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mode = match std::env::var("DUSKROUTER_ACP_FAKE_AGENT") {
            Ok(m) if !m.is_empty() => m,
            _ => return, // normal test run: no-op
        };
        run_fake_agent(&mode);
    }

    fn run_fake_agent(mode: &str) {
        let stdin = std::io::stdin();
        let mut lines = stdin.lock().lines();
        let mut out = std::io::stdout().lock();
        let send = |out: &mut dyn Write, v: &Value| {
            let mut s = v.to_string();
            s.retain(|c| c != '\n' && c != '\r');
            let _ = writeln!(out, "{s}");
            let _ = out.flush();
        };
        while let Some(Ok(line)) = lines.next() {
            if line.trim().is_empty() {
                continue;
            }
            let req: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let id = req.get("id").cloned();
            let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("").to_string();
            match method.as_str() {
                "initialize" => {
                    if mode == "eof" {
                        return; // premature EOF: exit before replying
                    }
                    if mode == "silent" {
                        continue; // never reply: probe must time out
                    }
                    let version = if mode == "badversion" { 0 } else { 1 };
                    send(
                        &mut out,
                        &json!({"jsonrpc": "2.0", "id": id.unwrap_or(Value::Null), "result": {
                            "protocolVersion": version,
                            "agentCapabilities": {"loadSession": true},
                            "agentInfo": {"name": "fake-acp", "version": "0-test"},
                            "authMethods": []
                        }}),
                    );
                }
                "session/new" => {
                    send(
                        &mut out,
                        &json!({"jsonrpc": "2.0", "id": id.unwrap_or(Value::Null), "result": {
                            "sessionId": "sess_fake1",
                            "models": [{"modelId": "fake-model-1"}],
                            "configOptions": [{"id": "model", "currentValue": "fake-model-0", "options": [{"value": "fake-model-1"}]}]
                        }}),
                    );
                }
                "session/set_config_option" => {
                    send(
                        &mut out,
                        &json!({"jsonrpc": "2.0", "id": id.unwrap_or(Value::Null), "result": {}}),
                    );
                }
                "session/prompt" => {
                    let pid = id.clone().unwrap_or(Value::Null);
                    if mode == "slowprompt" {
                    std::thread::sleep(std::time::Duration::from_millis(1200));
                }
                if mode == "prompterror" {
                        send(
                            &mut out,
                            &json!({"jsonrpc": "2.0", "id": pid, "error": {"code": -32000, "message": "prompt refused"}}),
                        );
                        continue;
                    }
                    // session/update notification (agent message chunk).
                    send(
                        &mut out,
                        &json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                            "sessionId": "sess_fake1",
                            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hello "}}
                        }}),
                    );
                    // session/request_permission request: client must deny.
                    send(
                        &mut out,
                        &json!({"jsonrpc": "2.0", "id": 9001, "method": "session/request_permission", "params": {
                            "sessionId": "sess_fake1",
                            "toolCall": {"title": "run_command", "kind": "execute"},
                            "options": [
                                {"optionId": "allow-always", "kind": "allow_always"},
                                {"optionId": "reject-once", "kind": "reject_once"}
                            ]
                        }}),
                    );
                    // Wait for the client's permission reply (result for
                    // id 9001), then stream a marker update so the test
                    // can prove the denial arrived before end_turn.
                    loop {
                        match lines.next() {
                            Some(Ok(reply)) => {
                                let reply: Value = match serde_json::from_str(&reply) {
                                    Ok(v) => v,
                                    Err(_) => continue,
                                };
                                if reply.get("id") == Some(&json!(9001)) {
                                    let outcome = reply
                                        .pointer("/result/outcome/outcome")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    send(
                                        &mut out,
                                        &json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                                            "sessionId": "sess_fake1",
                                            "update": {"sessionUpdate": "permission_denied_marker", "outcome": outcome}
                                        }}),
                                    );
                                    break;
                                }
                            }
                            _ => break,
                        }
                    }
                    send(
                        &mut out,
                        &json!({"jsonrpc": "2.0", "id": pid, "result": {"stopReason": "end_turn"}}),
                    );
                }
                "session/cancel" => {
                    // Notification: no reply. Keep serving (or exit).
                }
                "" => {
                    // A reply to our permission request arriving outside
                    // the prompt wait (should not happen in these tests).
                }
                _ => {
                    if let Some(id) = id {
                        send(
                            &mut out,
                            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not found"}}),
                        );
                    }
                }
            }
        }
    }
}
