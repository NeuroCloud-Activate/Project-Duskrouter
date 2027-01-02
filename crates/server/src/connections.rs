//! Plan Task 19: Connections - per-type defaults, headers, meters, Go/78-22 guard.
//!
//! Canonical pure helpers for B13 (upstream headers), B11 (adapter share
//! weights) and B16 (providers API test hints). Security decision
//! supersedes the old §29A verbatim relay: upstream traffic never
//! announces the OpenCode harness or caller identity — Go/Zen send a
//! derived opaque `x-opencode-session` value + `duskrouter/1.0` UA.

use serde_json::Value;
use std::collections::BTreeMap;

use crate::pipeline::SessionContext;
use crate::store::AllowanceRow;

/// Connection type (spec §5). Config type strings are `as_str()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectionKind {
    OpenCodeGo,
    OpenCodeZen,
    Anthropic,
    OpenRouter,
    DeepSeek,
    #[default]
    OpenAi,
    Nvidia,
    Cloudflare,
    Gemini,
    OpenAiCompat,
    /// Generic user-labeled OpenAI-compatible endpoint (GUI: Name /
    /// Base URL / API key). Distinct machine kind from `openai-compat`
    /// (legacy unknown-type fallback) so the provider form can require
    /// a label + base URL for it.
    Custom,
    /// In-process ACP Claude harness (connection `type` `claude-bridge`).
    /// Distinct from `anthropic`: the ACP client spawns the local agent
    /// over stdio and synthesizes the Anthropic Messages dialect, so
    /// the API must round-trip the literal type instead of collapsing
    /// it to `openai-compat`.
    ClaudeBridge,
    /// In-process ACP Antigravity harness (connection `type`
    /// `gemini-antigravity`): the ACP client runs the native Google
    /// Antigravity CLI (`agy`) over stdio, mirroring `claude-bridge`.
    /// Distinct from `gemini` (direct Google API): the harness serves
    /// OpenAI Chat dialects, so the API must round-trip the literal
    /// type. Models are `gemini-antigravity-*`.
    GeminiAntigravity,
    /// Headless Claude Code subscription token (`claude-token`):
    /// Anthropic Messages API with Bearer OAuth setup-token — distinct
    /// from `claude-bridge` (host CLI loopback) and `anthropic`
    /// (x-api-key). Round-trips its literal type.
    ClaudeToken,
    /// ElevenLabs audio API (`elevenlabs`): `xi-api-key` auth, default
    /// base `https://api.elevenlabs.io/v1`. Audio-only (TTS models +
    /// `scribe_v3` transcription): catalog rows stay `api=audio` /
    /// ineligible so chat candidates and pickers never offer them.
    ElevenLabs,
    /// Command Code Provider API (`command-code`, alias
    /// `commandcode`): OpenAI-shaped catalog at
    /// `https://api.commandcode.ai/provider/v1`, Bearer auth,
    /// per-model `supported_endpoints` picks native api (catalog.rs).
    /// Session-id header wiring is slice 2 (upstream.rs).
    CommandCode,
    /// OpenDesign Go API (`open-design`, alias `opendesign`):
    /// OpenAI-compatible at fixed base
    /// `https://amr-link.open-design.ai/v1`, Bearer (`sk-amr-…`) auth,
    /// plain-key kind with no session/ZDR/supported-endpoints extras.
    OpenDesign,
}

/// Built-in transcription model for `elevenlabs` connections: upstream
/// `GET /v1/models` lists TTS models only (verified live in
/// `https://api.elevenlabs.io/openapi.json`: array of
/// ModelResponseModel), so `scribe_v3` is added locally at discovery.
pub const ELEVENLABS_TRANSCRIPTION_MODEL: &str = "scribe_v3";

/// Pinned Claude Code CLI version presented by `claude-token`
/// connections (spec §2.3). Single source for UA and billing header.
/// Bump deliberately + rebuild image; no auto-fetch.
/// Pinned from local claude.exe 2.1.354 capture 2026-12-24:
/// UA `claude-cli/2.1.354 (external, sdk-cli)`, billing
/// `cc_version=2.1.354.952; cc_entrypoint=sdk-cli;` (sdk-cli mode
/// sends no `cch` — see upstream billing block).
pub const CLAUDE_TOKEN_CLI_VERSION: &str = "2.1.354";
pub const CLAUDE_TOKEN_CC_VERSION: &str = "2.1.354.952";
pub const CLAUDE_TOKEN_CC_ENTRYPOINT: &str = "sdk-cli";
/// Minimal gated beta set (spec §2.6): added paired betas only when
/// the body field is present (context_management etc. — see upstream).
pub const CLAUDE_TOKEN_BETA_BASE: &str = "claude-code-20250219,oauth-2025-04-20";
/// Built-in model list when `/v1/models` fetch fails auth for a
/// `claude-token` connection (spec §2.9 fallback; verified unverified
/// whether OAuth bearer is accepted on the catalog endpoint).
pub const CLAUDE_TOKEN_DEFAULT_MODELS: &[&str] = &[
    "claude-opus-4-5-20251101",
    "claude-sonnet-4-5-20250929",
    "claude-haiku-4-5-20251001",
];

impl ConnectionKind {
    /// Short provider name for user-facing test hints. Claude kinds keep
    /// the Claude subscription wording; every other kind names itself so
    /// a 401 never tells a DeepSeek/OpenDesign user to run `claude setup-token`.
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::OpenCodeGo => "OpenCode Go",
            Self::OpenCodeZen => "OpenCode Zen",
            Self::Anthropic => "Anthropic",
            Self::OpenRouter => "OpenRouter",
            Self::DeepSeek => "DeepSeek",
            Self::OpenAi => "OpenAI",
            Self::Nvidia => "NVIDIA",
            Self::Cloudflare => "Cloudflare",
            Self::Gemini => "Google Gemini",
            Self::OpenAiCompat => "this provider",
            Self::Custom => "this provider",
            Self::ClaudeBridge => "Claude",
            Self::GeminiAntigravity => "Gemini Antigravity",
            Self::ClaudeToken => "Claude",
            Self::ElevenLabs => "ElevenLabs",
            Self::CommandCode => "Command Code",
            Self::OpenDesign => "OpenDesign",
        }
    }

    pub fn is_claude_kind(&self) -> bool {
        matches!(self, Self::Anthropic | Self::ClaudeBridge | Self::ClaudeToken)
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenCodeGo => "opencode-go",
            Self::OpenCodeZen => "opencode-zen",
            Self::Anthropic => "anthropic",
            Self::OpenRouter => "openrouter",
            Self::DeepSeek => "deepseek",
            Self::OpenAi => "openai",
            Self::Nvidia => "nvidia",
            Self::Cloudflare => "cloudflare",
            Self::Gemini => "gemini",
            Self::OpenAiCompat => "openai-compat",
            Self::Custom => "custom",
            Self::ClaudeBridge => "claude-bridge",
            Self::GeminiAntigravity => "gemini-antigravity",
            Self::ClaudeToken => "claude-token",
            Self::ElevenLabs => "elevenlabs",
            Self::CommandCode => "command-code",
            Self::OpenDesign => "open-design",
        }
    }

    /// Parse a config `type` string (case-insensitive; `go`/`zen` aliases).
    /// Unknown (incl. empty) falls back to `openai-compat`.
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "opencode-go" | "go" => Self::OpenCodeGo,
            "opencode-zen" | "zen" => Self::OpenCodeZen,
            "anthropic" | "claude" => Self::Anthropic,
            "openrouter" => Self::OpenRouter,
            "nvidia" => Self::Nvidia,
            "cloudflare" => Self::Cloudflare,
            "gemini" | "google" => Self::Gemini,
            "openai" => Self::OpenAi,
            "custom" => Self::Custom,
            "deepseek" => Self::DeepSeek,
            "claude-bridge" => Self::ClaudeBridge,
            "gemini-antigravity" => Self::GeminiAntigravity,
            "claude-token" => Self::ClaudeToken,
            "elevenlabs" => Self::ElevenLabs,
            "command-code" | "commandcode" => Self::CommandCode,
            "open-design" | "opendesign" => Self::OpenDesign,
            _ => Self::OpenAiCompat,
        }
    }

    pub fn is_opencode(&self) -> bool {
        matches!(self, Self::OpenCodeGo | Self::OpenCodeZen)
    }

    pub fn is_go(&self) -> bool {
        matches!(self, Self::OpenCodeGo)
    }

    /// Subscription/sign-in kinds by construction (grouping default):
    /// OpenCode Go/Zen plans, Claude bridge/token sign-in, Gemini
    /// Antigravity sign-in. Everything else — OpenRouter, Anthropic,
    /// OpenAI, DeepSeek, Nvidia, Cloudflare, Gemini API, Command Code,
    /// OpenDesign, custom/openai-compat and unknown (which parses to
    /// OpenAiCompat) — is pay-as-you-go: excluded from auto groups by
    /// default, fail-safe. One match owns the classification.
    pub fn is_subscription(&self) -> bool {
        matches!(
            self,
            Self::OpenCodeGo
                | Self::OpenCodeZen
                | Self::ClaudeBridge
                | Self::ClaudeToken
                | Self::GeminiAntigravity
        )
    }

    pub fn is_pay_as_you_go(&self) -> bool {
        !self.is_subscription()
    }

    /// Connection-level native dialect default (spec §5: OpenAI Chat for
    /// every type except Anthropic). Gemini API key uses Google's OpenAI-compat
    /// endpoint (`.../v1beta/openai/chat/completions`), so chat-completions.
    /// Per-model catalog `api` still wins at refresh (§28/§30).
    pub fn default_api(&self) -> &'static str {
        match self {
            Self::Anthropic | Self::ClaudeBridge | Self::ClaudeToken => "messages",
            Self::Gemini => "chat-completions",
            // Audio-only provider: never a chat/responses dialect.
            Self::ElevenLabs => "audio",
            _ => "chat-completions",
        }
    }
}

/// Per-type connection defaults (plan Task 19). No secrets, no plan fields.
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectionConfig {
    pub id: String,
    pub kind: ConnectionKind,
    pub base_url: String,
    pub models_url: String,
    pub models_fallback_url: Option<String>,
    /// Meter endpoint (`/v1/usage` for Go, `/key` OpenRouter);
    /// `None` = no meter.
    pub meter_url: Option<String>,
    pub meter_fallback_url: Option<String>,
    /// Credential header name (B13/B16 apply the secret from secrets.json).
    pub auth_header: &'static str,
}

/// Provider-key id holding a Claude-token connection's separate usage
/// token (`"<connId>__usage"` in secrets.json). A long-term setup token
/// cannot read usage (403, missing `user:profile` scope), so the
/// short-lived login token lives under this second key: meter GETs use
/// it, chat and model-list fetches never do.
pub fn usage_key_id(conn_id: &str) -> String {
    format!("{conn_id}__usage")
}

/// Claude Code OAuth refresh-grant endpoint. Captured from real
/// claude.exe 2.1.354 traffic via local MITM on 2026-12-24 (see the
/// renewal hook in catalog.rs); pinned as a constant so renewal never
/// follows a user-supplied URL.
pub const CLAUDE_TOKEN_GRANT_URL: &str = "https://platform.claude.com/v1/oauth/token";

/// Public OAuth client id the Claude Code CLI presents on refresh.
/// Captured alongside the grant URL above (also 2026-12-24, claude.exe
/// 2.1.354); a public client id, not a secret.
pub const CLAUDE_TOKEN_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

/// Refresh-grant scope string captured from the same claude.exe
/// 2.1.354 grant request (space-separated, exact).
pub const CLAUDE_TOKEN_REFRESH_SCOPE: &str =
    "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload user:plugins user:privacy_consents:write";

/// User-Agent the Claude Code CLI sends on its refresh grant
/// (axios/1.15.2, captured 2026-12-24). Mirrored so the grant request
/// matches the CLI's shape; not a credential.
pub const CLAUDE_TOKEN_RENEWAL_UA: &str = "axios/1.15.2";

/// Provider-key id for the usage token's refresh token
/// (`"<connId>__usage_refresh"`): the access token is stored, but the
/// refresh token is NEVER stored by the server — refreshed tokens are
/// pushed write-only and discarded (api.rs `apply_write_only_usage_
/// refresh_token` / usage-tokens push), owned by the harness CLI.
/// Paired expiry row (`"<connId>__usage_exp"`, unix ms as decimal
/// string) is set only by a verified renewal push; a fresh refresh
/// paste clears it so no stale expiry survives (never an invented
/// +8h estimate).
pub fn usage_refresh_key_id(conn_id: &str) -> String {
    format!("{conn_id}__usage_refresh")
}

pub fn usage_exp_key_id(conn_id: &str) -> String {
    format!("{conn_id}__usage_exp")
}

pub fn connection_defaults(id: &str, kind: &ConnectionKind) -> ConnectionConfig {
    let base = match kind {
        ConnectionKind::OpenCodeGo => "https://opencode.ai/inference/go",
        ConnectionKind::OpenCodeZen => "https://opencode.ai/inference",
        ConnectionKind::Anthropic => "https://api.anthropic.com",
        ConnectionKind::OpenRouter => "https://openrouter.ai/api/v1",
        ConnectionKind::DeepSeek => "https://api.deepseek.com",
        ConnectionKind::OpenAi => "https://api.openai.com/v1",
        ConnectionKind::Nvidia => "https://integrate.api.nvidia.com/v1",
        ConnectionKind::Cloudflare => "https://api.cloudflare.com/client/v4/accounts/{account_id}/ai/v1",
        ConnectionKind::Gemini => "https://generativelanguage.googleapis.com/v1beta/openai",
        ConnectionKind::OpenAiCompat | ConnectionKind::Custom => "",
        // Wave-2: ACP harnesses are in-process stdio children; the
        // legacy loopback/harness URLs are retired (kept empty so
        // nothing dials them by default).
        ConnectionKind::ClaudeBridge => "",
        ConnectionKind::GeminiAntigravity => "",
        ConnectionKind::ClaudeToken => "https://api.anthropic.com",
        ConnectionKind::ElevenLabs => "https://api.elevenlabs.io/v1",
        ConnectionKind::CommandCode => "https://api.commandcode.ai/provider/v1",
        ConnectionKind::OpenDesign => "https://amr-link.open-design.ai/v1",
    };
    let join = |suffix: &str| format!("{base}{suffix}");
    let (models_url, models_fallback_url, meter_url, meter_fallback_url, auth_header) = match kind {
        ConnectionKind::OpenCodeGo => (
            join("/v1/models"),
            None,
            Some(join("/v1/usage")),
            Some("https://opencode.ai/zen/go/v1/usage".to_string()),
            "authorization",
        ),
        ConnectionKind::OpenCodeZen => (
            join("/v1/models"),
            None,
            Some(join("/v1/models")),
            Some("https://opencode.ai/console/api/v1/models".to_string()),
            "authorization",
        ),
        ConnectionKind::Anthropic => (join("/v1/models"), None, None, None, "x-api-key"),
        // OAuth usage meter is an absolute URL (ignores the pasted base):
        // only a login token with `user:profile` scope can read it.
        ConnectionKind::ClaudeToken => (
            join("/v1/models"),
            None,
            Some("https://api.anthropic.com/api/oauth/usage".to_string()),
            None,
            "authorization",
        ),
        ConnectionKind::OpenRouter => (join("/models"), None, Some(join("/key")), None, "authorization"),
        // DeepSeek direct: /models catalog, Bearer auth, no usage meter
        // yet — /user/balance is a known follow-up if the user wants it.
        ConnectionKind::DeepSeek => (join("/models"), None, None, None, "authorization"),
        ConnectionKind::Gemini => (join("/models"), None, None, None, "authorization"),
        // Custom + openai-compat: generic OpenAI-compatible catalog on
        // the user base; no meter endpoint.
        ConnectionKind::ClaudeBridge => (
            join("/healthz"),
            None,
            Some("https://api.anthropic.com/api/oauth/usage".to_string()),
            None,
            "authorization",
        ),
        ConnectionKind::GeminiAntigravity => (
            join("/healthz"),
            None,
            None,
            None,
            "authorization",
        ),
        ConnectionKind::ElevenLabs => (join("/models"), None, Some(join("/user/subscription")), None, "xi-api-key"),
        // Command Code: {base}/models, no meter, Bearer auth.
        ConnectionKind::CommandCode => (join("/models"), None, None, None, "authorization"),
        ConnectionKind::OpenDesign => (join("/models"), None, None, None, "authorization"),
        ConnectionKind::Custom | ConnectionKind::OpenAiCompat => {
            (join("/models"), None, None, None, "authorization")
        }
        _ => (join("/models"), None, None, None, "authorization"),
    };
    ConnectionConfig {
        id: id.to_string(),
        kind: *kind,
        base_url: base.to_string(),
        models_url,
        models_fallback_url,
        meter_url,
        meter_fallback_url,
        auth_header,
    }
}

/// Rebase a kind's defaults onto the user-supplied base URL: derive the
/// models/meter URLs from that base (same suffixes as
/// `connection_defaults`) so a GUI-added provider lists its own models
/// instead of the kind's canned deployment. An empty base keeps the
/// defaults untouched.
pub fn with_base_url(mut cfg: ConnectionConfig, base_url: &str) -> ConnectionConfig {
    let mut base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return cfg;
    }
    // Finding 2: kinds below append /v1 themselves, so a pasted
    // trailing /v1 would double to /v1/v1. Strip it first; the stored
    // base_url follows, and chat_request_url still derives .../v1/chat.
    if matches!(cfg.kind, ConnectionKind::OpenCodeGo | ConnectionKind::OpenCodeZen | ConnectionKind::Anthropic | ConnectionKind::ClaudeToken) {
        if let Some(stripped) = base.strip_suffix("/v1") {
            if !stripped.is_empty() {
                base = stripped.trim_end_matches('/');
            }
        }
    }
    cfg.base_url = base.to_string();
    cfg.models_url = format!("{base}/models");
    cfg.models_fallback_url = None;
    cfg.meter_url = None;
    cfg.meter_fallback_url = None;
    match cfg.kind {
        ConnectionKind::OpenCodeGo => {
            cfg.models_url = format!("{base}/v1/models");
            cfg.meter_url = Some(format!("{base}/v1/usage"));
        }
        ConnectionKind::OpenCodeZen => {
            cfg.models_url = format!("{base}/v1/models");
            cfg.meter_url = Some(format!("{base}/v1/models"));
            cfg.meter_fallback_url = Some("https://opencode.ai/console/api/v1/models".to_string());
        }
        ConnectionKind::Anthropic => {
            cfg.models_url = format!("{base}/v1/models");
        }
        ConnectionKind::ClaudeToken => {
            cfg.models_url = format!("{base}/v1/models");
            // Absolute meter URL: never derived from the pasted base.
            cfg.meter_url = Some("https://api.anthropic.com/api/oauth/usage".to_string());
        }
        ConnectionKind::ClaudeBridge => {
            // The harness's pushed access token reads the same OAuth
            // usage endpoint; never derived from the bridge base URL.
            cfg.meter_url = Some("https://api.anthropic.com/api/oauth/usage".to_string());
        }
        ConnectionKind::OpenRouter => {
            cfg.meter_url = Some(format!("{base}/key"));
        }
        ConnectionKind::ElevenLabs => {
            cfg.meter_url = Some(format!("{base}/user/subscription"));
        }
        _ => {}
    }
    cfg
}

/// Per-conversation fallback session id: first 16 bytes (32 hex) of
/// SHA-256 over `router_key` + first system + first user message text.
/// Stable across turns of one conversation (first messages repeat);
/// differs between conversations; carries no message text or key
/// material in the emitted id.
pub fn derived_session_id(ctx: &SessionContext, body: &Value) -> String {
    use sha2::Digest as _;
    let text_of = |m: &Value| -> String {
        match m.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => m
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }
    };
    let first = |role: &str| -> String {
        body.get("messages")
            .and_then(Value::as_array)
            .and_then(|ms| ms.iter().find(|m| m.get("role").and_then(Value::as_str) == Some(role)))
            .map(&text_of)
            .unwrap_or_default()
    };
    let input_first = |role: &str| -> String {
        body.get("input")
            .and_then(Value::as_array)
            .and_then(|ms| ms.iter().find(|m| m.get("role").and_then(Value::as_str) == Some(role)))
            .map(&text_of)
            .unwrap_or_default()
    };
    let system = {
        let from_field = match body.get("system") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        if from_field.is_empty() {
            first("system")
        } else {
            from_field
        }
    };
    let user = {
        let u = first("user");
        if u.is_empty() {
            input_first("user")
        } else {
            u
        }
    };
    let material = format!("{}\n{}\n{}", ctx.router_key, system, user);
    let digest = sha2::Sha256::digest(material.as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// Go `x-opencode-session` value: a deterministic alias of the caller's
/// own session id (fallback derived from `body` when the caller sent no
/// identity). Go rejects a missing/empty session with 400
/// `MissingSessionID`, so some value is always emitted. The alias is
/// keyed only by the original id: one session keeps one alias behind any
/// router key, and the response path can restore the real id from it.
pub fn go_session_header(ctx: &SessionContext, body: &Value) -> String {
    if let Some(alias) = &ctx.aliases.session {
        return alias.clone();
    }
    go_session_header_aliased(ctx, body)
}

fn go_session_header_aliased(ctx: &SessionContext, body: &Value) -> String {
    let seed = ctx
        .session_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| ctx.affinity.clone().filter(|s| !s.trim().is_empty()));
    match seed {
        Some(seed) => {
            use sha2::Digest as _;
            let digest = sha2::Sha256::digest(
                format!("{}\n{}", ctx.router_key, seed).as_bytes(),
            );
            digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
        }
        None => derived_session_id(ctx, body),
    }
}



