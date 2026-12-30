//! Built-in ACP (Agent Client Protocol v1) client module.
//!
//! The server speaks NDJSON JSON-RPC 2.0 over stdio to local harnesses:
//! Google Antigravity (`agy acp --disable-telemetry`) and Claude Code via
//! the official `@agentclientprotocol/claude-agent-acp` adapter. No sidecar
//! services are involved; each harness is a child process owned by this
//! module.
//!
//! Wire summary (ACP v1):
//! - client -> agent: `initialize`, `session/new`, `session/prompt`,
//!   `session/set_config_option`, `session/cancel` (notification)
//! - agent -> client: `session/update` (notifications),
//!   `session/request_permission` (requests; denied by default here)

pub mod client;
pub mod detect;
pub mod framing;

pub use client::{probe_handshake, AcpClient, AcpClientOptions, AcpError, AcpInitialize, AcpPromptResult, DEFAULT_PROMPT_TIMEOUT};
pub use detect::detect_harnesses;
pub use framing::{classify, encode_frame, encode_notification, encode_request, FrameDecoder, Inbound, MAX_FRAME_BUFFER};

/// ACP protocol version negotiated at `initialize`.
pub const ACP_PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpHarnessKind {
    Claude,
    Antigravity,
}

#[derive(Debug, Clone)]
pub struct HarnessSpec {
    pub kind: AcpHarnessKind,
    pub command: String,
    pub args: Vec<String>,
    pub env: std::collections::BTreeMap<String, String>,
    pub available: bool,
    pub detail: String,
}