/// True when the client UA would trip Go's Cloudflare bot wall
/// (403/1010): absent/empty, or a generic HTTP-library UA with no
/// product token. Verified live 2026-12-25: `Python-urllib` blocked,
/// `reqwest`, `curl`, `axios`, `node-fetch`, `duskrouter/1.0` pass.
fn go_ua_blocked(ua: &str) -> bool {
    let u = ua.trim();
    if u.is_empty() {
        return true;
    }
    let l = u.to_ascii_lowercase();
    const BLOCKED: [&str; 7] = [
        "python-urllib",
        "python-requests",
        "go-http-client",
        "curl",
        "java/",
        "java",
        "curl/",
    ];
    if BLOCKED.iter().any(|p| l == *p || l.starts_with(p)) {
        return true;
    }
    false
}

/// `prompt_cache_key`: client value verbatim (non-empty), else this
/// session's alias (never the raw harness id), else affinity clamped to
/// 64 chars (spec §7.9; pipeline `prepare_openai_body` applies the same
/// rule to the body).
pub fn prompt_cache_key_for(existing: Option<&str>, ctx: &SessionContext) -> Option<String> {
    if let Some(v) = existing.filter(|s| !s.is_empty()) {
        return Some(v.to_string());
    }
    if let Some(session) = &ctx.aliases.session {
        return Some(session.clone());
    }
    ctx.cache_affinity()
}

/// Session-bearing header name (Go/Zen session, parent, or agent surfaces).
fn is_session_bearing_header(lower: &str) -> bool {
    lower.contains("session") || lower.contains("parent") || lower.contains("agent")
}

/// Free Go/Zen relay with identity mapped: every session-bearing value
/// that is one of this request's harness ids becomes its alias (parent
/// values their own alias), while UA/project/client stay verbatim — that
/// earnest fingerprint is exactly what the free gate checks. Guarantees
/// `x-opencode-session` is present.
pub(crate) fn aliased_relay(ctx: &SessionContext) -> Vec<(String, String)> {
    let a = &ctx.aliases;
    let exact = |value: &str| -> Option<String> {
        if a.session_raw.as_deref() == Some(value) {
            a.session.clone()
        } else if a.parent_raw.as_deref() == Some(value) {
            a.parent.clone()
        } else if a.claude_raw.as_deref() == Some(value) {
            a.claude.clone()
        } else if a.parent_claude_raw.as_deref() == Some(value) {
            a.parent_claude.clone()
        } else if a.agent_raw.as_deref() == Some(value) {
            a.agent.clone()
        } else {
            None
        }
    };
    let mut out: Vec<(String, String)> = Vec::new();
    for (name, value) in &ctx.relay_headers {
        let lower = name.to_ascii_lowercase();
        // user-agent contains "agent" but is fingerprint, not identity.
        if is_session_bearing_header(&lower) && lower != "user-agent" {
            if let Some(mapped) = exact(value) {
                out.push((name.clone(), mapped));
                continue;
            }
            // Unmatched session-bearing values NEVER relay verbatim
            // when they carry a harness token: replace with this
            // session's alias, else drop the header entirely.
            if crate::session_alias::is_session_token(value) || value.contains("ses_") {
                if let Some(session) = &a.session {
                    out.push((name.clone(), session.clone()));
                }
                continue;
            }
            // Second parent/agent headers carrying a distinct raw id
            // (UUID-shaped Claude agent surface): collapse onto the
            // registered claude/parent-claude alias, never the raw id.
            if lower.contains("parent") && lower != "traceparent" {
                let repl = if lower.contains("claude") {
                    a.parent_claude.clone().or_else(|| a.claude.clone())
                } else {
                    a.parent.clone().or_else(|| a.session.clone())
                };
                match repl {
                    Some(repl) => out.push((name.clone(), repl)),
                    None => continue,
                }
                continue;
            }
            if lower.contains("agent") {
                match a.agent.clone().or_else(|| a.claude.clone()) {
                    Some(repl) => out.push((name.clone(), repl)),
                    None => continue,
                }
                continue;
            }
            // R3: any other unmatched session-bearing header (distinct
            // affinity/UUID values on x-session-affinity, x-session-id,
            // x-claude-code-session-id, x-opencode-session) must never
            // relay verbatim when a session is known — claude-named
            // takes the claude alias, others the session alias, and
            // the header drops when neither exists. Trace headers
            // (traceparent/b3) and user-agent (excluded above) stay
            // verbatim fingerprint.
            if lower != "traceparent" && lower != "b3" {
                let repl = if lower.contains("claude") {
                    a.claude.clone().or_else(|| a.session.clone())
                } else {
                    a.session.clone()
                };
                match repl {
                    Some(repl) => out.push((name.clone(), repl)),
                    None => continue,
                }
                continue;
            }
        }
        out.push((name.clone(), value.clone()));
    }
    if !out.iter().any(|(n, _)| n.eq_ignore_ascii_case("x-opencode-session")) {
        if let Some(session) = &ctx.aliases.session {
            out.push(("x-opencode-session".to_string(), session.clone()));
        }
    }
    out
}

/// The Claude alias for `raw` when this context carries one, else the
/// per-request opaque derivation used before the alias store existed.
pub(crate) fn claude_alias_for(ctx: &SessionContext, raw: &str) -> String {
    if ctx.aliases.claude_raw.as_deref() == Some(raw) {
        if let Some(alias) = &ctx.aliases.claude {
            return alias.clone();
        }
    }
    if ctx.aliases.parent_claude_raw.as_deref() == Some(raw) {
        if let Some(alias) = &ctx.aliases.parent_claude {
            return alias.clone();
        }
    }
    opaque_claude_id(ctx, raw)
}

/// Header set B13 sends upstream for one connection kind. Go/Zen get a
/// deterministic alias in `x-opencode-session` + our own UA (the raw
/// caller-visible `ses_*` id never leaves DuskRouter, and the reply path
/// can restore it from the alias); Claude-bound kinds (Anthropic +
/// ClaudeToken) relay the sidecar's claude-cli UA, derived session headers
/// and Claude Code framing; other kinds get no explicit UA.
pub fn headers_for_connection(
    kind: &ConnectionKind,
    ctx: &SessionContext,
    body: &Value,
) -> Vec<(String, String)> {
    match kind {
        ConnectionKind::OpenCodeGo | ConnectionKind::OpenCodeZen => {
            // Free OpenCode models are gated on genuine harness+session
            // identity (not API key): relay inbound identity verbatim,
            // incl. real UA. Non-free Go/Zen authenticate via API key:
            // keep derived opaque session + duskrouter UA; raw identity
            // never leaves DuskRouter.
            let is_free_model = body
                .get("model")
                .and_then(Value::as_str)
                .is_some_and(|m| m.to_ascii_lowercase().contains("free"));
            if is_free_model {
                // Aliased relay whenever aliases exist — and whenever
                // the raw relay carries a ses_ token at all: verbatim
                // relay must never leak a harness id (aliased_relay
                // drops/replaces unmatched session-bearing values).
                let relay_has_ses = ctx
                    .relay_headers
                    .iter()
                    .any(|(_, v)| crate::session_alias::is_session_token(v) || v.contains("ses_"));
                if ctx.aliases.session.is_some()
                    || ctx.aliases.parent.is_some()
                    || ctx.aliases.claude.is_some()
                    || relay_has_ses
                {
                    return aliased_relay(&ctx);
                }
                return ctx.relay_headers.clone();
            }
            // Security decision (supersedes §29A verbatim relay): Go/Zen
            // require an `x-opencode-session` header (400 MissingSessionID
            // without it), but the value must be an opaque derived id —
            // never the caller's raw session/affinity/project/client
            // identity, and never the caller's User-Agent (it announces
            // the OpenCode harness). Header name kept; value derived.
            vec![
                ("x-opencode-session".to_string(), go_session_header(ctx, body)),
                ("user-agent".to_string(), "duskrouter/1.0".to_string()),
            ]
        }
        // Command Code requires a session id on every request
        // (Provider API docs). Preferred header
        // `CommandCode-Session-Id`; never relay the caller's raw id
        // (OpenCode sends raw `x-session-id`) — reuse the Go opaque
        // derivation (sha256(router_key + seed), derived fallback).
        ConnectionKind::CommandCode => vec![
            (
                "CommandCode-Session-Id".to_string(),
                go_session_header(ctx, body),
            ),
        ],
        // Anthropic + ClaudeToken: relay the sidecar's claude-cli
        // identity (UA from sidecar /healthz, derived session/parent
        // headers, `x-app: cli`); never DuskRouter's own UA or the
        // caller's raw session ids.
        ConnectionKind::Anthropic | ConnectionKind::ClaudeToken => {
            headers_for_claude_identity(kind, ctx, &body, &crate::claude_sidecar::claude_cli_user_agent())
        }
        _ => vec![],
    }
}

/// Claude-bound headers with an explicit claude-cli User-Agent. The
/// production caller sources the UA from the sidecar identity; tests
/// pass a version here to prove it is not hardcoded.
pub(crate) fn headers_for_claude_identity(
    _kind: &ConnectionKind,
    ctx: &SessionContext,
    _body: &Value,
    claude_ua: &str,
) -> Vec<(String, String)> {
    let mut out = vec![
        ("user-agent".to_string(), claude_ua.to_string()),
        ("x-app".to_string(), "cli".to_string()),
    ];
    let seed = ctx
        .session_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| ctx.affinity.clone().filter(|s| !s.trim().is_empty()));
    if let Some(seed) = seed {
        out.push((
            "x-claude-code-session-id".to_string(),
            claude_alias_for(ctx, &seed),
        ));
    }
    if let Some(parent) = ctx
        .parent_session_id
        .clone()
        .filter(|s| !s.trim().is_empty())
    {
        out.push((
            "x-claude-code-parent-agent-id".to_string(),
            claude_alias_for(ctx, &parent),
        ));
    }
    out
}

/// Opaque derived Claude session/parent id (same scheme as Go session):
/// sha256(router_key + seed), first 16 bytes hex. Never the raw caller id.
fn opaque_claude_id(ctx: &SessionContext, seed: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(format!("{}\n{}", ctx.router_key, seed).as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// Manual `funded` flag on an `opencode-zen` connection entry
/// (`duskrouter.connections.<id>.funded`, default false). Paid Zen
/// inclusion reads this via `zen_balance::paid_zen_included`.
pub fn connection_funded(conn_entry: &Value) -> bool {
    conn_entry.get("funded").and_then(Value::as_bool).unwrap_or(false)
}

/// Redact raw `ses_*` harness session tokens to `[session-id]`.
pub fn redact_session_ids(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        if line[i..].starts_with("ses_")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let mut j = i + 4;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'-')
            {
                j += 1;
            }
            if j > i + 4 {
                out.push_str("[session-id]");
                i = j;
                continue;
            }
        }
        // Push one full UTF-8 char.
        let ch_len = match bytes[i] {
            b if b < 0x80 => 1,
            b if b >> 5 == 0b110 => 2,
            b if b >> 4 == 0b1110 => 3,
            _ => 4,
        };
        let end = (i + ch_len).min(bytes.len());
        out.push_str(&line[i..end]);
        i = end;
    }
    out
}

/// Redact raw `ses_*` tokens in every string of a JSON body (caller
/// identity must never reach Anthropic upstream).
pub fn redact_body_session_ids(value: &mut Value) {
    match value {
        Value::String(s) => {
            if s.contains("ses_") {
                let cleaned = redact_session_ids(s);
                if cleaned != *s {
                    *s = cleaned;
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_body_session_ids(item);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                redact_body_session_ids(v);
            }
        }
        _ => {}
    }
}

/// ZDR header for a kind, when forcing is on. Command Code is the
/// only kind with a documented per-request switch (`x-cmd-zdr: 1`,
/// verified in its Provider API docs); every other kind sends
/// nothing — OpenRouter ZDR is a body field (upstream.rs), and no
/// other public provider documents a per-request ZDR switch.
pub fn zdr_header_for(kind: &ConnectionKind, force: bool) -> Option<(&'static str, &'static str)> {
    if !force {
        return None;
    }
    if *kind == ConnectionKind::CommandCode || kind.as_str() == "command-code" {
        Some(("x-cmd-zdr", "1"))
    } else {
        None
    }
}

/// Effective global `duskrouter.forceZdr`: default `true` when absent
/// (privacy floor); `false` only on explicit `false`; non-bool values
/// fall back to the default (validation rejects them on write paths).
pub fn force_zdr_enabled(config: &Value) -> bool {
    match config
        .get("duskrouter")
        .and_then(|d| d.get("forceZdr"))
        .and_then(Value::as_bool)
    {
        Some(v) => v,
        None => true,
    }
}

/// Per-connection `forceZdr` bool override wins over `global` when
/// present as a bool; absent/non-bool inherits the global.
pub fn connection_force_zdr(conn_cfg: &Value, global: bool) -> bool {
    match conn_cfg.get("forceZdr").and_then(Value::as_bool) {
        Some(v) => v,
        None => global,
    }
}

/// Effective `shareGoAccounts` (decisions §20, one switch): `false` when
/// fewer than 2 Go connections; explicit configured value otherwise;
/// default `true` iff >=2 Go connections serve the same model.
pub fn effective_share_go_accounts(
    configured: Option<bool>,
    go_connection_count: usize,
    serves_same_model: bool,
) -> bool {
    if go_connection_count < 2 {
        return false;
    }
    configured.unwrap_or(serves_same_model)
}

/// Unified OpenCode family for connection `id` + merged-config entry
/// (see [`autorouter_core_impl::allowance::opencode_kind`]).
pub fn connection_entry_kind(
    id: &str,
    entry: &Value,
) -> autorouter_core_impl::allowance::OpencodeKind {
    autorouter_core_impl::allowance::opencode_kind(id, Some(entry))
}

/// [`connection_entry_kind`] for the server's provider metadata JSON
/// (which carries a precomputed `opencodeKind` tag because its `type`
/// defaults for display); falls back to classifying the object itself.
pub fn provider_json_opencode_kind(
    id: &str,
    p: &Value,
) -> autorouter_core_impl::allowance::OpencodeKind {
    use autorouter_core_impl::allowance::OpencodeKind;
    match p.get("opencodeKind").and_then(Value::as_str) {
        Some(tag) => OpencodeKind::from_tag(tag),
        None => connection_entry_kind(id, p),
    }
}

pub fn provider_json_is_go(id: &str, p: &Value) -> bool {
    provider_json_opencode_kind(id, p) == autorouter_core_impl::allowance::OpencodeKind::Go
}

pub fn provider_json_is_opencode(id: &str, p: &Value) -> bool {
    provider_json_opencode_kind(id, p).is_opencode()
}

/// Whether a merged-config connection entry is a Go account, using the
/// shared [`autorouter_core_impl::allowance::opencode_kind`] rule
/// (`type`, `connectionType`, Go plan, or `opencode-go` prefix).
pub fn connection_entry_is_go(id: &str, entry: &Value) -> bool {
    connection_entry_kind(id, entry) == autorouter_core_impl::allowance::OpencodeKind::Go
}

/// Whether a merged-config connection entry is OpenCode (Go or Zen).
pub fn connection_entry_is_opencode(id: &str, entry: &Value) -> bool {
    connection_entry_kind(id, entry).is_opencode()
}

/// [`connection_entry_is_go`] for a connection id in a merged config
/// document (`duskrouter.connections[id]`). Absent connection: only the
/// id-prefix rule applies.
pub fn config_connection_is_go(config: &Value, id: &str) -> bool {
    match config.pointer("/duskrouter/connections").and_then(|c| c.get(id)) {
        Some(entry) => connection_entry_is_go(id, entry),
        None => autorouter_core_impl::allowance::opencode_kind(id, None)
            == autorouter_core_impl::allowance::OpencodeKind::Go,
    }
}

/// Whether an allowance-doc provider entry marks a Go account (same
/// shared classifier as [`connection_entry_is_go`]).
pub fn allowance_provider_is_go(provider: &str, entry: Option<&Value>) -> bool {
    autorouter_core_impl::allowance::opencode_kind(provider, entry)
        == autorouter_core_impl::allowance::OpencodeKind::Go
}

/// Whether a usage entry's key was rejected (auth failed), so it
/// must never receive shared traffic regardless of any refreshed
/// remaining windows carried alongside.
pub fn usage_key_rejected(entry: &Value) -> bool {
    entry.get("keyRejected").and_then(Value::as_bool).unwrap_or(false)
        || entry.get("status").and_then(Value::as_str) == Some("auth_failed")
}

/// Go connection ids in a merged config (`duskrouter.connections`),
/// using the shared [`connection_entry_is_go`] classifier, in config
/// order.
pub fn go_connection_ids(config: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(conns) = config
        .get("duskrouter")
        .and_then(|d| d.get("connections"))
        .and_then(Value::as_object)
    {
        for (id, entry) in conns {
            if connection_entry_is_go(id, entry) {
                out.push(id.clone());
            }
        }
    }
    out
}

/// Sharing profile for an allowance doc / merged config: `balanced`
/// (default) or `failover`. Saved legacy values (`usage-first`,
/// `capacity-first`) load as `failover` (same primary-account behaviour);
/// anything else falls back to `balanced`.
pub fn normalize_load_balance_profile(raw: &str) -> &'static str {
    match raw.trim() {
        "failover" | "usage-first" | "capacity-first" => "failover",
        _ => "balanced",
    }
}

pub fn load_balance_profile_for_doc_pub(doc: &Value) -> &'static str {
    load_balance_profile_for_doc(doc)
}

fn load_balance_profile_for_doc(doc: &Value) -> &'static str {
    normalize_load_balance_profile(
        doc.get("loadBalanceProfile")
            .or_else(|| doc.get("duskrouter").and_then(|d| d.get("loadBalanceProfile")))
            .and_then(Value::as_str)
            .unwrap_or("balanced"),
    )
}

/// Dynamic Weighting effective settings read from a merged config
/// (or an allowance doc carrying a stamped `dynamicWeighting`
/// object). Defaults (refined 2026-12-28): sharing follows the
/// legacy Go switch, balanced = cheapest-first at 15%, failover =
/// my-order at 0%. Auto-grouping is per provider: Claude
/// subscription and Google/Gemini sign-in default UNCHECKED (never
/// grouped, never same-model failover), every other provider
/// checked. `auto_group_providers`: `None` (block absent or key
/// absent) means "use the kind defaults"; `Some(list)` is the
/// explicit checked list — an empty list means nobody is checked
/// (DW2 fix 2: untick-all must survive reload, not revert).
pub struct DwSettings {
    pub sharing: bool,
    pub order: String,
    pub switch_away: f64,
    pub auto_group: bool,
    pub auto_group_providers: Option<Vec<String>>,
    /// `lastResortProviders`: providers marked "always rank last
    /// fallback" (I7). `None` (key absent) = nobody; `Some([])` =
    /// explicit nobody. Mirrors `auto_group_providers` presence.
    pub last_resort_providers: Option<Vec<String>>,
}

fn dw_str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Effective Dynamic Weighting settings for `profile`
/// (`"balanced"` / `"failover"`). `doc` may be the merged config
/// (`duskrouter.dynamicWeighting`) or an allowance doc with a
/// stamped top-level `dynamicWeighting` object.
pub fn dw_settings_for(doc: &Value, profile: &str) -> DwSettings {
    let dw = doc
        .pointer("/duskrouter/dynamicWeighting")
        .or_else(|| doc.get("dynamicWeighting"));
    let prof = if profile == "failover" { "failover" } else { "balanced" };
    let (def_order, def_away) = if prof == "failover" { ("order", 0.0) } else { ("cheapest", 0.15) };
    let mut order = def_order.to_string();
    let mut away = def_away;
    if let Some(p) = dw.and_then(|d| d.get(prof)).and_then(Value::as_object) {
        if let Some(o) = p.get("order").and_then(Value::as_str) {
            let o = o.trim();
            if matches!(o, "cheapest" | "order") {
                order = o.to_string();
            }
        }
        if let Some(a) = p.get("switchAway").and_then(Value::as_f64) {
            if a.is_finite() {
                away = a.clamp(0.0, 0.9);
            }
        }
    }
    // Sharing: new block wins; else legacy auto.shareGoAccounts;
    // else on (existing default behaviour when eligible accounts
    // exist — the <2 Go gate still applies to the Go split).
    let sharing = dw
        .and_then(|d| d.get("sharing"))
        .and_then(Value::as_bool)
        .or_else(|| doc.pointer("/auto/shareGoAccounts").and_then(Value::as_bool))
        .or_else(|| doc.get("duskrouter").and_then(|d| d.get("shareGoAccounts")).and_then(Value::as_bool))
        .unwrap_or(true);
    let auto_group = dw
        .and_then(|d| d.get("autoGroup"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    DwSettings {
        sharing,
        order,
        switch_away: away,
        auto_group,
        // Key present (even `[]`) = explicit list; absent = kind defaults.
        auto_group_providers: dw.and_then(|d| {
            if d.get("autoGroupProviders").is_some() {
                Some(dw_str_list(d.get("autoGroupProviders")))
            } else {
                None
            }
        }),
        last_resort_providers: dw.and_then(|d| {
            if d.get("lastResortProviders").is_some() {
                Some(dw_str_list(d.get("lastResortProviders")))
            } else {
                None
            }
        }),
    }
}

/// Kind-only Auto-group default (no entry facts): subscription
/// kinds tick except the Claude/Google sign-ins (bridge/token/
/// Antigravity), which stay unticked; payg kinds unticked — paid
/// same-model backup is opt-in. Entry-aware callers prefer
/// `auto_group_default_for_entry` (plan set / free / local facts
/// can tick a payg kind); this stays for the DwSettings-only path
/// and unknown connections (legacy id-prefix) with no entry.
pub fn auto_group_default(kind: ConnectionKind) -> bool {
    if matches!(kind, ConnectionKind::ElevenLabs) {
        return false;
    }
    if matches!(
        kind,
        ConnectionKind::ClaudeBridge | ConnectionKind::ClaudeToken | ConnectionKind::GeminiAntigravity
    ) {
        return false;
    }
    kind.is_subscription()
}

/// Whether `conn_id` of `kind` is auto-grouped (checked) under
/// `settings`: the master switch off means nobody groups; an
/// explicit checked list replaces the kind defaults (listed =
/// checked, unlisted = unchecked); with no list the kind default
/// decides.
pub fn auto_group_checked(settings: &DwSettings, conn_id: &str, kind: &ConnectionKind) -> bool {
    if !settings.auto_group {
        return false;
    }
    auto_group_ticked(settings, conn_id, kind)
}

/// The provider's STORED tick, ignoring the master switch: an
/// explicit checked list replaces the kind defaults (listed =
/// ticked); with no list the kind default decides. Dynamic
/// Weighting renders this (disabled while the master is off) so
/// turning the master back on restores the user's previous ticks
/// instead of the tick made while it was off silently vanishing.
pub fn auto_group_ticked(settings: &DwSettings, conn_id: &str, kind: &ConnectionKind) -> bool {
    match &settings.auto_group_providers {
        None => auto_group_default(*kind),
        Some(list) => list.iter().any(|x| x == conn_id),
    }
}

/// One connection's Auto-group default from its own entry facts:
/// kind, whether a plan is set, whether the entry is explicitly
/// marked free (`kind: "free"` — the same marker core's
/// `is_free_ref_parts` honours), and its configured base URL.
/// Ticked by default only for an included plan (subscription kind
/// or a plan set, e.g. OpenDesign `od-go`) or a provider that can
/// never bill (explicitly free, or a local/private-network
/// endpoint, reusing proxy's private-IP-literal rule incl.
/// loopback and `localhost`). Claude/Google sign-ins stay
/// unticked as before; ElevenLabs (audio-only) never ticks.
/// Everything else — pay-as-you-go with no plan on a public
/// endpoint — starts unticked, so paid same-model backup only
/// happens once the user ticks the box.
pub fn auto_group_default_for_entry(
    kind: ConnectionKind,
    has_plan: bool,
    is_free: bool,
    base_url: Option<&str>,
) -> bool {
    if matches!(kind, ConnectionKind::ElevenLabs) {
        return false;
    }
    if matches!(
        kind,
        ConnectionKind::ClaudeBridge | ConnectionKind::ClaudeToken | ConnectionKind::GeminiAntigravity
    ) {
        return false;
    }
    if is_included_plan(kind, has_plan) || is_free {
        return true;
    }
    base_url.is_some_and(|u| crate::proxy::is_local_or_private_base_url(u))
}

/// Whether `conn_id`'s entry in `doc` is explicitly marked free
/// (`kind: "free"` / `free: true`): a provider that can never
/// bill, so its Auto-group box ticks by default even without a
/// plan. Core's `is_free_ref_parts` honours the same `kind`
/// marker.
fn conn_is_free(doc: &Value, conn_id: &str) -> bool {
    let entry = doc.pointer("/duskrouter/connections").and_then(|c| c.get(conn_id));
    let Some(e) = entry else { return false };
    if e.get("kind").and_then(Value::as_str).is_some_and(|k| k.trim().eq_ignore_ascii_case("free")) {
        return true;
    }
    e.get("free").and_then(Value::as_bool).unwrap_or(false)
}

/// Ticked state for `conn_id` in `doc` using the entry-aware
/// default. A saved explicit list wins for every provider
/// (listed = ticked, unlisted = unticked — the DW2 contract):
/// the DW form writes the whole rendered list on save, so an
/// absent id is a saved untick, and re-defaulting it later would
/// silently undo a deliberate untick. Consequence, reported
/// honestly: a provider that gains a plan (or a free/local
/// endpoint) AFTER its unticked state was saved stays unticked
/// until the user ticks it once by hand — fail-closed, never an
/// unexpected paid backup. With no saved list, the entry-aware
/// default (`auto_group_default_for_entry`) decides.
fn auto_group_ticked_in_doc_entry(doc: &Value, settings: &DwSettings, conn_id: &str, kind: ConnectionKind) -> bool {
    match &settings.auto_group_providers {
        Some(list) => list.iter().any(|x| x == conn_id),
        None => {
            let entry = doc.pointer("/duskrouter/connections").and_then(|c| c.get(conn_id));
            let has_plan = conn_has_plan(doc, conn_id);
            let is_free = conn_is_free(doc, conn_id);
            let base_url = entry.and_then(|e| e.get("baseUrl")).and_then(Value::as_str);
            auto_group_default_for_entry(kind, has_plan, is_free, base_url)
        }
    }
}

/// Whether `conn_id` carries a plan in config (`plan` field on its
/// connection entry). A provider with a plan set (e.g. OpenDesign
/// `od-go`) is an included plan for ordering, even though its kind
/// classifies pay-as-you-go by default.
pub fn conn_has_plan(doc: &Value, conn_id: &str) -> bool {
    doc.pointer("/duskrouter/connections")
        .and_then(|c| c.get(conn_id))
        .and_then(|e| e.get("plan"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

/// Whether `kind` (+ optional configured plan) counts as an included
/// plan for grouping/ordering: subscription kinds always; any kind
/// with a plan set (planned OpenDesign) also. Pay-as-you-go without
/// a plan returns false — the checkbox (or include list) decides.
pub fn is_included_plan(kind: ConnectionKind, has_plan: bool) -> bool {
    kind.is_subscription() || has_plan
}

/// Whether `conn_id` (kind parsed from its config `type` when the
/// entry is present, else the legacy id-prefix rules) is
/// auto-grouped under the Dynamic Weighting settings in `doc`.
/// Unknown connections use the kind defaults (checked except
/// Claude/Gemini sign-in shapes by id).
pub fn auto_group_checked_in_doc(doc: &Value, conn_id: &str) -> bool {
    let settings = dw_settings_for(doc, "balanced");
    let entry = doc.pointer("/duskrouter/connections").and_then(|c| c.get(conn_id));
    let kind = match entry.and_then(|e| e.get("type")).and_then(Value::as_str) {
        Some(t) => ConnectionKind::parse(t),
        None => {
            if conn_id == "claude-bridge" || conn_id.starts_with("claude") {
                ConnectionKind::ClaudeBridge
            } else if conn_id.contains("gemini") {
                ConnectionKind::GeminiAntigravity
            } else {
                ConnectionKind::OpenAiCompat
            }
        }
    };
    if !settings.auto_group {
        return false;
    }
    auto_group_ticked_in_doc_entry(doc, &settings, conn_id, kind)
}

/// The stored tick for `conn_id` in `doc`, ignoring the master
/// switch (Dynamic Weighting renders it disabled while the
/// master is off, so the previous ticks survive the master
/// being turned off and back on).
pub fn auto_group_ticked_in_doc(doc: &Value, conn_id: &str) -> bool {
    let settings = dw_settings_for(doc, "balanced");
    let entry = doc.pointer("/duskrouter/connections").and_then(|c| c.get(conn_id));
    let kind = match entry.and_then(|e| e.get("type")).and_then(Value::as_str) {
        Some(t) => ConnectionKind::parse(t),
        None => {
            if conn_id == "claude-bridge" || conn_id.starts_with("claude") {
                ConnectionKind::ClaudeBridge
            } else if conn_id.contains("gemini") {
                ConnectionKind::GeminiAntigravity
            } else {
                ConnectionKind::OpenAiCompat
            }
        }
    };
    auto_group_ticked_in_doc_entry(doc, &settings, conn_id, kind)
}

/// Every configured connection in `doc` whose Auto-group box is
/// unchecked (Dynamic Weighting stamp for core decide + proxy).
/// Empty when the master switch is off-checked for all (then every
/// provider is unchecked and listed) or when all are checked.
/// I7: providers marked last-resort AND carrying the stored
/// Auto-group tick in `doc` (sharing on). Stored-tick semantics
/// (like `auto_group_ticked_in_doc`): the mark renders/preserves
/// while the master switch is off; hosts that need EFFECTIVE
/// grouping additionally gate on the master (adapter stamp, walk
/// tail). Empty when the key is absent or nobody qualifies.
pub fn last_resort_providers_in_doc(doc: &Value) -> Vec<String> {
    let settings = dw_settings_for(doc, "balanced");
    if !settings.sharing {
        return Vec::new();
    }
    let Some(marked) = &settings.last_resort_providers else {
        return Vec::new();
    };
    let mut out: Vec<String> = marked
        .iter()
        .filter(|p| auto_group_ticked_in_doc(doc, p))
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn unchecked_providers_in_doc(doc: &Value) -> Vec<String> {
    let settings = dw_settings_for(doc, "balanced");
    let mut out = Vec::new();
    if let Some(conns) = doc.pointer("/duskrouter/connections").and_then(Value::as_object) {
        for id in conns.keys() {
            if !auto_group_checked_in_doc(doc, id) {
                out.push(id.clone());
            }
        }
    }
    let _ = settings;
    out.sort();
    out.dedup();
    out
}

/// Strict `duskrouter.dynamicWeighting` validation (save path).
/// Absent block is valid (defaults); present block must be an
/// object with the known fields in range. Errors name the field.
pub fn validate_dynamic_weighting(doc: &Value) -> Result<(), String> {
    let Some(dw) = doc.pointer("/duskrouter/dynamicWeighting") else {
        return Ok(());
    };
    if dw.is_null() {
        return Ok(());
    }
    let Some(obj) = dw.as_object() else {
        return Err(format!("duskrouter.dynamicWeighting: must be an object, got {dw}"));
    };
    if let Some(v) = obj.get("sharing") {
        if !v.is_null() && v.as_bool().is_none() {
            return Err(format!("duskrouter.dynamicWeighting.sharing: must be true or false, got {v}"));
        }
    }
    if let Some(v) = obj.get("autoGroup") {
        if !v.is_null() && v.as_bool().is_none() {
            return Err(format!("duskrouter.dynamicWeighting.autoGroup: must be true or false, got {v}"));
        }
    }
    for key in ["autoGroupProviders", "lastResortProviders"] {
        if let Some(v) = obj.get(key) {
            if !v.is_null() {
                let Some(arr) = v.as_array() else {
                    return Err(format!("duskrouter.dynamicWeighting.{key}: must be a list of names, got {v}"));
                };
                for (i, x) in arr.iter().enumerate() {
                    match x.as_str() {
                        Some(s) if !s.trim().is_empty() => {}
                        _ => return Err(format!("duskrouter.dynamicWeighting.{key}[{i}]: must be a non-empty name")),
                    }
                }
                // I7: last-resort entries must name a configured
                // connection (typos would silently mark nobody).
                if key == "lastResortProviders" {
                    let known = doc
                        .pointer("/duskrouter/connections")
                        .and_then(Value::as_object)
                        .map(|c| c.keys().cloned().collect::<std::collections::HashSet<String>>())
                        .unwrap_or_default();
                    for x in arr {
                        let name = x.as_str().unwrap_or("").trim();
                        if !known.contains(name) {
                            return Err(format!(
                                "duskrouter.dynamicWeighting.lastResortProviders: unknown provider {name:?} (not in duskrouter.connections)"
                            ));
                        }
                    }
                }
            }
        }
    }
    for prof in ["balanced", "failover"] {
        if let Some(p) = obj.get(prof) {
            if p.is_null() {
                continue;
            }
            let Some(po) = p.as_object() else {
                return Err(format!("duskrouter.dynamicWeighting.{prof}: must be an object, got {p}"));
            };
            if let Some(o) = po.get("order") {
                if !o.is_null() && !matches!(o.as_str(), Some("cheapest") | Some("order")) {
                    return Err(format!("duskrouter.dynamicWeighting.{prof}.order: must be \"cheapest\" or \"order\", got {o}"));
                }
            }
            if let Some(a) = po.get("switchAway") {
                if !a.is_null() {
                    match a.as_f64() {
                        Some(v) if v.is_finite() && (0.0..=0.9).contains(&v) => {}
                        _ => return Err(format!("duskrouter.dynamicWeighting.{prof}.switchAway: must be a number 0..0.9, got {a}")),
                    }
                }
            }
        }
    }
    Ok(())
}

/// §34 load-balance profile curve for a fresh, non-exhausted connection.
/// - `balanced`: `remaining_tightest * plan_scale`.
/// - `failover`: full `plan_scale` on the chosen account, 0 on every other
///   (`is_chosen`). Exhaustion gates upstream in `go_share_weights`.
/// Unknown strings fall back to `balanced` (legacy `usage-first` /
/// `capacity-first` are normalized to `failover` before reaching here;
/// strict validation lives in `config_store::validate_duskrouter`).
/// Scale sanitization matches core `weight_for`.
/// Balanced-profile provider headroom for one fresh usage entry:
/// BOTH nested windows count (weekly AND monthly via the tightest
/// minimum), and unused allowance that expires soon is preferred
/// (core `balanced_headroom_weight`, capped at 2x tightest so a
/// nearly-spent plan is never over-used; unknown reset = no boost).
fn balanced_headroom(entry: &Value, now_ms: i64) -> Option<f64> {
    autorouter_core_impl::allowance::balanced_headroom_weight(entry, now_ms)
}

pub fn load_balance_factor(profile: &str, remaining_tightest: f64, plan_scale: f64, is_chosen: bool) -> f64 {
    let scale = if plan_scale.is_finite() && plan_scale > 0.0 { plan_scale } else { 1.0 };
    let rem = if remaining_tightest.is_finite() { remaining_tightest.clamp(0.0, 1.0) } else { 0.0 };
    match profile {
        "failover" => {
            if is_chosen {
                scale
            } else {
                0.0
            }
        }
        _ => rem * scale,
    }
}

/// Per-connection configured weights for non-Go siblings (W2 signal):
/// bare `weight` then `weightScale` on each connection config entry.
/// Non-finite/non-positive values sanitize to 1.0 (never 0 — sharing
/// must not be silently disabled); unconfigured connections default to
/// 1.0 (equal split). Go connections are excluded: their weights come
/// from `go_share_weights` untouched.
pub fn sibling_share_weights(config: &Value) -> BTreeMap<String, f64> {
    let clean = |v: Option<f64>| match v {
        Some(w) if w.is_finite() && w > 0.0 => w,
        _ => 1.0,
    };
    let mut out: BTreeMap<String, f64> = BTreeMap::new();
    let Some(conns) = config
        .get("duskrouter")
        .and_then(|d| d.get("connections"))
        .and_then(Value::as_object)
    else {
        return out;
    };
    for (id, entry) in conns {
        if connection_entry_is_go(id, entry) {
            continue;
        }
        let w = entry
            .get("weight")
            .and_then(Value::as_f64)
            .or_else(|| entry.get("weightScale").and_then(Value::as_f64));
        out.insert(id.clone(), clean(w));
    }
    out
}

/// Failover chosen account for a doc: explicit `failoverAccount`
/// (doc-level or `duskrouter.failoverAccount`) when it is one of
/// `go_ids`, else the first Go account in `go_ids` order.
pub fn failing_over_account(doc: &Value, go_ids: Vec<&str>) -> Option<String> {
    let configured = doc
        .get("failoverAccount")
        .or_else(|| doc.get("duskrouter").and_then(|d| d.get("failoverAccount")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(c) = configured {
        if go_ids.iter().any(|id| *id == c) {
            return Some(c.to_string());
        }
    }
    go_ids.first().map(|s| s.to_string())
}

/// Saved `duskrouter.failoverAccount` from a merged config (or doc).
pub fn failover_account_for_doc(doc: &Value) -> Option<String> {
    doc.get("failoverAccount")
        .or_else(|| doc.get("duskrouter").and_then(|d| d.get("failoverAccount")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Per-provider Go share weights for one model from a core allowance doc
/// (`{providers:{id:{plan,planScale}}, usage:{id:entry}}`), via core
/// `tightest_remaining`/`plan_scale_for`/`go_plan_factor`/`weight_for` — never
/// re-derived here. §34: weighted by tightest remaining window (5h, weekly,
/// monthly) × plan scale (per-model `go_plan_factor` for named Go plans when
/// window `remaining` data backs it, else core `planScale`), shaped by
/// `loadBalanceProfile` (`doc.loadBalanceProfile` or `doc.duskrouter.loadBalanceProfile`,
/// default `balanced`). Fresh-exhausted weighs 0; stale (>240 s) omitted.
pub fn go_share_weights(
    doc: &Value,
    model: &str,
    limits: Option<&Value>,
    now_ms: i64,
) -> BTreeMap<String, f64> {
    use autorouter_core_impl::allowance;
    let mut out = BTreeMap::new();
    let Some(usage) = doc.get("usage").and_then(Value::as_object) else {
        return out;
    };
    let profile = load_balance_profile_for_doc(doc);
    // Failover: the chosen account (config `failoverAccount`, else the
    // first Go connection in config order) takes full weight; others 0.
    // When the chosen is exhausted/rejected, roles flip below (first
    // healthy account in usage-doc order wins). Usage maps are sorted,
    // so config order must come from the doc's own connections, never
    // from map iteration (`opencode` sorts before `opencode-go`).
    let chosen = if profile == "failover" {
        let config_go: Vec<String> = go_connection_ids(doc);
        let fallback: Vec<&str> = usage.keys().map(String::as_str).collect();
        let ordered: Vec<&str> = if config_go.is_empty() {
            fallback
        } else {
            config_go.iter().map(String::as_str).collect()
        };
        failing_over_account(doc, ordered)
    } else {
        None
    };
    // The chosen account is usable only when it is present in this
    // doc AND healthy. When the chosen account is absent (one-account
    // docs built per candidate), roles must NOT flip to the present
    // account: absence is not exhaustion.
    let chosen_usable = chosen.as_ref().is_some_and(|c| {
        usage.get(c.as_str()).is_some_and(|e| {
            allowance::is_fresh(e, now_ms)
                && !usage_key_rejected(e)
                && !allowance::is_exhausted(e, now_ms)
        })
    }).then_some(true).unwrap_or(false);
    let holder: Option<String> = if profile == "failover" {
        if chosen_usable {
            chosen.clone()
        } else if chosen.as_ref().is_some_and(|c| usage.contains_key(c.as_str())) {
            // Chosen present but spent/rejected/stale: flip to the first
            // healthy account in doc order.
            usage
                .keys()
                .find(|k| {
                    let e = &usage[k.as_str()];
                    allowance::is_fresh(e, now_ms)
                        && !usage_key_rejected(e)
                        && !allowance::is_exhausted(e, now_ms)
                })
                .cloned()
        } else {
            // Chosen absent from this doc: no holder here (weight 0 for
            // every present account); the full doc names the holder.
            None
        }
    } else {
        None
    };
    for (provider, entry) in usage {
        let prov_entry = doc.get("providers").and_then(|p| p.get(provider));
        let is_go = allowance_provider_is_go(provider, prov_entry);
        if !is_go || !allowance::is_fresh(entry, now_ms) {
            continue; // stale = unknown, never exhausted
        }
        let weight = if usage_key_rejected(entry) || allowance::is_exhausted(entry, now_ms) {
            Some(0.0)
        } else {
            let base_scale = allowance::plan_scale_for(doc, provider);
            // Per-model Go factor applies on window-level `remaining` data (same
            // domain as core `go_headroom`); bare `tightestRemaining`-only entries
            // keep `weight_for` (`tightestRemaining` × planScale) scaling.
            let per_model = match allowance::go_plan(doc, provider) {
                Some(plan) if allowance::go_headroom(entry).is_some() => {
                    allowance::go_plan_factor(&plan, model, limits)
                }
                _ => 1.0,
            };
            // Balanced: tighter nested window limits even when a
            // stamped scalar claims more headroom.
            balanced_headroom(entry, now_ms).map(|t| {
                let is_chosen = profile == "failover"
                    && holder.as_deref() == Some(provider.as_str());
                load_balance_factor(profile, t, base_scale * per_model, is_chosen)
            })
        };
        if let Some(w) = weight.filter(|w| w.is_finite()) {
            out.insert(provider.clone(), w);
        }
    }
    out
}

/// Go usage payload -> `allowance_windows` rows (used/remaining pct,
/// per-window resets) for one connection at `fetched_ms`.
fn go_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|x| x.is_finite()),
        _ => None,
    }
}

fn parse_reset_ms(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            let f = n.as_f64().filter(|x| x.is_finite())?;
            if f == 0.0 {
                return None;
            }
            Some(if f < 1e12 { (f * 1000.0) as i64 } else { f as i64 })
        }
        Value::String(s) => {
            let t = s.trim();
            if let Ok(f) = t.parse::<f64>() {
                if f == 0.0 {
                    return None;
                }
                return Some(if f < 1e12 { (f * 1000.0) as i64 } else { f as i64 });
            }
            chrono::DateTime::parse_from_rfc3339(t)
                .map(|dt| dt.timestamp_millis())
                .ok()
                .or_else(|| {
                    chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S")
                        .map(|dt| dt.and_utc().timestamp_millis())
                        .ok()
                })
        }
        _ => None,
    }
}

/// Provider window label for one usage entry: explicit `label` when the
/// provider gives one, else the legacy maps (`rolling`->`5h`), else the
/// field name verbatim. Never invents or drops a window.
fn go_window_label(field: &str, entry: &serde_json::Map<String, Value>) -> String {
    if let Some(l) = entry.get("label").and_then(Value::as_str).map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return l.to_string();
    }
    match field {
        "rolling" => "5h".to_string(),
        other => other.to_string(),
    }
}

pub fn go_usage_windows(conn: &str, payload: &Value, fetched_ms: i64) -> Vec<AllowanceRow> {
    let usage = payload.get("usage").and_then(Value::as_object);
    let mut out = Vec::new();
    for (field, entry) in usage.iter().flat_map(|u| u.iter()) {
        let Some(entry_obj) = entry.as_object() else { continue };
        let window = go_window_label(field, entry_obj);
        let percent = entry_obj.get("percent").and_then(go_number);
        let remaining = percent.map(|p| ((100.0 - p.clamp(0.0, 100.0)) / 100.0).clamp(0.0, 1.0));
        let reset_ms = entry_obj.get("resetsAt").and_then(parse_reset_ms);
        out.push(AllowanceRow {
            conn: conn.to_string(),
            window,
            used_pct: percent,
            remaining_pct: remaining,
            reset_ms,
            fetched_ms: Some(fetched_ms),
            raw_json: Some(Value::Object(entry_obj.clone()).to_string()),
        });
    }
    out
}

/// OpenCode Zen PAYG allowance row from the authenticated `{data:[...]}`
/// models listing. The listing only reports which paid models exist — it
/// is NOT a balance signal (Zen exposes no balance endpoint here), so
/// `payg_entitled` is never inferred from `paid_model_count`; the manual
/// `funded` flag on the connection is authoritative instead. Errors on a
/// structurally missing `data` array so the caller keeps its last fresh
/// cache row.
pub fn zen_balance_windows(
    conn: &str,
    payload: &Value,
    fetched_ms: i64,
) -> Result<Vec<AllowanceRow>, String> {
    let data = payload
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "zen models payload missing data array".to_string())?;
    let price = |node: &Value, side: &str| -> f64 {
        let raw = node.pointer(&format!("/cost/text/{side}/price"));
        match raw {
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
            Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
            _ => 0.0,
        }
    };
    let mut paid_model_count = 0usize;
    for m in data {
        if price(m, "input") > 0.0 || price(m, "output") > 0.0 {
            paid_model_count += 1;
        }
    }
    // Critical 3: listing paid models does not prove funds.
    let payg_entitled = false;
    let raw = serde_json::json!({
        "payg_entitled": payg_entitled,
        "paid_model_count": paid_model_count,
        "fetched_ms": fetched_ms,
    });
    Ok(vec![AllowanceRow {
        conn: conn.to_string(),
        window: "zen_balance".to_string(),
        used_pct: None,
        remaining_pct: Some(if payg_entitled { 1.0 } else { 0.0 }),
        reset_ms: None,
        fetched_ms: Some(fetched_ms),
        raw_json: Some(raw.to_string()),
    }])
}

/// Claude OAuth usage payload (`GET /api/oauth/usage`) -> allowance
/// rows. `five_hour`/`seven_day` map to `5h`/`weekly`; the per-model
/// weekly sub-limits keep `weekly-sonnet`/`weekly-opus` names — they
/// are real constraints, so they join tightest-remaining like any
/// window. Only object windows carrying a `utilization` number produce
/// a row (arrays/nulls/unknown fields skipped, never invented).
pub fn claude_oauth_usage_windows(conn: &str, payload: &Value, fetched_ms: i64) -> Vec<AllowanceRow> {
    const WINDOWS: [(&str, &str); 4] = [
        ("five_hour", "5h"),
        ("seven_day", "weekly"),
        ("seven_day_sonnet", "weekly-sonnet"),
        ("seven_day_opus", "weekly-opus"),
    ];
    let mut out = Vec::new();
    for (field, window) in WINDOWS {
        let Some(entry_obj) = payload.get(field).and_then(Value::as_object) else {
            continue;
        };
        let Some(used) = entry_obj.get("utilization").and_then(go_number) else {
            continue;
        };
        let remaining = ((100.0 - used.clamp(0.0, 100.0)) / 100.0).clamp(0.0, 1.0);
        let reset_ms = entry_obj.get("resets_at").and_then(parse_reset_ms);
        out.push(AllowanceRow {
            conn: conn.to_string(),
            window: window.to_string(),
            used_pct: Some(used),
            remaining_pct: Some(remaining),
            reset_ms,
            fetched_ms: Some(fetched_ms),
            raw_json: Some(Value::Object(entry_obj.clone()).to_string()),
        });
    }
    out
}

/// OpenRouter key-scoped meter (`GET /api/v1/key`, documented shape
/// `{"data":{label,limit,limit_reset,limit_remaining,usage,...,
/// effective_budget:{limit_usd,spend_usd,remaining_usd,resets_at}}}`):
/// one `credits` allowance row for the per-key cap. `remaining_pct` is
/// `limit_remaining/limit` when the key carries a cap (`None` for an
/// unlimited key — unknown, never a fabricated 0). This is key-scoped
/// spend, NOT the account balance (`/credits` needs a management key).
pub fn openrouter_key_windows(conn: &str, payload: &Value, fetched_ms: i64) -> Vec<AllowanceRow> {
    let Some(data) = payload.get("data").and_then(Value::as_object) else {
        return Vec::new();
    };
    let limit = data.get("limit").and_then(go_number);
    let limit_remaining = data.get("limit_remaining").and_then(go_number);
    let remaining_pct = match (limit, limit_remaining) {
        (Some(l), Some(r)) if l > 0.0 && r.is_finite() => Some((r / l).clamp(0.0, 1.0)),
        _ => None,
    };
    let reset_ms = data
        .get("effective_budget")
        .and_then(|b| b.get("resets_at"))
        .and_then(parse_reset_ms);
    let mut raw = data.clone();
    raw.remove("budgets");
    raw.remove("effective_budget");
    vec![AllowanceRow {
        conn: conn.to_string(),
        window: "credits".to_string(),
        used_pct: None,
        remaining_pct,
        reset_ms,
        fetched_ms: Some(fetched_ms),
        raw_json: Some(Value::Object(raw).to_string()),
    }]
}

/// OpenRouter account credits (`GET /api/v1/credits`, documented shape
/// `{"data":{total_credits,total_usage}}`): remaining account balance
/// is `total_credits - total_usage`. Requires a management key (403 for
/// standard inference keys), so callers must treat a 403 as "no meter",
/// never as exhaustion. The `remaining_usd` figure is stamped into the
/// row's raw JSON by `CatalogService::openrouter_balance`.
pub fn openrouter_credits_windows(conn: &str, payload: &Value, fetched_ms: i64) -> Vec<AllowanceRow> {
    let Some(data) = payload.get("data").and_then(Value::as_object) else {
        return Vec::new();
    };
    let (Some(total), Some(used)) = (
        data.get("total_credits").and_then(go_number),
        data.get("total_usage").and_then(go_number),
    ) else {
        return Vec::new();
    };
    let remaining_pct = if total > 0.0 {
        Some(((total - used) / total).clamp(0.0, 1.0))
    } else {
        None
    };
    let mut raw = data.clone();
    raw.insert(
        "remaining_usd".to_string(),
        serde_json::json!(total - used),
    );
    vec![AllowanceRow {
        conn: conn.to_string(),
        window: "credits".to_string(),
        used_pct: None,
        remaining_pct,
        reset_ms: None,
        fetched_ms: Some(fetched_ms),
        raw_json: Some(Value::Object(raw).to_string()),
    }]
}

/// ElevenLabs `GET /v1/user/subscription` -> one `credits` allowance
/// window (`remaining_pct` is a 0..=1 fraction, same scale as the other
/// meter windows). An unknown/zero `character_limit` yields no row.
pub fn elevenlabs_subscription_windows(
    conn: &str,
    payload: &Value,
    fetched_ms: i64,
) -> Vec<AllowanceRow> {
    let (Some(used), Some(limit)) = (
        payload.get("character_count").and_then(go_number),
        payload.get("character_limit").and_then(go_number),
    ) else {
        return Vec::new();
    };
    if !used.is_finite() || !limit.is_finite() || limit <= 0.0 {
        return Vec::new();
    }
    let remaining_pct = ((limit - used) / limit).clamp(0.0, 1.0);
    let resets_ms = payload
        .get("next_character_count_reset_unix")
        .and_then(go_number)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v * 1000.0) as i64);
    let fee_usd = payload
        .get("next_invoice")
        .and_then(|v| v.get("amount_due_cents"))
        .and_then(go_number)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v / 100.0);
    let mut raw = serde_json::json!({"character_limit": limit, "character_count": used});
    if let Some(tier) = payload.get("tier").and_then(Value::as_str) {
        raw["tier"] = serde_json::json!(tier);
    }
    if let Some(f) = fee_usd {
        raw["fee_usd"] = serde_json::json!(f);
    }
    if let Some(ms) = resets_ms {
        raw["resets_ms"] = serde_json::json!(ms);
    }
    vec![AllowanceRow {
        conn: conn.to_string(),
        window: "credits".to_string(),
        used_pct: None,
        remaining_pct: Some(remaining_pct),
        reset_ms: resets_ms,
        fetched_ms: Some(fetched_ms),
        raw_json: serde_json::to_string(&raw).ok(),
    }]
}

/// Allowance entry (core shape) from a Go usage payload, via core
/// `parse_go_usage` (the meter parser; decisions §20).
pub fn allowance_entry_from_go_usage(payload: &Value, fetched_ms: i64) -> Value {
    // Derived from `go_usage_windows` (not core `parse_go_usage`) so every
    // provider window keeps its provider label — core maps only the legacy
    // 5h/weekly/monthly set and would silently drop renamed windows.
    let rows = go_usage_windows("", payload, fetched_ms);
    let mut remaining = serde_json::Map::new();
    let mut windows = serde_json::Map::new();
    let mut tightest: Option<(f64, String, Option<i64>)> = None;
    for r in &rows {
        let mut wobj = serde_json::Map::new();
        if let Some(ms) = r.reset_ms {
            if let Some(dt) = chrono::DateTime::from_timestamp_millis(ms) {
                wobj.insert("resetsAt".to_string(), serde_json::json!(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()));
                wobj.insert("resetsAtMs".to_string(), serde_json::json!(ms));
            }
        }
        match r.remaining_pct {
            // I2: percent-less window kept with explicit unknown status.
            None => {
                wobj.insert("remaining".to_string(), Value::Null);
                wobj.insert("status".to_string(), serde_json::json!("unknown"));
                windows.insert(r.window.clone(), Value::Object(wobj));
            }
            Some(f0) => {
                let f = f0.clamp(0.0, 1.0);
                remaining.insert(r.window.clone(), serde_json::json!(f));
                wobj.insert("remaining".to_string(), serde_json::json!(f));
                windows.insert(r.window.clone(), Value::Object(wobj));
                if tightest.as_ref().is_none_or(|(t, _, _)| f < *t) {
                    tightest = Some((f, r.window.clone(), r.reset_ms));
                }
            }
        }
    }
    let mut entry = serde_json::json!({
        "fetchedAt": fetched_ms,
        "remaining": Value::Object(remaining),
        "windows": Value::Object(windows),
    });
    if let Some((t, win, reset_ms)) = tightest {
        entry["tightestRemaining"] = serde_json::json!(t);
        entry["tightestWindow"] = serde_json::json!(win);
        entry["status"] = serde_json::json!(if t <= 0.0 { "exhausted" } else { "ok" });
        if let Some(ms) = reset_ms {
            if let Some(dt) = chrono::DateTime::from_timestamp_millis(ms) {
                entry["resetsAt"] = serde_json::json!(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string());
            }
        }
    }
    entry
}

/// Cause classification for Task 21 connection-test hints (spec §5.2):
/// `MissingSessionID` / `EntitlementError` substrings win over status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestHint {
    pub cause: &'static str,
    pub hint: String,
}

pub fn classify_connection_error(status: u16, body: &str) -> TestHint {
    classify_connection_error_for_kind(status, body, None)
}

/// Kind-aware classification: Claude setup-token wording only for Claude
/// kinds; every other kind is told its own key was rejected, by name.
/// Go/Zen session/entitlement substring causes stay Go/Zen-only too.
pub fn classify_connection_error_for_kind(
    status: u16,
    body: &str,
    kind: Option<ConnectionKind>,
) -> TestHint {
    let explicit = kind.is_some();
    let kind = kind.unwrap_or(ConnectionKind::OpenAiCompat);
    let name = kind.display_name();
    // No-kind callers (walk classification) infer Go/Zen from the
    // Go-specific substrings themselves; an explicit non-Go kind never does.
    let is_go_zen = !explicit || matches!(kind, ConnectionKind::OpenCodeGo | ConnectionKind::OpenCodeZen);
    let is_claude = kind.is_claude_kind();
    // Substring causes win over status generic mapping (spec §5.2 test
    // hints): a 403 MissingSessionID is a relay problem, not generic auth.
    if is_go_zen && body.contains("MissingSessionID") {
        return TestHint {
            cause: "missing_session_id",
            hint: format!("{name} needs a stable x-opencode-session header (DuskRouter derives one per conversation from the inbound session); check the {name} connection/key."),
        };
    }
    if is_go_zen && body.contains("EntitlementError") {
        return TestHint {
            cause: "entitlement_error",
            hint: format!("Wrong key type for this {name} plan (usage-only or another plan's key): re-copy the full paid {name} account key without surrounding quotes or spaces."),
        };
    }
    match status {
        200..=299 => TestHint { cause: "ok", hint: "Connection test succeeded.".to_string() },
        400 => TestHint {
            cause: "bad_request",
            hint: "Upstream rejected the test request; see the redacted upstream message.".to_string(),
        },
        401 => TestHint {
            cause: "unauthorized",
            hint: if is_claude {
                "Claude subscription token rejected or expired — run `claude setup-token` where a browser is available, then paste the new token here.".to_string()
            } else {
                if matches!(kind, ConnectionKind::OpenAiCompat | ConnectionKind::Custom) {
                    "The API key was rejected (401): check that it is the right key type and has no spaces or quotes.".to_string()
                } else {
                    format!("Your {name} key was rejected (401): check that it belongs to {name}, is the right key type, and has no spaces or quotes.")
                }
            },
        },
        403 => TestHint {
            cause: "forbidden",
            hint: if is_claude {
                "Claude subscription token was refused (403): check it belongs to this Claude plan and re-copy it without surrounding quotes or spaces.".to_string()
            } else {
                if matches!(kind, ConnectionKind::OpenAiCompat | ConnectionKind::Custom) {
                    "The API key was refused (403): confirm it is an API key (not usage-only) and has no spaces or quotes.".to_string()
                } else {
                    format!("Your {name} key was refused (403): confirm it belongs to {name} and this plan, and is an API key (not usage-only).")
                }
            },
        },
        429 => TestHint {
            cause: "rate_limited",
            hint: "Provider rate/usage limit: honor the provider-stated reset (see the meter), then retry.".to_string(),
        },
        0 => TestHint {
            cause: "connect",
            hint: "Could not connect: check the base URL is reachable from the container (LAN/public), then retry.".to_string(),
        },
        _ => TestHint {
            cause: "upstream_error",
            hint: "Upstream error; see the redacted upstream message. Retry once, then check provider status.".to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{clamp_chars, SessionContext};
    use axum::http::HeaderMap;
    use serde_json::json;

    fn ctx_from(pairs: &[(&str, &str)]) -> SessionContext {
        let mut headers = HeaderMap::new();
        for (k, v) in pairs {
            let name = axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap();
            headers.insert(name, v.parse().unwrap());
        }
        SessionContext::from_headers(&headers, "auto".into(), crate::pipeline::RouterCfg::default())
    }

    #[test]
    fn balanced_weight_uses_tighter_nested_window_not_stamped_scalar() {
        // Balanced profile: for nested-window plans (OpenCode Go
        // 5h/weekly/monthly; Claude weekly) the tighter window
        // limits, even when a stale `tightestRemaining` scalar
        // claims more headroom. Windows carry resetsAtMs so
        // soon-expiring allowance can be favoured.
        let now = 1_700_000_000_000i64;
        let doc = json!({
            "providers": {
                "opencode-go": {"type": "opencode-go"},
                "claude-max": {"type": "claude-token"}
            },
            "usage": {
                "opencode-go": {
                    "fetchedAt": now,
                    "tightestRemaining": 0.9,
                    "remaining": {"5h": 0.9, "weekly": 0.9, "monthly": 0.2}
                },
                "claude-max": {
                    "fetchedAt": now,
                    "tightestRemaining": 0.9,
                    "remaining": {"weekly": 0.3}
                }
            }
        });
        let w = go_share_weights(&doc, "m0", None, now);
        // Go: monthly 0.2 is the tighter nested window and must
        // limit (never the stamped 0.9 scalar).
        assert!(
            w.get("opencode-go").copied().is_some_and(|v| (v - 0.2).abs() < 1e-9),
            "nested-window tighter must limit: {w:?}"
        );
        // Claude-kind providers are weighted by attach_share_fields
        // (ref_weight_for fallback + tightest), not this Go-only
        // seam; here the Go provider must be the only Go entry and
        // Claude must NOT appear (never invented Go weight).
        assert!(
            !w.contains_key("claude-max"),
            "non-Go provider must not enter go_share_weights: {w:?}"
        );
    }

    #[test]
    fn headers_cache_key_and_generic_no_identity() {
        // Affinity (parent ?? fork ?? session) seeds derivation internally.
        let ctx = ctx_from(&[
            ("x-opencode-session", "aff-parent-1"),
            ("x-opencode-session-id", "ses_child-1"),
            ("x-opencode-parent-session-id", "ses_parent-1"),
            ("user-agent", "opencode/latest/2.6.6/openchamber"),
        ]);
        let empty_body = json!({});
        let derived = go_session_header(&ctx, &empty_body);
        assert!(!derived.is_empty() && derived != "aff-parent-1" && derived != "ses_child-1", "Go session is opaque-derived, never the raw id: {derived}");
        assert_eq!(go_session_header(&ctx_from(&[("x-opencode-session-id", "ses_child-1")]), &empty_body), derived, "same session seeds same derived value");
        assert!(!go_session_header(&SessionContext::default(), &empty_body).is_empty(), "no-identity Go gets stable fallback, never empty");
        // OpenCode kinds: de-identified — derived session + neutral UA
        // only (security decision superseding §29A verbatim relay).
        let go = headers_for_connection(&ConnectionKind::OpenCodeGo, &ctx, &empty_body);
        assert!(go.iter().any(|(n, v)| n == "x-opencode-session" && v == &derived));
        assert!(go.iter().any(|(n, v)| n == "user-agent" && v == "duskrouter/1.0"));
        assert!(!go.iter().any(|(_, v)| v.contains("opencode/")));
        // Zen free-tier relevance: same de-identified rule.
        assert_eq!(headers_for_connection(&ConnectionKind::OpenCodeZen, &ctx, &empty_body), go);
        // prompt_cache_key: verbatim pass-through, else affinity inject ≤64.
        assert_eq!(prompt_cache_key_for(Some("client-key"), &ctx).as_deref(), Some("client-key"));
        assert_eq!(prompt_cache_key_for(None, &ctx).as_deref(), Some("aff-parent-1"));
        assert_eq!(prompt_cache_key_for(Some(""), &ctx).as_deref(), Some("aff-parent-1"));
        let long = "x".repeat(100);
        let ctx_long = ctx_from(&[("x-session-affinity", &long)]);
        assert_eq!(prompt_cache_key_for(None, &ctx_long).unwrap().chars().count(), 64);
        // Per-conversation derivation seeded by session id when no affinity.
        let bare = ctx_from(&[("x-opencode-session-id", "ses_only")]);
        let bare_derived = go_session_header(&bare, &empty_body);
        assert!(!bare_derived.is_empty() && bare_derived != "ses_only");
        // No identity -> stable fallback (Go rejects empty).
        let none = SessionContext::default();
        assert!(!go_session_header(&none, &empty_body).is_empty());
        // Generic custom endpoint: only our own UA, and NO OpenCode
        // identity headers leak.
        let cu = headers_for_connection(&ConnectionKind::Custom, &ctx, &empty_body);
        assert!(!cu.iter().any(|(n, _)| n == "user-agent"), "generic kinds must send no explicit UA: {cu:?}");
        assert!(!cu.iter().any(|(n, _)| n.starts_with("x-opencode")), "identity stripped: {cu:?}");
        // Anthropic path (§32): no relayed harness identity at all; only the
        // sidecar claude-cli UA/session identity.
        let an = headers_for_connection(&ConnectionKind::Anthropic, &ctx, &empty_body);
        assert!(!an.iter().any(|(n, _)| n.starts_with("x-opencode") || n == "x-session-affinity"));
        assert!(!an.iter().any(|(_, v)| v.contains("opencode/")), "inbound UA stripped: {an:?}");
        assert!(
            an.iter().any(|(n, v)| n.eq_ignore_ascii_case("user-agent") && v.starts_with("claude-cli/")),
            "Anthropic sends claude-cli UA: {an:?}"
        );
        let _ = clamp_chars("abc", 2);
    }

    #[test]
    fn zdr_header_for_and_force_flags() {
        // Command Code only; forced off -> None; every other kind None.
        assert_eq!(zdr_header_for(&ConnectionKind::CommandCode, true), Some(("x-cmd-zdr", "1")));
        assert_eq!(zdr_header_for(&ConnectionKind::CommandCode, false), None);
        for k in [
            ConnectionKind::OpenCodeGo,
            ConnectionKind::OpenRouter,
            ConnectionKind::OpenAi,
            ConnectionKind::Anthropic,
            ConnectionKind::ClaudeToken,
        ] {
            assert_eq!(zdr_header_for(&k, true), None, "{k:?} must send no ZDR header");
        }
        // Global flag: default true (absent), false only on explicit false,
        // non-bool falls back to default true.
        assert!(force_zdr_enabled(&json!({})));
        assert!(force_zdr_enabled(&json!({"duskrouter": {}})));
        assert!(force_zdr_enabled(&json!({"duskrouter": {"forceZdr": true}})));
        assert!(!force_zdr_enabled(&json!({"duskrouter": {"forceZdr": false}})));
        assert!(force_zdr_enabled(&json!({"duskrouter": {"forceZdr": "yes"}})), "non-bool -> default true");
        // Per-connection override wins over global when present (bool), else global.
        assert!(!connection_force_zdr(&json!({"forceZdr": false}), true));
        assert!(connection_force_zdr(&json!({"forceZdr": true}), false));
        assert!(connection_force_zdr(&json!({}), true));
        assert!(!connection_force_zdr(&json!({}), false));
        assert!(connection_force_zdr(&json!({"forceZdr": "no"}), true), "non-bool override -> global");
    }

    #[test]
    fn command_code_headers_carry_derived_session_and_ua() {
        let ctx = ctx_from(&[
            ("x-opencode-session", "aff-parent-1"),
            ("x-opencode-session-id", "ses_child-1"),
            ("user-agent", "opencode/latest/2.6.6/openchamber"),
        ]);
        let body = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]});
        let out = headers_for_connection(&ConnectionKind::CommandCode, &ctx, &body);
        let sid = out
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("CommandCode-Session-Id"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        assert!(!sid.is_empty(), "session header present with seed: {out:?}");
        assert_eq!(sid.len(), 32, "32-hex derived id: {sid}");
        assert!(sid.bytes().all(|b| b.is_ascii_hexdigit()), "hex derived: {sid}");
        assert_ne!(sid, "ses_child-1", "raw caller id must never relay");
        assert_ne!(sid, "aff-parent-1", "raw affinity must never relay");
        assert!(!out.iter().any(|(n, _)| n.eq_ignore_ascii_case("x-session-id")), "no raw x-session-id relay: {out:?}");
        assert!(!out.iter().any(|(n, v)| n.eq_ignore_ascii_case("user-agent") && v.to_ascii_lowercase().contains("duskrouter")), "CommandCode must send no DuskRouter UA: {out:?}");
        // Stable per conversation.
        let out2 = headers_for_connection(&ConnectionKind::CommandCode, &ctx, &body);
        assert_eq!(out2, out, "derived stable per conversation");
        // No seed -> still a derived value (same fallback as Go).
        let bare = headers_for_connection(&ConnectionKind::CommandCode, &SessionContext::default(), &body);
        assert!(bare.iter().any(|(n, v)| n.eq_ignore_ascii_case("CommandCode-Session-Id") && !v.is_empty()), "fallback derived session: {bare:?}");
    }

    #[test]
    fn opencode_kinds_relay_session_headers_others_ua_only() {
        let empty_body = json!({});
        let ctx = ctx_from(&[
            ("x-opencode-session", "aff-parent-1"),
            ("x-opencode-session-id", "ses_child-1"),
        ]);
        // Security decision: Go/Zen send only a derived x-opencode-session
        // (header name required by Go) + neutral UA — raw ids never relayed.
        for kind in [ConnectionKind::OpenCodeGo, ConnectionKind::OpenCodeZen] {
            let out = headers_for_connection(&kind, &ctx, &empty_body);
            let s = out.iter().find(|(n, _)| n == "x-opencode-session").map(|(_, v)| v.as_str()).unwrap_or("");
            assert!(!s.is_empty() && s != "aff-parent-1" && s != "ses_child-1", "derived session: {out:?}");
            assert!(!out.iter().any(|(n, _)| n == "x-opencode-session-id"), "raw session-id never relayed: {out:?}");
        }
        // Session-id-only client -> derived x-opencode-session fallback.
        let bare = ctx_from(&[("x-opencode-session-id", "ses_only")]);
        let bare_out = headers_for_connection(&ConnectionKind::OpenCodeGo, &bare, &empty_body);
        let bs = bare_out.iter().find(|(n, _)| n == "x-opencode-session").map(|(_, v)| v.as_str()).unwrap_or("");
        assert!(!bs.is_empty() && bs != "ses_only", "go derived fallback: {bare_out:?}");
        // No-UA client: Go/Zen must still send a UA (Cloudflare edge 403s
        // header-less requests from container egress); caller UA is
        // never relayed — neutral `duskrouter/1.0` always sent.
        assert!(bare_out.iter().any(|(n, v)| n.eq_ignore_ascii_case("user-agent") && v == "duskrouter/1.0"), "bare must get default UA: {bare_out:?}");
        let zen_bare = headers_for_connection(&ConnectionKind::OpenCodeZen, &bare, &empty_body);
        assert!(zen_bare.iter().any(|(n, v)| n.eq_ignore_ascii_case("user-agent") && v == "duskrouter/1.0"), "bare Zen must get default UA: {zen_bare:?}");
        // §32: openai-compat gets no explicit UA — identity headers are
        // never copied to random providers; Anthropic gets the sidecar
        // claude-cli identity instead.
        assert_eq!(
            headers_for_connection(&ConnectionKind::OpenAiCompat, &ctx, &empty_body),
            Vec::<(String, String)>::new(),
            "openai-compat must get own/default UA only"
        );
        let an = headers_for_connection(&ConnectionKind::Anthropic, &ctx, &empty_body);
        assert!(
            an.iter().any(|(n, v)| n.eq_ignore_ascii_case("user-agent") && v.starts_with("claude-cli/")),
            "Anthropic gets claude-cli UA: {an:?}"
        );
    }

    #[test]
    fn go_zen_and_claude_token_never_announce_opencode() {
        let empty_body = json!({});
        let ctx = ctx_from(&[
            ("x-opencode-session", "aff-parent-1"),
            ("x-opencode-session-id", "ses_child-1"),
            ("x-opencode-parent-session-id", "ses_parent-1"),
            ("x-opencode-project", "proj-1"),
            ("x-opencode-client", "opencode"),
            ("x-session-affinity", "aff-parent-1"),
            ("user-agent", "opencode/latest/2.6.6/openchamber"),
        ]);
        for kind in [ConnectionKind::OpenCodeGo, ConnectionKind::OpenCodeZen] {
            let out = headers_for_connection(&kind, &ctx, &empty_body);
            assert!(
                !out.iter().any(|(_, v)| v.to_ascii_lowercase().contains("opencode")),
                "{kind:?} leaks opencode in a value: {out:?}"
            );
            for name in [
                "x-opencode-project",
                "x-opencode-client",
                "x-opencode-parent-session-id",
                "x-opencode-session-id",
                "x-session-affinity",
            ] {
                assert!(
                    !out.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)),
                    "{kind:?} must not carry {name}: {out:?}"
                );
            }
            let session = out
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case("x-opencode-session"))
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            assert!(!session.is_empty(), "{kind:?} must keep x-opencode-session: {out:?}");
            assert_ne!(session, "aff-parent-1");
            assert_ne!(session, "ses_child-1");
            assert_eq!(
                out.iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case("user-agent"))
                    .map(|(_, v)| v.as_str()),
                Some("duskrouter/1.0")
            );
        }
        let claude = headers_for_connection(&ConnectionKind::ClaudeToken, &ctx, &empty_body);
        let sid = claude
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("x-claude-code-session-id"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        assert!(!sid.is_empty(), "claude-token keeps a session id: {claude:?}");
        assert_ne!(sid, "ses_child-1");
        assert_ne!(sid, "aff-parent-1");
        assert!(
            !claude.iter().any(|(_, v)| v.to_ascii_lowercase().contains("opencode")),
            "claude-token leaks opencode: {claude:?}"
        );
    }

    #[test]
    fn anthropic_and_claude_token_relay_claude_cli_identity_and_redact_ses() {
        let ctx = ctx_from(&[
            ("x-opencode-session-id", "ses_openctest"),
            ("x-opencode-parent-session-id", "ses_parent_raw"),
            ("user-agent", "opencode/latest/2.6.6/openchamber"),
        ]);
        let body = json!({"model": "claude-x", "messages": [{"role": "user", "content": "hi"}]});
        for kind in [ConnectionKind::Anthropic, ConnectionKind::ClaudeToken] {
            let out = headers_for_claude_identity(
                &kind,
                &ctx,
                &body,
                "claude-cli/9.8.7 (external, sdk-cli)",
            );
            let get = |name: &str| {
                out.iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.as_str())
                    .unwrap_or("")
            };
            assert_eq!(
                get("user-agent"),
                "claude-cli/9.8.7 (external, sdk-cli)",
                "{kind:?} relays sidecar claude-cli UA: {out:?}"
            );
            assert_eq!(get("x-app"), "cli", "{kind:?} x-app: {out:?}");
            let sid = get("x-claude-code-session-id");
            assert_eq!(sid.len(), 32, "{kind:?} derived session id: {out:?}");
            assert!(sid.bytes().all(|b| b.is_ascii_hexdigit()), "{sid}");
            assert_ne!(sid, "ses_openctest", "raw caller id must never relay");
            let parent = get("x-claude-code-parent-agent-id");
            assert_eq!(parent.len(), 32, "{kind:?} derived parent id: {out:?}");
            assert_ne!(parent, "ses_parent_raw", "raw parent id must never relay");
            assert!(!out.iter().any(|(_, v)| v.to_ascii_lowercase().contains("duskrouter")));
            assert!(!out.iter().any(|(_, v)| v.contains("opencode")));
        }
        // Live helper sources the UA from the sidecar identity (claude-cli, not duskrouter).
        let live = headers_for_connection(&ConnectionKind::Anthropic, &ctx, &body);
        let ua = live
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("user-agent"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        assert!(ua.starts_with("claude-cli/"), "Anthropic UA comes from sidecar: {ua:?} {live:?}");
        assert!(!ua.to_ascii_lowercase().contains("duskrouter"));
        assert!(live.iter().any(|(n, _)| n.eq_ignore_ascii_case("x-claude-code-session-id")));
        // Raw ses_* tokens are redacted to [session-id] in the body.
        let mut body2 = json!({
            "system": "Caller ses_openctest started this.",
            "messages": [{"role": "user", "content": "continue ses_openctest"}],
        });
        redact_body_session_ids(&mut body2);
        let text = body2.to_string();
        assert!(!text.contains("ses_openctest"), "raw ses_* gone: {text}");
        assert!(text.contains("[session-id]"), "redacted marker present: {text}");
        assert_eq!(
            redact_session_ids("prefix ses_openctest suffix"),
            "prefix [session-id] suffix"
        );
        // ACP clientInfo no longer announces duskrouter.
        let info = crate::acp_client::client::initialize_params();
        assert_eq!(
            info.pointer("/clientInfo/name").and_then(Value::as_str),
            Some("claude-cli")
        );
        assert_ne!(
            info.pointer("/clientInfo/name").and_then(Value::as_str),
            Some("duskrouter")
        );
    }

    #[test]
    fn derived_session_stable_across_turns_differs_between_conversations() {
        let mut ctx = SessionContext::default();
        ctx.router_key = "auto".to_string();
        let turn1 = json!({"messages": [
            {"role": "system", "content": "sys-prompt"},
            {"role": "user", "content": "first ask"},
        ]});
        // Same first messages, later turn appended: id unchanged.
        let turn2 = json!({"messages": [
            {"role": "system", "content": "sys-prompt"},
            {"role": "user", "content": "first ask"},
            {"role": "assistant", "content": "answer"},
            {"role": "user", "content": "second ask"},
        ]});
        let id1 = derived_session_id(&ctx, &turn1);
        let id2 = derived_session_id(&ctx, &turn2);
        assert_eq!(id1, id2, "stable across turns");
        // Different first user message -> different id.
        let other = json!({"messages": [
            {"role": "system", "content": "sys-prompt"},
            {"role": "user", "content": "another conversation"},
        ]});
        assert_ne!(id1, derived_session_id(&ctx, &other), "differs between conversations");
        assert!(id1.chars().count() == 32 && id1.chars().all(|c| c.is_ascii_hexdigit()), "hex id, no message text: {id1}");
        // Different router key -> different id (same messages).
        ctx.router_key = "other-key".to_string();
        assert_ne!(id1, derived_session_id(&ctx, &turn1), "differs by router key");
        // Responses-shape body: first input user message derives.
        ctx.router_key = "auto".to_string();
        let resp = json!({"input": [
            {"role": "user", "content": "first ask"},
        ]});
        assert_ne!(derived_session_id(&ctx, &resp), id1, "responses shape hashes its own first user");
    }

    #[test]
    fn free_model_relays_inbound_identity_verbatim_go_stays_derived() {
        let ctx = ctx_from(&[
            ("x-opencode-session", "aff-parent-1"),
            ("x-opencode-session-id", "ses_child-1"),
            ("x-opencode-project", "proj-1"),
            ("x-opencode-client", "opencode"),
            ("user-agent", "opencode/latest/2.6.6/openchamber"),
        ]);
        // Free models are gated on genuine harness+session identity:
        // relay ctx.relay_headers, but a raw ses_ value NEVER leaves
        // verbatim — with no alias store attached it is dropped.
        for kind in [ConnectionKind::OpenCodeGo, ConnectionKind::OpenCodeZen] {
            for model in ["muse-ember-1.1-free", "opencode/foo-Free"] {
                let body = json!({"model": model, "messages": []});
                let out = headers_for_connection(&kind, &ctx, &body);
                assert!(out.iter().all(|(_, v)| !crate::session_alias::is_session_token(v)), "{kind:?} free {model} raw ses_ id leaked: {out:?}");
                assert!(!out.iter().any(|(n, _)| n == "x-opencode-session-id"), "{kind:?} free {model} raw session header dropped: {out:?}");
                assert!(out.iter().any(|(n, v)| n == "x-opencode-client" && v == "opencode"));
                assert!(out.iter().any(|(n, v)| n == "x-opencode-project" && v == "proj-1"));
                assert!(out.iter().any(|(n, v)| n == "user-agent" && v == "opencode/latest/2.6.6/openchamber"));
            }
            // Non-free Go model: derived opaque session + duskrouter UA.
            let body = json!({"model": "glm-5.2", "messages": []});
            let out = headers_for_connection(&kind, &ctx, &body);
            assert_eq!(out.len(), 2, "{kind:?} non-free: {out:?}");
            assert_eq!(out[0].0, "x-opencode-session");
            assert_ne!(out[0].1, "ses_child-1");
            assert_ne!(out[0].1, "aff-parent-1");
            assert_eq!(out[1], ("user-agent".to_string(), "duskrouter/1.0".to_string()));
            assert!(!out.iter().any(|(n, _)| n == "x-opencode-session-id"));
        }
    }

    #[test]
    fn free_model_relays_aliased_identity_with_verbatim_fingerprint() {
        // With an alias store attached, the free relay keeps the earnest
        // fingerprint (UA/project/client) but every session-bearing value
        // becomes this session's (or its parent's) alias — never the raw id.
        // (Ids are built at runtime; literal `ses_*` text in this file is
        // redacted by tooling and would collapse session == parent.)
        let session_id = format!("ses_{}", "0123456789abcdef");
        let parent_id = format!("ses_{}", "fedcba9876543210");
        let store = crate::session_alias::SessionAliasStore::with_salt("test-salt");
        let ctx = ctx_from(&[
            ("x-opencode-session-id", &session_id),
            ("x-opencode-parent-session-id", &parent_id),
            ("x-opencode-session", &session_id),
            ("x-opencode-project", "proj-1"),
            ("x-opencode-client", "opencode"),
            ("user-agent", "opencode/latest/2.6.6/openchamber"),
        ])
        .with_aliases(&store);
        let session_alias = store.alias_for(&session_id);
        let parent_alias = store.alias_for(&parent_id);
        assert_ne!(session_alias, parent_alias);
        for kind in [ConnectionKind::OpenCodeGo, ConnectionKind::OpenCodeZen] {
            for model in ["muse-ember-1.1-free", "opencode/foo-Free"] {
                let body = json!({"model": model, "messages": []});
                let out = headers_for_connection(&kind, &ctx, &body);
                assert!(
                    out.iter().any(|(n, v)| n == "x-opencode-session-id" && v == &session_alias),
                    "{kind:?} free {model}: session id aliased: {out:?}"
                );
                assert!(
                    out.iter().any(|(n, v)| n == "x-opencode-session" && v == &session_alias),
                    "{kind:?} free {model}: x-opencode-session aliased: {out:?}"
                );
                assert!(
                    out.iter().any(|(n, v)| n == "x-opencode-parent-session-id" && v == &parent_alias),
                    "{kind:?} free {model}: parent aliased to its own alias: {out:?}"
                );
                // Earnest fingerprint stays verbatim.
                assert!(out.iter().any(|(n, v)| n == "x-opencode-client" && v == "opencode"));
                assert!(out.iter().any(|(n, v)| n == "x-opencode-project" && v == "proj-1"));
                assert!(out.iter().any(|(n, v)| n == "user-agent" && v == "opencode/latest/2.6.6/openchamber"));
                // No raw harness id anywhere on the wire.
                assert!(
                    out.iter().all(|(_, v)| !crate::session_alias::is_session_token(v)
                        || v == &session_alias || v == &parent_alias),
                    "{kind:?} free {model}: only aliases leave: {out:?}"
                );
            }
            // prompt_cache_key prefers the alias, never the raw id.
            assert_eq!(
                prompt_cache_key_for(None, &ctx).as_deref(),
                Some(session_alias.as_str()),
                "fresh cache keys are reserved to this conversation's alias"
            );
            // Non-free Go model: x-opencode-session carries the same alias.
            let body = json!({"model": "glm-5.2", "messages": []});
            let out = headers_for_connection(&kind, &ctx, &body);
            assert_eq!(out[0].0, "x-opencode-session");
            assert_eq!(out[0].1, session_alias, "{kind:?} non-free session is aliased: {out:?}");
            assert_eq!(out[1], ("user-agent".to_string(), "duskrouter/1.0".to_string()));
        }
        // Claude-bound kinds use the UUID-shaped alias.
        for kind in [ConnectionKind::Anthropic, ConnectionKind::ClaudeToken] {
            let out = headers_for_connection(&kind, &ctx, &json!({"model": "m"}));
            let sid = out
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case("x-claude-code-session-id"))
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            assert_eq!(
                sid,
                store.claude_alias_for(&session_id),
                "{kind:?} claude session aliased: {out:?}"
            );
            assert_eq!(sid.len(), 36);
            let parent = out
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case("x-claude-code-parent-agent-id"))
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            assert_eq!(
                parent,
                store.claude_alias_for(&parent_id),
                "{kind:?} claude parent aliased: {out:?}"
            );
        }
    }

    #[test]
    fn free_relay_affinity_only_client_never_leaks_raw_ses() {
        let affinity_raw = format!("ses_{}", "affinityonly1234");
        let store = crate::session_alias::SessionAliasStore::with_salt("test-salt");
        let ctx = ctx_from(&[
            ("x-opencode-session", &affinity_raw),
            ("user-agent", "opencode/latest/2.6.6/openchamber"),
        ])
        .with_aliases(&store);
        let body = json!({"model": "muse-ember-1.1-free", "messages": []});
        let out = headers_for_connection(&ConnectionKind::OpenCodeGo, &ctx, &body);
        assert!(
            out.iter().any(|(n, v)| n == "x-opencode-session" && v == &store.alias_for(&affinity_raw)),
            "affinity-only session aliased via session slot: {out:?}"
        );
        assert!(
            out.iter().all(|(_, v)| v != &affinity_raw),
            "no raw affinity ses_ on wire: {out:?}"
        );
    }

    #[test]
    fn free_relay_agent_id_header_is_aliased() {
        let session_raw = format!("ses_{}", "agentchild123456");
        let agent_raw = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let store = crate::session_alias::SessionAliasStore::with_salt("test-salt");
        let ctx = ctx_from(&[
            ("x-opencode-session-id", &session_raw),
            ("x-opencode-session", &session_raw),
            ("x-claude-code-agent-id", agent_raw),
            ("user-agent", "opencode/latest/2.6.6/openchamber"),
        ])
        .with_aliases(&store);
        let body = json!({"model": "muse-ember-1.1-free", "messages": []});
        let out = headers_for_connection(&ConnectionKind::OpenCodeZen, &ctx, &body);
        assert!(
            out.iter().any(|(n, v)| n == "x-claude-code-agent-id" && v == &store.claude_alias_for(agent_raw)),
            "agent id aliased (claude shape): {out:?}"
        );
        assert!(
            out.iter().all(|(_, v)| v != agent_raw),
            "raw agent id never on wire: {out:?}"
        );
    }

    #[test]
    fn free_relay_unmatched_session_headers_never_verbatim() {
        // R3: distinct non-ses_ values (affinity / UUID strings) on
        // session-bearing headers must not relay verbatim when a
        // session is known — session alias (or claude alias for
        // claude-named headers), traceparent exempt.
        let session_raw = format!("ses_{}", "unmatched1234567");
        let affinity = "affinity-distinct-9999";
        let claude_distinct = "11111111-2222-4333-8444-555555555555";
        let traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let store = crate::session_alias::SessionAliasStore::with_salt("test-salt");
        let ctx = ctx_from(&[
            ("x-opencode-session-id", &session_raw),
            ("x-opencode-session", &session_raw),
            ("x-session-affinity", affinity),
            ("x-claude-code-session-id", claude_distinct),
            ("traceparent", traceparent),
            ("user-agent", "opencode/latest/2.6.6/openchamber"),
        ])
        .with_aliases(&store);
        let body = json!({"model": "muse-ember-1.1-free", "messages": []});
        let out = headers_for_connection(&ConnectionKind::OpenCodeGo, &ctx, &body);
        assert!(out.iter().all(|(_, v)| v != affinity), "distinct affinity never verbatim: {out:?}");
        assert!(out.iter().all(|(_, v)| v != claude_distinct), "distinct claude session id never verbatim: {out:?}");
        assert!(out.iter().all(|(_, v)| v != &session_raw), "raw session id never verbatim: {out:?}");
        assert!(
            out.iter().any(|(n, v)| n == "x-session-affinity" && v == &store.alias_for(&session_raw)),
            "affinity collapses onto the session alias: {out:?}"
        );
        assert!(
            out.iter().any(|(n, v)| n == "x-claude-code-session-id" && v == &store.claude_alias_for(&session_raw)),
            "claude-named header takes the claude alias: {out:?}"
        );
        assert!(
            out.iter().any(|(n, v)| n == "traceparent" && v == traceparent),
            "traceparent relays verbatim (exempt): {out:?}"
        );
    }

    #[test]
    fn client_session_header_wins_over_derived() {
        let body = json!({"messages": [{"role": "user", "content": "first ask"}]});
        // Caller ids seed the opaque derivation; raw values never emitted.
        let with_aff = ctx_from(&[("x-session-affinity", "client-aff-9")]);
        let aff_derived = go_session_header(&with_aff, &body);
        assert!(!aff_derived.is_empty() && aff_derived != "client-aff-9");
        let with_id = ctx_from(&[("x-opencode-session-id", "ses_client_9")]);
        let id_derived = go_session_header(&with_id, &body);
        assert!(!id_derived.is_empty() && id_derived != "ses_client_9");
        assert_ne!(aff_derived, id_derived, "different caller ids derive differently");
        let with_both = ctx_from(&[
            ("x-opencode-session", "go-first"),
            ("x-session-affinity", "aff-second"),
            ("x-opencode-session-id", "ses_third"),
        ]);
        let both_derived = go_session_header(&with_both, &body);
        assert!(!both_derived.is_empty() && both_derived != "go-first" && both_derived != "ses_third");
        // Every Go UA is neutral now — caller UA never relayed.
        for ua in ["curl", "python-requests", "java", "curl/8.0", "opencode/1.0"] {
            let c = ctx_from(&[("user-agent", ua)]);
            let out = headers_for_connection(&ConnectionKind::OpenCodeGo, &c, &body);
            assert!(out.iter().any(|(n, v)| n.eq_ignore_ascii_case("user-agent") && v == "duskrouter/1.0"), "UA {ua} neutralized: {out:?}");
        }
    }

    #[test]
    fn share_weights_attached_and_go_split_off() {
        // One switch (§20): forced off with <2 Go connections (even when
        // configured on); default on with >=2 serving the same model.
        assert!(!effective_share_go_accounts(Some(true), 1, true));
        assert!(!effective_share_go_accounts(None, 1, true));
        assert!(!effective_share_go_accounts(Some(false), 2, true));
        assert!(effective_share_go_accounts(None, 2, true));
        assert!(!effective_share_go_accounts(None, 2, false));

        let now = 1_800_000_000_000i64;
        let fresh = now - 10_000;
        let doc = json!({
            "providers": {
                "pa": {"plan": "go"},
                "pb": {"plan": "go-plus"}
            },
            "usage": {
                "pa": {"fetchedAt": fresh, "status": "ok",
                       "remaining": {"5h": 0.2, "weekly": 0.9, "monthly": 0.9}},
                "pb": {"fetchedAt": fresh, "status": "ok",
                       "remaining": {"5h": 0.45, "weekly": 0.9, "monthly": 0.9}}
            }
        });
        let limits = json!({"models": {"m0": {"go": 100, "go-plus": 200}}});
        let weights = go_share_weights(&doc, "m0", Some(&limits), now);
        // Core math: pa headroom .2 x factor 1 = .2; pb .45 x (200/100) = .9
        // -> pb favoured 4.5x (plan text), read per-model, never assumed.
        assert!((weights["pa"] - 0.2).abs() < 1e-9, "pa={weights:?}");
        assert!((weights["pb"] - 0.9).abs() < 1e-9, "pb={weights:?}");
        assert!((weights["pb"] / weights["pa"] - 4.5).abs() < 1e-9);
        // Cross-check against the core helpers themselves (not re-derived).
        let core_pb = autorouter_core_impl::allowance::ref_weight_for(
            &doc, "pb", &doc["usage"]["pb"], "m0", Some(&limits), now,
        );
        assert_eq!(core_pb, Some(weights["pb"]));

        // Fresh exhausted weighs 0; stale (>=240s) is omitted, never 0.
        let doc2 = json!({
            "providers": {"pa": {"plan": "go"}, "pb": {"plan": "go-plus"}},
            "usage": {
                "pa": {"fetchedAt": fresh, "status": "exhausted", "tightestRemaining": 0.0,
                       "remaining": {"5h": 0.0}},
                "pb": {"fetchedAt": now - 240_001, "status": "exhausted",
                       "remaining": {"5h": 0.0}}
            }
        });
        let w2 = go_share_weights(&doc2, "m0", Some(&limits), now);
        assert_eq!(w2["pa"], 0.0);
        assert!(!w2.contains_key("pb"), "stale never exhausted: {w2:?}");
    }

    #[test]
    fn connection_defaults_per_type() {
        let go = connection_defaults("opencode-go", &ConnectionKind::OpenCodeGo);
        assert_eq!(go.base_url, "https://opencode.ai/inference/go");
        assert_eq!(go.models_url, "https://opencode.ai/inference/go/v1/models");
        assert_eq!(go.meter_url.as_deref(), Some("https://opencode.ai/inference/go/v1/usage"));
        assert_eq!(go.meter_fallback_url.as_deref(), Some("https://opencode.ai/zen/go/v1/usage"));
        assert_eq!(go.auth_header, "authorization");
        let zen = connection_defaults("opencode", &ConnectionKind::OpenCodeZen);
        assert_eq!(zen.base_url, "https://opencode.ai/inference");
        assert_eq!(
            zen.meter_url.as_deref(),
            Some("https://opencode.ai/inference/v1/models"),
            "Zen entitlement meter is the authenticated models list"
        );
        assert_eq!(
            zen.meter_fallback_url.as_deref(),
            Some("https://opencode.ai/console/api/v1/models")
        );
        let cu = connection_defaults("custom-gw", &ConnectionKind::Custom);
        assert_eq!(cu.base_url, "");
        assert_eq!(cu.models_url, "/models");
        assert_eq!(cu.models_fallback_url, None);
        assert_eq!(cu.meter_url, None);
        let an = connection_defaults("anthropic", &ConnectionKind::Anthropic);
        assert_eq!(an.base_url, "https://api.anthropic.com");
        assert_eq!(an.auth_header, "x-api-key");
        assert_eq!(an.models_url, "https://api.anthropic.com/v1/models");
        assert_eq!(ConnectionKind::parse("OpenAI"), ConnectionKind::OpenAi);
        assert_eq!(ConnectionKind::parse("bogus"), ConnectionKind::OpenAiCompat);
    }

    #[test]
    fn claude_oauth_usage_windows_maps_windows() {
        let payload = json!({
            "five_hour": {"utilization": 10.0, "resets_at": "2026-12-24T10:00:00Z"},
            "seven_day": {"utilization": 46.0, "resets_at": "2026-12-29T00:00:00Z"},
            "seven_day_sonnet": {"utilization": 70.0, "resets_at": "2026-12-29T00:00:00Z"},
            "seven_day_opus": {"utilization": 5.0, "resets_at": "2026-12-29T00:00:00Z"},
            "seven_day_cowork": [{"utilization": 99.0}],
            "extra_usage": {"utilization": 50.0}
        });
        let rows = claude_oauth_usage_windows("claude-max", &payload, 1_700_000_000_000);
        let names: Vec<&str> = rows.iter().map(|r| r.window.as_str()).collect();
        assert_eq!(names, ["5h", "weekly", "weekly-sonnet", "weekly-opus"], "{rows:?}");
        let five = rows.iter().find(|r| r.window == "5h").unwrap();
        assert_eq!(five.conn, "claude-max");
        assert_eq!(five.used_pct, Some(10.0));
        assert!((five.remaining_pct.unwrap() - 0.9).abs() < 1e-9, "{five:?}");
        assert_eq!(
            five.reset_ms,
            Some(chrono::DateTime::parse_from_rfc3339("2026-12-24T10:00:00Z").unwrap().timestamp_millis())
        );
        assert_eq!(five.fetched_ms, Some(1_700_000_000_000));
        let raw: Value = serde_json::from_str(five.raw_json.as_deref().unwrap()).unwrap();
        assert_eq!(raw["utilization"], json!(10.0));
        let weekly = rows.iter().find(|r| r.window == "weekly").unwrap();
        assert!((weekly.remaining_pct.unwrap() - 0.54).abs() < 1e-9, "{weekly:?}");
        let sonnet = rows.iter().find(|r| r.window == "weekly-sonnet").unwrap();
        assert!((sonnet.remaining_pct.unwrap() - 0.3).abs() < 1e-9, "{sonnet:?}");
        assert_eq!(
            sonnet.reset_ms,
            Some(chrono::DateTime::parse_from_rfc3339("2026-12-29T00:00:00Z").unwrap().timestamp_millis())
        );
        // No utilization number -> no row (never a fake-unknown row).
        let empty = claude_oauth_usage_windows(
            "c",
            &json!({"five_hour": {"resets_at": "2026-12-24T10:00:00Z"}, "seven_day": null}),
            42,
        );
        assert!(empty.is_empty(), "{empty:?}");
        // Over-100 utilization clamps to exhausted, never negative.
        let clamped = claude_oauth_usage_windows(
            "c",
            &json!({"five_hour": {"utilization": 150.0}}),
            42,
        );
        assert_eq!(clamped.len(), 1);
        assert_eq!(clamped[0].remaining_pct, Some(0.0));
    }

    #[test]
    fn claude_token_defaults_carry_oauth_usage_meter() {
        let ct = connection_defaults("claude-max", &ConnectionKind::ClaudeToken);
        assert_eq!(ct.base_url, "https://api.anthropic.com");
        assert_eq!(ct.models_url, "https://api.anthropic.com/v1/models");
        assert_eq!(
            ct.meter_url.as_deref(),
            Some("https://api.anthropic.com/api/oauth/usage")
        );
        assert_eq!(ct.meter_fallback_url, None);
        // Rebased onto a pasted base the meter stays pinned (absolute URL,
        // never derived from the user base).
        let rebased = with_base_url(ct, "https://api.anthropic.com/v1");
        assert_eq!(rebased.base_url, "https://api.anthropic.com");
        assert_eq!(rebased.models_url, "https://api.anthropic.com/v1/models");
        assert_eq!(
            rebased.meter_url.as_deref(),
            Some("https://api.anthropic.com/api/oauth/usage")
        );
        assert_eq!(usage_key_id("claude-max"), "claude-max__usage");
        assert_eq!(usage_refresh_key_id("claude-max"), "claude-max__usage_refresh");
        assert_eq!(usage_exp_key_id("claude-max"), "claude-max__usage_exp");
    }

    #[test]
    fn go_meter_windows_and_hints() {
        let payload = json!({"usage": {
            "rolling": {"percent": 80, "resetsAt": "2026-12-23T20:00:00Z"},
            "weekly": {"percent": 30, "resetsAt": "2026-12-29T00:00:00Z"},
            "monthly": {"percent": 10}
        }});
        let rows = go_usage_windows("opencode-go", &payload, 1_700_000_000_000);
        let five = rows.iter().find(|r| r.window == "5h").unwrap();
        assert_eq!(five.used_pct, Some(80.0));
        assert_eq!(five.remaining_pct, Some(0.2));
        assert_eq!(five.reset_ms, Some(1_798_056_000_000));
        assert_eq!(five.fetched_ms, Some(1_700_000_000_000));
        let entry = allowance_entry_from_go_usage(&payload, 1_700_000_000_000);
        assert_eq!(entry["remaining"]["5h"], json!(0.2));
        assert_eq!(entry["fetchedAt"], json!(1_700_000_000_000i64));

        assert_eq!(classify_connection_error(403, "MissingSessionID: x-opencode-session required").cause, "missing_session_id");
        assert_eq!(classify_connection_error(403, "EntitlementError: plan required").cause, "entitlement_error");
        assert_eq!(classify_connection_error(401, "bad key").cause, "unauthorized");
        assert_eq!(classify_connection_error(200, "").cause, "ok");
        // Wizard fix 1: Claude wording only for Claude kinds; every other
        // kind names itself and never mentions `claude setup-token`.
        for (kind, want) in [
            (ConnectionKind::ClaudeToken, "Claude"),
            (ConnectionKind::Anthropic, "Claude"),
            (ConnectionKind::DeepSeek, "DeepSeek"),
            (ConnectionKind::OpenDesign, "OpenDesign"),
            (ConnectionKind::OpenCodeGo, "OpenCode Go"),
            (ConnectionKind::OpenAi, "OpenAI"),
        ] {
            let h = classify_connection_error_for_kind(401, "unauthorized", Some(kind));
            assert!(h.hint.contains(want), "{kind:?} 401 hint must name {want}: {}", h.hint);
            if kind.is_claude_kind() {
                assert!(h.hint.contains("claude setup-token"), "Claude 401 keeps setup-token help: {}", h.hint);
            } else {
                assert!(!h.hint.contains("claude setup-token"), "{kind:?} 401 must not mention Claude setup-token: {}", h.hint);
                assert!(!h.hint.contains("Claude subscription"), "{kind:?} 401 must not call it a Claude token: {}", h.hint);
            }
        }
        // Entitlement/session hints are Go/Zen-only causes: a non-Go 403
        // body containing those words still gets that provider's own 403 hint.
        let ds = classify_connection_error_for_kind(403, "EntitlementError: x", Some(ConnectionKind::DeepSeek));
        assert_eq!(ds.cause, "forbidden");
        assert!(ds.hint.contains("DeepSeek") && !ds.hint.contains("Go/Zen"), "non-Go entitlement hint names provider: {}", ds.hint);
    }

    #[test]
    fn unknown_provider_windows_kept_with_provider_label() {
        let payload = json!({"usage": {
            "rolling": {"percent": 10, "label": "6h", "resetsAt": "2026-12-23T20:00:00Z"},
            "promo": {"percent": 80, "label": "promo-weekly", "resetsAt": "2026-12-29T00:00:00Z"},
            "experimental": {"percent": 50, "label": "exp-14d", "resetsAt": "2026-12-20T00:00:00Z"},
            "weekly": {"percent": 30, "resetsAt": "2026-12-29T00:00:00Z"},
            "daily": {"percent": 5, "label": "Daily cap"}
        }});
        let rows = go_usage_windows("opencode-go", &payload, 1_700_000_000_000);
        let mut labels: Vec<&str> = rows.iter().map(|r| r.window.as_str()).collect();
        labels.sort();
        assert_eq!(labels, ["6h", "Daily cap", "exp-14d", "promo-weekly", "weekly"], "every provider window kept");
        let promo = rows.iter().find(|r| r.window == "promo-weekly").unwrap();
        assert_eq!(promo.used_pct, Some(80.0));
        assert_eq!(promo.remaining_pct, Some(0.2));
        assert!(promo.reset_ms.is_some());
        let entry = allowance_entry_from_go_usage(&payload, 1_700_000_000_000);
        assert_eq!(entry["remaining"]["promo-weekly"], json!(0.2));
        assert_eq!(entry["remaining"]["exp-14d"], json!(0.5));
        assert_eq!(entry["remaining"]["6h"], json!(0.9));
    }

    #[test]
    fn percent_less_window_kept_with_unknown_status() {
        // I2: a window without percent must survive with explicit unknown.
        let payload = json!({"usage": {
            "weekly": {"percent": 30},
            "promo": {"label": "promo-weekly", "resetsAt": "2026-12-29T00:00:00Z"}
        }});
        let rows = go_usage_windows("opencode-go", &payload, 1_700_000_000_000);
        let promo = rows.iter().find(|r| r.window == "promo-weekly").expect("kept");
        assert_eq!(promo.used_pct, None);
        assert_eq!(promo.remaining_pct, None);
        let entry = allowance_entry_from_go_usage(&payload, 1_700_000_000_000);
        assert_eq!(entry["windows"]["promo-weekly"]["status"], json!("unknown"), "{entry}");
        assert!(entry["windows"]["promo-weekly"]["remaining"].is_null(), "{entry}");
        assert!(entry["windows"]["promo-weekly"]["resetsAt"].is_string(), "{entry}");
        assert!(entry["remaining"].get("promo-weekly").is_none(), "numeric-only legacy map: {entry}");
        assert_eq!(entry["remaining"]["weekly"], json!(0.7));
    }

    #[test]
    fn dynamic_weights_shift_toward_less_used_account() {
        let now = 1_800_000_000_000i64;
        let fresh = now - 10_000;
        // §34 user case: A1 60% weekly used (0.40 left), A2 26% weekly used
        // (0.74 left), 5h equal (0.90 left) and monthly non-binding. Tightest
        // window for BOTH is weekly, so A2/A1 weight ratio ~= 0.74 / 0.40 = 1.85.
        let doc = json!({
            "providers": {"opencode-go-a1": {"plan": "go"}, "opencode-go-a2": {"plan": "go"}},
            "usage": {
                "opencode-go-a1": {"fetchedAt": fresh, "status": "ok",
                    "remaining": {"5h": 0.90, "weekly": 0.40, "monthly": 0.85}},
                "opencode-go-a2": {"fetchedAt": fresh, "status": "ok",
                    "remaining": {"5h": 0.90, "weekly": 0.74, "monthly": 0.85}}
            }
        });
        let w = go_share_weights(&doc, "m0", None, now);
        assert!(w["opencode-go-a2"] > w["opencode-go-a1"], "A2 must outweigh A1: {w:?}");
        let ratio = w["opencode-go-a2"] / w["opencode-go-a1"];
        assert!((ratio - 0.74 / 0.40).abs() < 1e-3, "tightest-window ratio expected ~1.85, got {ratio}: {w:?}");

        // Mixed tightest windows: A1 tightest is 5h (0.15), A2 tightest is
        // weekly (0.55 even though A2's 5h is 0.85). A2 still outweighs A1.
        let mixed = json!({
            "usage": {
                "opencode-go-a1": {"fetchedAt": fresh, "status": "ok",
                    "remaining": {"5h": 0.15, "weekly": 0.90, "monthly": 0.95}},
                "opencode-go-a2": {"fetchedAt": fresh, "status": "ok",
                    "remaining": {"5h": 0.85, "weekly": 0.55, "monthly": 0.90}}
            }
        });
        let wm = go_share_weights(&mixed, "m0", None, now);
        assert!((wm["opencode-go-a1"] - 0.15).abs() < 1e-6, "A1 tightest is 5h 0.15: {wm:?}");
        assert!((wm["opencode-go-a2"] - 0.55).abs() < 1e-6, "A2 tightest is weekly 0.55: {wm:?}");
        assert!(wm["opencode-go-a2"] > wm["opencode-go-a1"], "A2 outweighs A1: {wm:?}");
        assert!((wm["opencode-go-a2"] / wm["opencode-go-a1"] - 0.55 / 0.15).abs() < 1e-3, "{wm:?}");

        // Fresh-exhausted weighs 0; exactly 240_000 ms old is still fresh;
        // 240_001 ms is stale/unknown and omitted.
        let edge = json!({
            "usage": {
                "opencode-go-ex": {"fetchedAt": fresh, "status": "ok",
                    "remaining": {"5h": 0.0, "weekly": 0.4}},
                "opencode-go-boundary": {"fetchedAt": now - 240_000, "status": "ok",
                    "remaining": {"5h": 0.6, "weekly": 0.5}},
                "opencode-go-stale": {"fetchedAt": now - 240_001, "status": "ok",
                    "remaining": {"5h": 0.9, "weekly": 0.9}}
            }
        });
        let we = go_share_weights(&edge, "m0", None, now);
        assert_eq!(we.get("opencode-go-ex").copied(), Some(0.0), "fresh-exhausted is 0: {we:?}");
        assert!((we["opencode-go-boundary"] - 0.5).abs() < 1e-6, "240s boundary fresh: {we:?}");
        assert!(!we.contains_key("opencode-go-stale"), "stale omitted: {we:?}");
    }

    #[test]
    fn load_balance_profiles_shape_weights() {
        // Pure factor curves: balanced = tightest x scale; failover = full
        // weight on the chosen account, 0 elsewhere (exhaustion gates upstream).
        assert!((load_balance_factor("balanced", 0.4, 2.0, false) - 0.8).abs() < 1e-9);
        assert!((load_balance_factor("failover", 0.4, 2.0, true) - 2.0).abs() < 1e-9);
        assert_eq!(load_balance_factor("failover", 0.4, 2.0, false), 0.0);
        assert!((load_balance_factor("usage-first", 0.4, 2.0, false) - 0.8).abs() < 1e-9, "legacy loads as balanced curve here; failover shape comes from go_share_weights");

        let now = 1_800_000_000_000i64;
        let fresh = now - 10_000;
        let base = json!({
            "providers": {"opencode-go-a1": {"plan": "go"}, "opencode-go-a2": {"plan": "go", "planScale": 2.0}},
            "usage": {
                "opencode-go-a1": {"fetchedAt": fresh, "status": "ok",
                    "remaining": {"5h": 0.8, "weekly": 0.10, "monthly": 0.9}},
                "opencode-go-a2": {"fetchedAt": fresh, "status": "ok",
                    "remaining": {"5h": 0.8, "weekly": 0.50, "monthly": 0.9}}
            }
        });
        // Default balanced: tightest x plan_scale (a1 = 0.10, a2 = 0.50*2 = 1.0).
        let wb = go_share_weights(&base, "m0", None, now);
        assert!((wb["opencode-go-a1"] - 0.10).abs() < 1e-9 && (wb["opencode-go-a2"] - 1.0).abs() < 1e-9, "{wb:?}");

        // Failover: chosen account (default first in doc order) takes all;
        // the other weighs 0 until the chosen is exhausted, then roles flip.
        let mut doc_f = base.clone();
        doc_f["loadBalanceProfile"] = json!("failover");
        let wf = go_share_weights(&doc_f, "m0", None, now);
        assert_eq!(wf.get("opencode-go-a1").copied(), Some(1.0), "chosen takes full weight: {wf:?}");
        assert_eq!(wf.get("opencode-go-a2").copied(), Some(0.0), "unchosen gets nothing: {wf:?}");
        doc_f["usage"]["opencode-go-a1"]["remaining"]["weekly"] = json!(0.0);
        doc_f["usage"]["opencode-go-a1"]["status"] = json!("exhausted");
        let wf2 = go_share_weights(&doc_f, "m0", None, now);
        assert_eq!(wf2.get("opencode-go-a1").copied(), Some(0.0));
        assert_eq!(wf2.get("opencode-go-a2").copied(), Some(2.0), "after reset/spend the other takes over at its scale: {wf2:?}");
    }

    /// W2 defect 2 signal: configured per-connection weights (bare
    /// `weight` / `weightScale` on the connection config) split siblings;
    /// absent weights split equally (1.0); non-positive/non-finite
    /// weights are sanitized to 1.0 (never 0, never disabled sharing).
    #[test]
    fn sibling_share_weights_honour_configured_weights() {
        let cfg = json!({"duskrouter": {"connections": {
            "conna": {"type": "openai-compat", "weight": 2.0},
            "connb": {"type": "openai-compat", "weightScale": 1.0},
            "connbad": {"type": "custom", "weight": -3.0},
            "conng": {"type": "opencode-go"}
        }}});
        let w = sibling_share_weights(&cfg);
        assert_eq!(w.get("conna").copied(), Some(2.0), "{w:?}");
        assert_eq!(w.get("connb").copied(), Some(1.0), "{w:?}");
        assert_eq!(
            w.get("connbad").copied(),
            Some(1.0),
            "non-positive weight sanitizes to 1.0: {w:?}"
        );
        assert!(w.get("conng").is_none(), "Go skipped (Go weights unchanged): {w:?}");
    }

    #[test]
    fn go_detection_uses_connection_type_for_bare_opencode_id() {
        // Second Go account: id `opencode`, type `opencode-go`, no plan
        // field. It must count as Go everywhere type is known, and an
        // explicit non-Go type must win over a legacy prefix id.
        let cfg = json!({"duskrouter": {"connections": {
            "opencode-go": {"type": "opencode-go"},
            "opencode": {"type": "opencode-go"},
            "opencode-go-legacy": {"type": "openai-compat"},
            "opencode-go-no-type": {"baseUrl": "https://opencode.ai/inference/go"}
        }}});
        let ids = go_connection_ids(&cfg);
        assert!(ids.contains(&"opencode".to_string()), "type-Go bare id counts: {ids:?}");
        assert!(ids.contains(&"opencode-go".to_string()), "canonical Go counts: {ids:?}");
        assert!(
            !ids.contains(&"opencode-go-legacy".to_string()),
            "explicit non-Go type beats legacy prefix: {ids:?}"
        );
        assert!(
            ids.contains(&"opencode-go-no-type".to_string()),
            "legacy prefix kept when type absent: {ids:?}"
        );
        let sib = sibling_share_weights(&cfg);
        assert!(sib.get("opencode").is_none(), "type-Go excluded from sibling weights: {sib:?}");
        assert!(sib.get("opencode-go-legacy").is_some(), "explicit non-Go takes sibling weights: {sib:?}");
    }

    #[test]
    fn go_share_weights_recognise_type_go_without_plan_and_reject_key_rejected() {
        let now = 1_800_000_000_000i64;
        let fresh = now - 10_000;
        // Doc carries the type-Go marker (as stampers now write); neither
        // Go account has a plan field. The third account's key was
        // rejected: it must weigh 0, never its refreshed remaining.
        let doc = json!({
            "providers": {
                "opencode-go": {"type": "opencode-go"},
                "opencode": {"type": "opencode-go"},
                "opencode-go-badkey": {"type": "opencode-go"}
            },
            "usage": {
                "opencode-go": {"fetchedAt": fresh, "status": "ok",
                    "remaining": {"5h": 0.8, "weekly": 0.5, "monthly": 0.9}},
                "opencode": {"fetchedAt": fresh, "status": "ok",
                    "remaining": {"5h": 0.8, "weekly": 0.25, "monthly": 0.9}},
                "opencode-go-badkey": {"fetchedAt": fresh, "status": "auth_failed", "keyRejected": true,
                    "remaining": {"5h": 0.9, "weekly": 0.9, "monthly": 0.9}}
            }
        });
        let w = go_share_weights(&doc, "m0", None, now);
        assert!((w["opencode-go"] - 0.5).abs() < 1e-9, "canonical type-Go weight: {w:?}");
        assert!((w["opencode"] - 0.25).abs() < 1e-9, "bare type-Go weight from own usage: {w:?}");
        assert_eq!(
            w.get("opencode-go-badkey").copied(),
            Some(0.0),
            "rejected key must not receive shared traffic: {w:?}"
        );
        // Legacy docs (plan field / prefix id, no type marker) unchanged.
        let legacy = json!({
            "providers": {"pa": {"plan": "go"}, "opencode-go-x": {}},
            "usage": {
                "pa": {"fetchedAt": fresh, "status": "ok", "remaining": {"weekly": 0.4}},
                "opencode-go-x": {"fetchedAt": fresh, "status": "ok", "remaining": {"weekly": 0.6}},
                "plain": {"fetchedAt": fresh, "status": "ok", "remaining": {"weekly": 0.9}}
            }
        });
        let wl = go_share_weights(&legacy, "m0", None, now);
        assert!(wl.contains_key("pa") && wl.contains_key("opencode-go-x"), "legacy markers kept: {wl:?}");
        assert!(!wl.contains_key("plain"), "non-Go usage stays out: {wl:?}");
    }

    #[test]
    fn with_base_url_strips_trailing_v1_for_v1_kinds() {
        // Finding 2: a pasted ".../v1" (or the old wizard prefill
        // "https://opencode.ai/zen/go/v1") must not double to /v1/v1.
        for (kind, pasted, want_models) in [
            (ConnectionKind::OpenCodeGo, "https://opencode.ai/inference/go/v1", "https://opencode.ai/inference/go/v1/models"),
            (ConnectionKind::OpenCodeGo, "https://opencode.ai/inference/go", "https://opencode.ai/inference/go/v1/models"),
            (ConnectionKind::OpenCodeGo, "https://opencode.ai/zen/go/v1", "https://opencode.ai/zen/go/v1/models"),
            (ConnectionKind::OpenCodeZen, "https://opencode.ai/inference/v1/", "https://opencode.ai/inference/v1/models"),
            (ConnectionKind::Anthropic, "https://api.anthropic.com/v1", "https://api.anthropic.com/v1/models"),
            (ConnectionKind::Anthropic, "https://api.anthropic.com", "https://api.anthropic.com/v1/models"),
        ] {
            let cfg = with_base_url(connection_defaults("x", &kind), pasted);
            assert_eq!(cfg.models_url, want_models, "{kind:?} base {pasted}");
            assert!(!cfg.models_url.contains("/v1/v1"), "doubled /v1: {}", cfg.models_url);
        }
        // Go meter derives from the same stripped base.
        let go = with_base_url(connection_defaults("x", &ConnectionKind::OpenCodeGo), "https://opencode.ai/zen/go/v1");
        assert_eq!(go.base_url, "https://opencode.ai/zen/go");
        assert_eq!(go.meter_url.as_deref(), Some("https://opencode.ai/zen/go/v1/usage"));
        // Zen entitlement meter rebases onto the supplied base.
        let zen = with_base_url(connection_defaults("x", &ConnectionKind::OpenCodeZen), "https://opencode.ai/inference/v1/");
        assert_eq!(zen.meter_url.as_deref(), Some("https://opencode.ai/inference/v1/models"));
        assert_eq!(zen.meter_fallback_url.as_deref(), Some("https://opencode.ai/console/api/v1/models"));
        // Kinds whose defaults already end in /v1 keep it: no extra
        // /v1 appended there, and the pasted value is stored verbatim.
        let or = with_base_url(connection_defaults("x", &ConnectionKind::OpenRouter), "https://openrouter.ai/api/v1");
        assert_eq!(or.models_url, "https://openrouter.ai/api/v1/models");
        let cu = with_base_url(connection_defaults("x", &ConnectionKind::Custom), "http://127.0.0.1:9000/v1");
        assert_eq!(cu.models_url, "http://127.0.0.1:9000/v1/models");
        assert_eq!(cu.meter_url, None);
        // Verbatim chat path unchanged by the strip.
        assert_eq!(
            crate::upstream::chat_request_url(&go.base_url, crate::upstream::Dialect::OpenAiChat),
            "https://opencode.ai/zen/go/v1/chat/completions"
        );
    }

    #[test]
    fn openrouter_defaults_chat_path() {
        // OpenRouter chat/llm: base https://openrouter.ai/api/v1,
        // /models catalog, /key credit meter, Bearer auth header.
        let or = connection_defaults("openrouter", &ConnectionKind::OpenRouter);
        assert_eq!(or.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(or.models_url, "https://openrouter.ai/api/v1/models");
        assert_eq!(or.meter_url.as_deref(), Some("https://openrouter.ai/api/v1/key"));
        assert_eq!(or.auth_header, "authorization");
        assert_eq!(ConnectionKind::parse("openrouter"), ConnectionKind::OpenRouter);
        // Chat completions land on {base}/chat/completions (upstream rule).
        assert_eq!(
            crate::upstream::chat_request_url(&or.base_url, crate::upstream::Dialect::OpenAiChat),
            "https://openrouter.ai/api/v1/chat/completions"
        );
    }

    #[test]
    fn gemini_kind_alias_and_defaults() {
        // Google Gemini API key speaks OpenAI Chat at
        // {base}/chat/completions (base .../v1beta/openai), Bearer auth
        // per https://ai.google.dev/gemini-api/docs/openai.
        assert_eq!(ConnectionKind::Gemini.default_api(), "chat-completions");
        assert_eq!(ConnectionKind::parse("gemini"), ConnectionKind::Gemini);
        assert_eq!(ConnectionKind::parse("google"), ConnectionKind::Gemini);
        let g = connection_defaults("gemini", &ConnectionKind::Gemini);
        assert_eq!(g.base_url, "https://generativelanguage.googleapis.com/v1beta/openai");
        assert_eq!(g.models_url, "https://generativelanguage.googleapis.com/v1beta/openai/models");
        assert_eq!(g.auth_header, "authorization");
        assert_eq!(g.meter_url, None);
        assert_eq!(
            crate::upstream::chat_request_url_for_kind(&g.base_url, crate::upstream::Dialect::OpenAiChat, &ConnectionKind::Gemini),
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
        );
        // Rebasing onto a pasted /openai base must keep models at .../openai/models.
        let rebased = with_base_url(g.clone(), "https://generativelanguage.googleapis.com/v1beta/openai");
        assert_eq!(rebased.models_url, "https://generativelanguage.googleapis.com/v1beta/openai/models");
        // I3: the /openai suffix rule is Gemini-kind only. A custom
        // base ending /openai keeps the generic /v1 insertion.
        assert_eq!(
            crate::upstream::chat_request_url_for_kind("http://127.0.0.1:9000/custom/openai", crate::upstream::Dialect::OpenAiChat, &ConnectionKind::Custom),
            "http://127.0.0.1:9000/custom/openai/v1/chat/completions"
        );
        assert_eq!(
            crate::upstream::chat_request_url_for_kind("https://generativelanguage.googleapis.com/v1beta/openai", crate::upstream::Dialect::OpenAiChat, &ConnectionKind::Gemini),
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
        );
    }

    #[test]
    fn deepseek_kind_alias_and_defaults() {
        // DeepSeek direct (api.deepseek.com): OpenAI base, /models
        // catalog, Bearer auth, no meter yet (/user/balance follow-up).
        assert_eq!(ConnectionKind::DeepSeek.as_str(), "deepseek");
        assert_eq!(ConnectionKind::parse("deepseek"), ConnectionKind::DeepSeek);
        assert_eq!(ConnectionKind::parse("DEEPSEEK"), ConnectionKind::DeepSeek);
        assert_eq!(ConnectionKind::DeepSeek.default_api(), "chat-completions");
        let ds = connection_defaults("deepseek", &ConnectionKind::DeepSeek);
        assert_eq!(ds.base_url, "https://api.deepseek.com");
        assert_eq!(ds.models_url, "https://api.deepseek.com/models");
        assert_eq!(ds.models_fallback_url, None);
        assert_eq!(ds.meter_url, None);
        assert_eq!(ds.meter_fallback_url, None);
        assert_eq!(ds.auth_header, "authorization");
        // Docs: POST {base}/chat/completions (no /v1 segment).
        assert_eq!(
            crate::upstream::chat_request_url(&ds.base_url, crate::upstream::Dialect::OpenAiChat),
            "https://api.deepseek.com/chat/completions"
        );
    }

    #[tokio::test]
    async fn deepseek_defaults_chat_path() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        // Mock stands in for https://api.deepseek.com; client posts the
        // chat completion with Bearer key to {base}/chat/completions
        // exactly as the live DeepSeek path does (docs, 2026-12-23).
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "gen-test-ds",
                "object": "chat.completion",
                "model": "deepseek-flash",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "hello"},
                    "finish_reason": "stop",
                }],
                "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4},
            })))
            .mount(&server)
            .await;
        let url = crate::upstream::chat_request_url(&server.uri(), crate::upstream::Dialect::OpenAiChat).replacen("/v1/chat/completions", "/chat/completions", 1);
        let client = reqwest::Client::new();
        let resp = client
            .post(&url)
            .bearer_auth("sk-deepseek-test-key")
            .json(&serde_json::json!({
                "model": "deepseek-flash",
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], "hello");
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer sk-deepseek-test-key")
        );
    }

    #[test]
    fn custom_connection_kind_alias_and_defaults() {
        // User-labeled generic OpenAI-compatible endpoint: machine kind
        // "custom" (GUI: Name / Base URL / API key). No default base:
        // the user supplies it; catalog/meter derive from the same base.
        assert_eq!(ConnectionKind::parse("custom"), ConnectionKind::Custom);
        assert_eq!(ConnectionKind::Custom.as_str(), "custom");
        assert_eq!(ConnectionKind::parse("CUSTOM"), ConnectionKind::Custom);
        assert_eq!(ConnectionKind::Custom.default_api(), "chat-completions");
        let c = connection_defaults("my-endpoint", &ConnectionKind::Custom);
        assert_eq!(c.base_url, "");
        assert_eq!(c.models_url, "/models");
        assert_eq!(c.meter_url, None);
        assert_eq!(c.auth_header, "authorization");
        // Chat path rule applies unchanged once a base is configured.
        assert_eq!(
            crate::upstream::chat_request_url("http://127.0.0.1:11434/v1", crate::upstream::Dialect::OpenAiChat),
            "http://127.0.0.1:11434/v1/chat/completions"
        );
    }

    #[test]
    fn command_code_kind_alias_and_defaults() {
        // Command Code Provider API (api.commandcode.ai/provider/v1):
        // OpenAI-shaped catalog, Bearer auth, no meter, chat default.
        // Per-model `supported_endpoints` picks the native api in
        // catalog.rs; session-id header is slice 2 (upstream).
        assert_eq!(ConnectionKind::CommandCode.as_str(), "command-code");
        assert_eq!(ConnectionKind::parse("command-code"), ConnectionKind::CommandCode);
        assert_eq!(ConnectionKind::parse("commandcode"), ConnectionKind::CommandCode);
        assert_eq!(ConnectionKind::parse("COMMAND-CODE"), ConnectionKind::CommandCode);
        assert_eq!(ConnectionKind::CommandCode.default_api(), "chat-completions");
        let c = connection_defaults("command-code", &ConnectionKind::CommandCode);
        assert_eq!(c.base_url, "https://api.commandcode.ai/provider/v1");
        assert_eq!(c.models_url, "https://api.commandcode.ai/provider/v1/models");
        assert_eq!(c.models_fallback_url, None);
        assert_eq!(c.meter_url, None);
        assert_eq!(c.meter_fallback_url, None);
        assert_eq!(c.auth_header, "authorization");
        // Rebased onto pasted base: generic rule keeps {base}/models.
        let rebased = with_base_url(c, "https://api.commandcode.ai/provider/v1");
        assert_eq!(rebased.base_url, "https://api.commandcode.ai/provider/v1");
        assert_eq!(rebased.models_url, "https://api.commandcode.ai/provider/v1/models");
    }

    #[test]
    fn open_design_kind_alias_and_defaults() {
        // OpenDesign Go API is OpenAI-compatible at fixed base
        // https://amr-link.open-design.ai/v1: /models catalog, Bearer
        // auth, no meter, chat default. Same plain-key shape as
        // CommandCode/DeepSeek siblings.
        assert_eq!(ConnectionKind::OpenDesign.as_str(), "open-design");
        assert_eq!(ConnectionKind::parse("open-design"), ConnectionKind::OpenDesign);
        assert_eq!(ConnectionKind::parse("opendesign"), ConnectionKind::OpenDesign);
        assert_eq!(ConnectionKind::parse("OPEN-DESIGN"), ConnectionKind::OpenDesign);
        assert_eq!(ConnectionKind::OpenDesign.default_api(), "chat-completions");
        let c = connection_defaults("open-design", &ConnectionKind::OpenDesign);
        assert_eq!(c.base_url, "https://amr-link.open-design.ai/v1");
        assert_eq!(c.models_url, "https://amr-link.open-design.ai/v1/models");
        assert_eq!(c.models_fallback_url, None);
        assert_eq!(c.meter_url, None);
        assert_eq!(c.meter_fallback_url, None);
        assert_eq!(c.auth_header, "authorization");
        // Rebased onto pasted base: generic rule keeps {base}/models.
        let rebased = with_base_url(c, "https://amr-link.open-design.ai/v1");
        assert_eq!(rebased.base_url, "https://amr-link.open-design.ai/v1");
        assert_eq!(rebased.models_url, "https://amr-link.open-design.ai/v1/models");
    }

    #[test]
    fn elevenlabs_connection_kind_alias_and_defaults() {
        // Audio-only provider: literal `elevenlabs` type, `xi-api-key`
        // auth (never Bearer), default base `/v1`. Model-id field is
        // `model_id` and the list is a bare JSON array (openapi.json:
        // GET /v1/models array of ModelResponseModel), both asserted in
        // catalog/api tests. `scribe_v3` (transcription) is not listed
        // by upstream and must be added locally (catalog.rs).
        assert_eq!(ConnectionKind::parse("elevenlabs"), ConnectionKind::ElevenLabs);
        assert_eq!(ConnectionKind::ElevenLabs.as_str(), "elevenlabs");
        assert_eq!(ConnectionKind::parse("ELEVENLABS"), ConnectionKind::ElevenLabs);
        let c = connection_defaults("elevenlabs", &ConnectionKind::ElevenLabs);
        assert_eq!(c.base_url, "https://api.elevenlabs.io/v1");
        assert_eq!(c.models_url, "https://api.elevenlabs.io/v1/models");
        assert_eq!(c.auth_header, "xi-api-key");
        assert_eq!(c.meter_url, Some("https://api.elevenlabs.io/v1/user/subscription".to_string()));
        // Audio-only: never advertised as a chat dialect default.
        assert_eq!(ConnectionKind::ElevenLabs.default_api(), "audio");
        // Rebased onto a pasted /v1 base: the suffix is kept, no /v1/v1.
        let rebased = with_base_url(c, "https://api.elevenlabs.io/v1");
        assert_eq!(rebased.base_url, "https://api.elevenlabs.io/v1");
        assert_eq!(rebased.models_url, "https://api.elevenlabs.io/v1/models");
        assert_eq!(rebased.meter_url, Some("https://api.elevenlabs.io/v1/user/subscription".to_string()));
    }

    #[test]
    fn elevenlabs_subscription_windows_parse_documented_shape() {
        let payload = serde_json::json!({
            "tier": "free", "character_count": 2500, "character_limit": 10000,
            "next_character_count_reset_unix": 1800000000,
            "next_invoice": {"amount_due_cents": 0}
        });
        let rows = elevenlabs_subscription_windows("el", &payload, 42);
        assert_eq!(rows.len(), 1, "rows: {rows:?}");
        assert_eq!(rows[0].window, "credits");
        assert_eq!(rows[0].remaining_pct, Some(0.75));
        assert_eq!(rows[0].reset_ms, Some(1_800_000_000_000));
        assert_eq!(rows[0].fetched_ms, Some(42));
        let raw: Value = serde_json::from_str(rows[0].raw_json.as_deref().unwrap()).unwrap();
        assert_eq!(raw["character_limit"], json!(10000.0));
        assert_eq!(raw["character_count"], json!(2500.0));
        assert_eq!(raw["tier"], json!("free"));
        assert_eq!(raw["fee_usd"], json!(0.0));
        assert_eq!(raw["resets_ms"], json!(1_800_000_000_000i64));

        // Missing/zero limit is unknown, never a bogus exhausted row.
        assert!(elevenlabs_subscription_windows("el", &json!({"character_count": 5}), 42).is_empty());
        assert!(elevenlabs_subscription_windows("el", &json!({"character_count": 5, "character_limit": 0}), 42).is_empty());
        // No next_invoice: no fabricated fee.
        let rows2 = elevenlabs_subscription_windows("el", &json!({"character_count": 1, "character_limit": 10}), 42);
        let raw2: Value = serde_json::from_str(rows2[0].raw_json.as_deref().unwrap()).unwrap();
        assert!(raw2.get("fee_usd").is_none_or(Value::is_null), "fee unknown when invoice absent: {raw2}");
        assert_eq!(rows2[0].remaining_pct, Some(0.9));
    }

    #[test]
    fn claude_harness_connection_kind_alias_and_defaults() {
        assert_eq!(ConnectionKind::parse("claude-bridge"), ConnectionKind::ClaudeBridge);
        assert_eq!(ConnectionKind::ClaudeBridge.as_str(), "claude-bridge");
        assert_eq!(ConnectionKind::parse("CLAUDE-BRIDGE"), ConnectionKind::ClaudeBridge);
        assert_eq!(ConnectionKind::ClaudeBridge.default_api(), "messages");
        let c = connection_defaults("claude-bridge", &ConnectionKind::ClaudeBridge);
        assert_eq!(c.base_url, "", "wave-2: ACP is in-process stdio, no HTTP base URL");
        assert_eq!(c.models_url, "/healthz");
        assert_eq!(
            c.meter_url,
            Some("https://api.anthropic.com/api/oauth/usage".to_string()),
            "bridge meter reads the OAuth usage endpoint with the pushed token"
        );
        assert_eq!(c.auth_header, "authorization");
    }

    #[tokio::test]
    async fn openrouter_connection_serves_chat_completion() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        // Mock stands in for https://openrouter.ai/api/v1; the client
        // posts a chat completion with the Bearer key to
        // {base}/chat/completions exactly as the live path does.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "gen-test",
                "object": "chat.completion",
                "model": "openai/gpt-test",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "hello"},
                    "finish_reason": "stop",
                }],
                "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4},
            })))
            .mount(&server)
            .await;
        let url = crate::upstream::chat_request_url(
            &format!("{}/v1", server.uri()),
            crate::upstream::Dialect::OpenAiChat,
        );
        let client = reqwest::Client::new();
        let resp = client
            .post(&url)
            .bearer_auth("sk-or-test-key")
            .json(&serde_json::json!({
                "model": "openai/gpt-test",
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], "hello");
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer sk-or-test-key")
        );
    }

    #[test]
    fn openrouter_key_windows_parse_documented_shape() {
        // Documented GET /api/v1/key ({data:{limit,limit_remaining,usage,...}}).
        let payload = serde_json::json!({
            "data": {
                "label": "sk-or-...x",
                "limit": 500.0,
                "limit_reset": "weekly",
                "limit_remaining": 406.5,
                "usage": 420.0,
                "usage_daily": 93.45,
                "usage_weekly": 93.45,
                "usage_monthly": 420.0,
                "is_free_tier": false,
                "effective_budget": {"scope": "key_limit", "limit_usd": 500.0,
                    "spend_usd": 93.5, "remaining_usd": 406.5,
                    "reset_interval": "weekly", "resets_at": "2026-11-23T00:00:00.000Z"}
            }
        });
        let rows = openrouter_key_windows("openrouter", &payload, 1_700_000_000_000);
        assert_eq!(rows.len(), 1, "rows: {rows:?}");
        assert_eq!(rows[0].conn, "openrouter");
        assert_eq!(rows[0].window, "credits");
        assert_eq!(rows[0].remaining_pct, Some(0.813));
        assert_eq!(rows[0].reset_ms, Some(chrono::DateTime::parse_from_rfc3339("2026-11-23T00:00:00Z").unwrap().timestamp_millis()));
        let raw: Value = serde_json::from_str(rows[0].raw_json.as_deref().unwrap()).unwrap();
        assert_eq!(raw["limit_remaining"], json!(406.5));
        assert_eq!(raw["limit"], json!(500.0));
        assert_eq!(raw["usage"], json!(420.0));
        assert_eq!(raw["limit_reset"], json!("weekly"));
        // Unlimited key: limit_remaining null -> unknown, never fabricated 0.
        let unlimited = serde_json::json!({
            "data": {"label": "x", "limit": null, "limit_reset": null,
                     "limit_remaining": null, "usage": 12.5, "is_free_tier": true}
        });
        let rows = openrouter_key_windows("openrouter", &unlimited, 42);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].remaining_pct, None);
    }

    #[test]
    fn openrouter_credits_windows_parse_documented_shape() {
        // Documented GET /api/v1/credits ({data:{total_credits,total_usage}}):
        // account-wide balance = total_credits - total_usage.
        let payload = serde_json::json!({
            "data": {"total_credits": 100.5, "total_usage": 25.75}
        });
        let rows = openrouter_credits_windows("openrouter", &payload, 42);
        assert_eq!(rows.len(), 1, "rows: {rows:?}");
        assert_eq!(rows[0].window, "credits");
        assert_eq!(rows[0].remaining_pct, Some(0.7437810945273632));
        let raw: Value = serde_json::from_str(rows[0].raw_json.as_deref().unwrap()).unwrap();
        assert_eq!(raw["remaining_usd"], json!(74.75));
        assert_eq!(raw["total_usage"], json!(25.75));
    }

    #[test]
    fn explicit_empty_auto_group_list_means_nobody() {
        // DW2 fix 2: `autoGroupProviders: []` (present, empty) is an
        // explicit nobody-checked state, distinct from absent
        // (kind defaults). It must survive reload as unchecked-all.
        let base = json!({
            "duskrouter": {
                "connections": {
                    "go-a": {"type": "opencode-go"},
                    "claude-bridge": {"type": "claude-bridge"},
                }
            }
        });
        // Absent key -> kind defaults (go checked, claude unchecked).
        let absent = dw_settings_for(&base, "balanced");
        assert_eq!(absent.auto_group_providers, None);
        assert!(auto_group_checked(&absent, "go-a", &ConnectionKind::OpenCodeGo));
        assert!(!auto_group_checked(&absent, "claude-bridge", &ConnectionKind::ClaudeBridge));
        // Explicit empty -> nobody, including default-checked kinds.
        let mut empty = base.clone();
        empty["duskrouter"]["dynamicWeighting"] = json!({"autoGroupProviders": []});
        let s = dw_settings_for(&empty, "balanced");
        assert_eq!(s.auto_group_providers, Some(vec![]));
        assert!(!auto_group_checked(&s, "go-a", &ConnectionKind::OpenCodeGo),
            "explicit empty list: go-a unchecked");
        assert!(!auto_group_checked_in_doc(&empty, "go-a"));
        assert_eq!(unchecked_providers_in_doc(&empty),
            vec!["claude-bridge".to_string(), "go-a".to_string()]);
        // Settings seed keeps the distinction too.
        let seeded = crate::config_store::build_runtime(&empty.to_string()).expect("parse");
        assert_eq!(seeded.duskrouter.dw_auto_group_providers, Some(vec![]));
        let seeded_absent = crate::config_store::build_runtime(&base.to_string()).expect("parse");
        assert_eq!(seeded_absent.duskrouter.dw_auto_group_providers, None);
    }

    #[test]
    fn auto_group_default_by_kind_plan_free_and_local() {
        // Pay-as-you-go kind, no plan, public endpoint: unticked.
        assert!(!auto_group_default_for_entry(
            ConnectionKind::OpenRouter, false, false, None
        ));
        assert!(!auto_group_default_for_entry(
            ConnectionKind::OpenDesign, false, false, None
        ));
        assert!(!auto_group_default_for_entry(
            ConnectionKind::Anthropic, false, false, None
        ));
        assert!(!auto_group_default_for_entry(
            ConnectionKind::Custom, false, false, Some("https://api.example.com/v1")
        ));
        // Included subscription plan (kind or a plan set): ticked.
        assert!(auto_group_default_for_entry(
            ConnectionKind::OpenCodeGo, false, false, None
        ));
        assert!(auto_group_default_for_entry(
            ConnectionKind::OpenDesign, true, false, None
        ));
        assert!(auto_group_default_for_entry(
            ConnectionKind::OpenRouter, true, false, None
        ));
        // Can never bill: explicit free marker, or local/private endpoint.
        assert!(auto_group_default_for_entry(
            ConnectionKind::OpenRouter, false, true, None
        ));
        assert!(auto_group_default_for_entry(
            ConnectionKind::Custom, false, false, Some("http://127.0.0.1:9000/v1")
        ));
        assert!(auto_group_default_for_entry(
            ConnectionKind::Custom, false, false, Some("http://192.168.1.20:8000/v1")
        ));
        assert!(auto_group_default_for_entry(
            ConnectionKind::Custom, false, false, Some("http://localhost:11434/v1")
        ));
        // Claude / Google sign-ins stay unticked even with a plan set.
        assert!(!auto_group_default_for_entry(
            ConnectionKind::ClaudeBridge, true, false, None
        ));
        assert!(!auto_group_default_for_entry(
            ConnectionKind::ClaudeToken, false, false, None
        ));
        assert!(!auto_group_default_for_entry(
            ConnectionKind::GeminiAntigravity, true, false, None
        ));
        // ElevenLabs is audio-only: never auto-grouped by default.
        assert!(!auto_group_default_for_entry(
            ConnectionKind::ElevenLabs, false, false, None
        ));
    }

    #[test]
    fn plan_set_after_list_saved_redefaults_untouched_box() {
        // A saved explicit list wins for every provider: the DW form
        // writes the whole rendered list on save, so an absent id is
        // a saved untick. OpenDesign gaining a plan after that save
        // therefore stays unticked (fail-closed) until ticked once
        // by hand — it must never silently flip to a paid backup.
        // Before any save (no list), the planned provider ticks by
        // default. The DwSettings-only path still uses kind defaults
        // for kinds with no entry facts.
        let doc = json!({
            "duskrouter": {
                "connections": {
                    "od-a": {"type": "open-design", "plan": "od-go"},
                    "ore": {"type": "openrouter"},
                    "go-a": {"type": "opencode-go"},
                },
                "dynamicWeighting": {"autoGroupProviders": ["go-a"]},
            }
        });
        assert!(!auto_group_ticked_in_doc(&doc, "od-a"),
            "saved list wins: plan set after save stays unticked until ticked by hand");
        assert!(!auto_group_ticked_in_doc(&doc, "ore"),
            "unlisted payg stays unticked");
        assert!(auto_group_ticked_in_doc(&doc, "go-a"),
            "explicit tick kept");
        let unsaved = json!({
            "duskrouter": {
                "connections": {
                    "od-a": {"type": "open-design", "plan": "od-go"},
                    "ore": {"type": "openrouter"},
                },
            }
        });
        assert!(auto_group_ticked_in_doc(&unsaved, "od-a"),
            "no saved list: planned provider ticks by default");
        assert!(!auto_group_ticked_in_doc(&unsaved, "ore"),
            "no saved list: payg stays unticked by default");
        // A payg provider the user explicitly unticked (saved list
        // without it) does NOT flip ticked when it later gets a plan.
        let doc2 = json!({
            "duskrouter": {
                "connections": {
                    "ore": {"type": "openrouter", "plan": "monthly"},
                    "go-a": {"type": "opencode-go"},
                },
                "dynamicWeighting": {"autoGroupProviders": ["go-a"]},
            }
        });
        assert!(!auto_group_ticked_in_doc(&doc2, "ore"),
            "explicit untick wins over later plan");
    }

    #[test]
    fn last_resort_providers_config_roundtrip_and_validation() {
        let base = json!({
            "duskrouter": {
                "connections": {
                    "conA": {"type": "opencode-go"},
                    "ore": {"type": "openrouter"},
                }
            }
        });
        // Absent key -> None (nobody last-resort); explicit [] -> Some([]).
        assert_eq!(dw_settings_for(&base, "balanced").last_resort_providers, None);
        let mut empty = base.clone();
        empty["duskrouter"]["dynamicWeighting"] = json!({"lastResortProviders": []});
        assert_eq!(dw_settings_for(&empty, "balanced").last_resort_providers, Some(vec![]));
        assert!(validate_dynamic_weighting(&empty).is_ok());
        // Typed mirror roundtrips present-vs-absent distinctly.
        assert_eq!(
            crate::config_store::build_runtime(&empty.to_string()).expect("parse").duskrouter.dw_last_resort_providers,
            Some(vec![])
        );
        assert_eq!(
            crate::config_store::build_runtime(&base.to_string()).expect("parse").duskrouter.dw_last_resort_providers,
            None
        );
        // A known provider passes; unknown / bad entries are rejected.
        let mut ok = base.clone();
        ok["duskrouter"]["dynamicWeighting"] = json!({"lastResortProviders": ["ore"]});
        assert!(validate_dynamic_weighting(&ok).is_ok());
        assert_eq!(dw_settings_for(&ok, "balanced").last_resort_providers, Some(vec!["ore".to_string()]));
        let mut unknown = base.clone();
        unknown["duskrouter"]["dynamicWeighting"] = json!({"lastResortProviders": ["ghost"]});
        assert!(validate_dynamic_weighting(&unknown).unwrap_err().contains("lastResortProviders"),
            "unknown provider must be rejected");
        let mut bad = base.clone();
        bad["duskrouter"]["dynamicWeighting"] = json!({"lastResortProviders": [""]});
        assert!(validate_dynamic_weighting(&bad).unwrap_err().contains("lastResortProviders"));
        let mut bad2 = base.clone();
        bad2["duskrouter"]["dynamicWeighting"] = json!({"lastResortProviders": [3]});
        assert!(validate_dynamic_weighting(&bad2).unwrap_err().contains("lastResortProviders"));
    }

    #[test]
    fn plan_or_connection_type_markers_count_as_go_everywhere() {
        for (id, entry) in [
            ("acct-ct", json!({"connectionType": "opencode-go"})),
            ("acct-plan", json!({"plan": "go"})),
            ("acct-plus", json!({"plan": "go-plus"})),
            ("acct-teams", json!({"plan": "go-teams"})),
        ] {
            assert!(connection_entry_is_go(id, &entry), "{id}: connection entry is Go");
            assert!(
                allowance_provider_is_go(id, Some(&entry)),
                "{id}: allowance provider is Go"
            );
            let cfg = json!({"duskrouter": {"connections": {id: entry}}});
            assert!(config_connection_is_go(&cfg, id), "{id}: config connection is Go");
            assert_eq!(go_connection_ids(&cfg), vec![id.to_string()], "{id}: listed as Go connection");
        }
        assert!(
            !connection_entry_is_go(
                "opencode-go-legacy",
                &json!({"type": "custom", "plan": "go"})
            ),
            "explicit non-Go type still wins over plan and legacy prefix"
        );
    }
}
