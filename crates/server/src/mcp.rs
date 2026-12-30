//! Plan Task 26: MCP server — `/mcp` Streamable HTTP + `duskrouter`
//! `mcp-stdio` (rmcp, thin layer over the REST handlers in `api.rs`).
//!
//! Exactly 14 tools mirror REST 1:1 (backup/restore and key creation
//! stay REST/GUI-only, decisions §18/§24). Every tool is thin: args go
//! to the same handler fn the REST route calls and its JSON body is
//! returned as the tool result. Permission filtering is per-request:
//! the caller identity (master / GUI-admin / virtual key) comes from
//! the HTTP `Parts` rmcp inserts into every `RequestContext`, and
//! `keys::mcp_tool_permission` (the same table REST uses) decides
//! which tools are listed and which calls run. `list_tools` filters;
//! `call_tool` re-checks (list hiding is not enforcement).

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use axum::response::Response;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ErrorData,
    ListToolsResult, PaginatedRequestParams,
};
use rmcp::service::{RequestContext, ServiceExt};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService,
};
use rmcp::{tool, tool_handler, tool_router, RoleServer, ServerHandler};
use serde_json::{json, Map, Value};

use crate::auth::AuthIdentity;
use crate::keys;

/// The 15 MCP tools (backup/restore excluded — REST/GUI only).
pub const TOOL_NAMES: [&str; 15] = [
    "duskrouter_status",
    "duskrouter_list_routers",
    "duskrouter_get_router",
    "duskrouter_set_router",
    "duskrouter_list_connections",
    "duskrouter_set_connection",
    "duskrouter_test_connection",
    "duskrouter_search_models",
    "duskrouter_dry_run",
    "duskrouter_get_decisions",
    "duskrouter_jev_status",
    "duskrouter_jev_test",
    "duskrouter_get_config",
    "duskrouter_set_config",
    "duskrouter_get_efficiency",
];

#[derive(Clone)]
pub struct DuskRouterMcp {
    pub state: crate::AppState,
    /// true only for the stdio transport (`run_stdio`). The env
    /// identity fallback in `identity()` must never grant a network
    /// (HTTP) identity.
    stdio: bool,
}

impl DuskRouterMcp {
    pub fn new(state: crate::AppState) -> Self {
        Self { state, stdio: false }
    }

    pub fn new_stdio(state: crate::AppState) -> Self {
        Self { state, stdio: true }
    }

    /// Caller identity for this MCP request. HTTP: `Parts` inserted
    /// by the tower transport carry the `AuthIdentity` extension set
    /// by the bearer middleware in `lib.rs`. stdio (no Parts):
    /// `DUSKROUTER_API_KEY` env, same profiles, no implicit admin.
    fn identity(&self, ctx: &RequestContext<RoleServer>) -> Option<AuthIdentity> {
        if let Some(parts) = ctx.extensions.get::<http::request::Parts>() {
            return parts.extensions.get::<AuthIdentity>().cloned();
        }
        // Legacy session mode: Parts inserted into the initialize
        // request only. Fall back to the bearer token on Parts.
        if !self.stdio {
            // Network (HTTP) transport: no Parts means no verified
            // identity — never fall back to the env identity.
            return None;
        }
        tracing::debug!("mcp identity: no Parts, falling back to stdio env");
        stdio_identity(&self.state)
    }

    fn allowed(&self, identity: Option<&AuthIdentity>, tool: &str) -> bool {
        let Some(identity) = identity else {
            return false;
        };
        match keys::mcp_tool_permission(tool) {
            Some(perm) => identity.has_permission(perm),
            None => identity.is_master_or_gui(),
        }
    }

    fn denied(name: &str) -> ErrorData {
        ErrorData::new(
            rmcp::model::ErrorCode::INVALID_REQUEST,
            format!("403 forbidden: tool `{name}` requires a permission this key does not hold (x-should-retry: false)"),
            None,
        )
    }

    /// Synthetic REST request for the handler fn. The identity goes
    /// in request extensions (where `api::cx` reads it); the JSON
    /// body is the tool arguments verbatim (1:1 with the REST body).
    fn rest_request(identity: &AuthIdentity, method: &str, uri: &str, body: Value) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(Body::from(body.to_string()))
            .expect("synthetic REST request");
        req.extensions_mut().insert(identity.clone());
        req
    }

    /// Dispatch one allowed tool to the REST handler fn it mirrors.
    /// `args` is the tool argument object, used as the REST body/url
    /// exactly as documented per tool.
    async fn invoke(&self, identity: &AuthIdentity, tool: &str, args: Map<String, Value>) -> Result<Value, ErrorData> {
        let state = axum::extract::State(self.state.clone());
        let resp: Response = match tool {
            "duskrouter_status" => {
                crate::api::overview(state, Self::rest_request(identity, "GET", "/api/overview", json!({}))).await
            }
            "duskrouter_list_routers" => {
                // Restricted keys: only routers they may use surface
                // (the REST overview already filters; belt here too).
                let resp = crate::api::overview(state, Self::rest_request(identity, "GET", "/api/overview", json!({}))).await;
                let mut value = response_to_json(resp).await?;
                let allowed = identity.allowed_models();
                if !allowed.is_empty() {
                    if let Some(rows) = value.get_mut("routers").and_then(Value::as_array_mut) {
                        rows.retain(|r| {
                            let key = r.get("key").and_then(Value::as_str).unwrap_or("");
                            allowed.iter().any(|a| {
                                let a = crate::pipeline::strip_variant_suffix(
                                    crate::pipeline::strip_duskrouter_prefix(a.trim()),
                                );
                                a.eq_ignore_ascii_case(key)
                                    || autorouter_core_impl::config::slugify_router_id(a)
                                        == autorouter_core_impl::config::slugify_router_id(key)
                            })
                        });
                    }
                }
                return Ok(value);
            }
            "duskrouter_get_router" => {
                let key = args_str(&args, &["key", "routerKey", "id"]).unwrap_or_else(|| "auto".into());
                return Ok(router_json(&self.state.config_value(), &key));
            }
            "duskrouter_set_router" => {
                // Router tiers live in the merged config; the REST
                // write path is PUT /api/config (edit_routing gate +
                // URL/secret guard live there). Accept either
                // `{router: {...}}` (nested) or a bare config patch.
                let patch = args.get("router").cloned().unwrap_or_else(|| Value::Object(args.clone()));
                crate::api::put_config(state, Self::rest_request(identity, "PUT", "/api/config", patch)).await
            }
            "duskrouter_list_connections" => {
                crate::api::list_providers(state, Self::rest_request(identity, "GET", "/api/providers", json!({}))).await
            }
            "duskrouter_set_connection" => {
                let body = strip_tool_keys(&args);
                match args_str(&args, &["id"]) {
                    Some(id) => {
                        let uri = format!("/api/providers/{id}");
                        crate::api::update_provider(state, Self::rest_request(identity, "PUT", &uri, body)).await
                    }
                    None => {
                        crate::api::create_provider(state, Self::rest_request(identity, "POST", "/api/providers", body)).await
                    }
                }
            }
            "duskrouter_test_connection" => {
                let id = args_str(&args, &["id"]).unwrap_or_default();
                let uri = format!("/api/providers/{id}/test");
                crate::api::test_provider(state, Self::rest_request(identity, "POST", &uri, strip_tool_keys(&args))).await
            }
            "duskrouter_search_models" => {
                let mut uri = String::from("/api/catalog?limit=50");
                if let Some(conn) = args_str(&args, &["conn", "connection"]) {
                    uri.push_str(&format!("&conn={conn}"));
                }
                if let Some(q) = args_str(&args, &["q", "query"]) {
                    uri.push_str(&format!("&q={q}"));
                }
                if let Some(l) = args.get("limit").and_then(Value::as_u64) {
                    uri.push_str(&format!("&limit={l}"));
                }
                crate::api::list_catalog(state, Self::rest_request(identity, "GET", &uri, json!({}))).await
            }
            "duskrouter_dry_run" => {
                crate::api::dry_run(state, Self::rest_request(identity, "POST", "/api/dry-run", Value::Object(args.clone()))).await
            }
            "duskrouter_get_decisions" => {
                let mut uri = String::from("/api/decisions?limit=50");
                for k in ["router", "tier", "model", "status", "cursor"] {
                    if let Some(v) = args_str(&args, &[k]) {
                        uri.push_str(&format!("&{k}={v}"));
                    }
                }
                if let Some(l) = args.get("limit").and_then(Value::as_u64) {
                    uri = uri.replace("limit=50", &format!("limit={l}"));
                }
                crate::api::list_decisions(state, Self::rest_request(identity, "GET", &uri, json!({}))).await
            }
            "duskrouter_jev_status" => {
                crate::api::get_jev_status(state, Self::rest_request(identity, "GET", "/api/jev/status", json!({}))).await
            }
            "duskrouter_jev_test" => {
                crate::api::test_jev(state, Self::rest_request(identity, "POST", "/api/jev/test", json!({}))).await
            }
            "duskrouter_get_config" => {
                crate::api::get_config(state, Self::rest_request(identity, "GET", "/api/config", json!({}))).await
            }
            "duskrouter_get_efficiency" => {
                let mut uri = String::from("/api/efficiency/suggestions");
                let mut first = true;
                for k in ["router", "role", "tier", "type", "candidate"] {
                    if let Some(v) = args_str(&args, &[k]) {
                        uri.push_str(if first { "?" } else { "&" });
                        first = false;
                        uri.push_str(&format!("{k}={v}"));
                    }
                }
                crate::api::efficiency_suggestions(state, Self::rest_request(identity, "GET", &uri, json!({}))).await
            }
            "duskrouter_set_config" => {
                crate::api::put_config(state, Self::rest_request(identity, "PUT", "/api/config", Value::Object(args.clone()))).await
            }
            _ => {
                return Err(ErrorData::invalid_params(format!("unknown tool `{tool}`"), None));
            }
        };
        response_to_json(resp).await
    }

    async fn run(&self, ctx: RequestContext<RoleServer>, name: &str, args: Map<String, Value>) -> Result<CallToolResponse, ErrorData> {
        let identity = self.identity(&ctx);
        if !self.allowed(identity.as_ref(), name) {
            return Err(Self::denied(name));
        }
        let identity = identity.expect("allowed implies identity");
        tool_result(self.invoke(&identity, name, args).await?)
    }
}

fn args_str(args: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| args.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
        .map(str::to_string)
}

/// Drop MCP routing keys (`id`) that are not part of the REST body.
fn strip_tool_keys(args: &Map<String, Value>) -> Value {
    let mut map = args.clone();
    map.remove("id");
    Value::Object(map)
}

/// Router JSON from the merged config document (same fields
/// `overview` reports per router: key/mode/tiers).
fn router_json(cfg: &Value, key: &str) -> Value {
    let mode = cfg.pointer("/auto/mode").and_then(Value::as_str).unwrap_or("shadow").to_string();
    if key.eq_ignore_ascii_case("auto") {
        return json!({
            "key": "auto",
            "mode": mode,
            "tiers": cfg.pointer("/auto/tiers").cloned().unwrap_or_else(|| json!({})),
        });
    }
    match cfg.pointer("/auto/routers").and_then(Value::as_object).and_then(|m| m.get(key)) {
        Some(r) => json!({
            "key": key,
            "mode": r.get("mode").and_then(Value::as_str).unwrap_or(&mode),
            "tiers": r.get("tiers").cloned().unwrap_or_else(|| json!({})),
            "router": r.clone(),
        }),
        None => json!({"key": key, "error": format!("unknown router `{key}`")}),
    }
}

/// REST `Response` → tool JSON. 2xx passes the body through verbatim
/// (1:1). Non-2xx wraps code/message/status so `x-should-retry:false`
/// semantics survive in the text; the caller marks `is_error`.
async fn response_to_json(resp: Response) -> Result<Value, ErrorData> {
    let status = resp.status().as_u16();
    let retry_false = resp
        .headers()
        .get("x-should-retry")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("false"))
        .unwrap_or(false);
    let bytes = axum::body::to_bytes(resp.into_body(), 8 * 1024 * 1024)
        .await
        .map_err(|e| ErrorData::internal_error(format!("read REST response: {e}"), None))?;
    let text = String::from_utf8_lossy(&bytes).to_string();
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text}));
    if (200..300).contains(&status) {
        Ok(value)
    } else {
        let code = value.pointer("/error/code").and_then(Value::as_str).unwrap_or("error").to_string();
        let message = value.pointer("/error/message").and_then(Value::as_str).unwrap_or(&text).to_string();
        let mut msg = format!("HTTP {status} {code}: {message}");
        if retry_false {
            msg.push_str(" (x-should-retry: false)");
        }
        Ok(json!({"error": {"code": code, "message": msg, "status": status}}))
    }
}

/// stdio identity from `DUSKROUTER_API_KEY` (master or virtual);
/// same profiles as HTTP, no implicit admin (decisions §18).
pub fn stdio_identity(state: &crate::AppState) -> Option<AuthIdentity> {
    let token = std::env::var("DUSKROUTER_API_KEY").ok()?;
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    let svc = state.auth_service()?;
    if svc.verify_master_token(token) {
        return Some(AuthIdentity::Master);
    }
    let rec = svc.keys().find_by_token(token)?;
    let profile = svc.keys().profile_of(&rec);
    Some(AuthIdentity::Virtual {
        key_id: rec.id,
        profile: profile.name,
        permissions: profile.permissions,
        allowed_models: rec.allowed_models.clone().unwrap_or_default(),
    })
}

fn tool_result(value: Value) -> Result<CallToolResponse, ErrorData> {
    let is_error = value
        .get("error")
        .and_then(|e| e.get("status"))
        .and_then(Value::as_u64)
        .map(|s| !(200..300).contains(&s))
        .unwrap_or(false);
    let mut result = if is_error {
        CallToolResult::error(vec![rmcp::model::ContentBlock::text(value.to_string())])
    } else {
        CallToolResult::structured(value.clone())
    };
    if !is_error {
        result.structured_content = Some(value);
    }
    Ok(result.into())
}

#[tool_router]
impl DuskRouterMcp {
    #[tool(name = "duskrouter_status", description = "DuskRouter overview (REST GET /api/overview): mode, requests today, cost/savings, routers, JEV, connections. Requires `read`.")]
    async fn duskrouter_status(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_status", args).await
    }

    #[tool(name = "duskrouter_list_routers", description = "List routers (auto + named) with tiers (REST GET /api/overview routers). Requires `read`.")]
    async fn duskrouter_list_routers(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_list_routers", args).await
    }

    #[tool(name = "duskrouter_get_router", description = "Get one router by key (`auto` default) with mode/tiers. Pass {\"key\": \"auto\"|\"<slug>\"}. Requires `read`.")]
    async fn duskrouter_get_router(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_get_router", args).await
    }

    #[tool(name = "duskrouter_set_router", description = "Set router tiers/mode through the REST config merge (REST PUT /api/config). Pass {\"router\": {...config patch...}} or a bare patch. Requires `edit_routing`; virtual keys may not touch URL/secret fields (403).")]
    async fn duskrouter_set_router(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_set_router", args).await
    }

    #[tool(name = "duskrouter_list_connections", description = "List connections/providers with configured/keyHint only, never key values (REST GET /api/providers). Requires `read`.")]
    async fn duskrouter_list_connections(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_list_connections", args).await
    }

    #[tool(name = "duskrouter_set_connection", description = "Create/update a connection (REST POST/PUT /api/providers). Pass {\"id\"?: ..., \"type\", \"name\", \"baseUrl\", \"apiKey\"?}. Requires `edit_routing`; URL/secret changes are master/GUI-only (403 for virtual keys).")]
    async fn duskrouter_set_connection(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_set_connection", args).await
    }

    #[tool(name = "duskrouter_test_connection", description = "Test a connection (REST POST /api/providers/{id}/test): live minimal models probe with cause-specific hints. Pass {\"id\": ...}. Requires `run_tests`.")]
    async fn duskrouter_test_connection(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_test_connection", args).await
    }

    #[tool(name = "duskrouter_search_models", description = "Search the model catalog paged/filtered (REST GET /api/catalog?q=&conn=&limit=). Pass {\"q\"?, \"conn\"?, \"limit\"?}. Requires `read`.")]
    async fn duskrouter_search_models(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_search_models", args).await
    }

    #[tool(name = "duskrouter_dry_run", description = "Dry-run routing without an LLM/upstream call (REST POST /api/dry-run): {routerKey, text, liveJudge?, sessionId?, nowMs?}. Requires `run_tests`.")]
    async fn duskrouter_dry_run(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_dry_run", args).await
    }

    #[tool(name = "duskrouter_get_decisions", description = "List recent routing decisions keyset-paginated (REST GET /api/decisions). Pass {router?, tier?, model?, status?, limit?, cursor?}. Requires `read`.")]
    async fn duskrouter_get_decisions(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_get_decisions", args).await
    }

    #[tool(name = "duskrouter_jev_status", description = "JEV judge status: reachable, model, median/p95 latency, in-flight, last error (REST GET /api/jev/status). Requires `read`.")]
    async fn duskrouter_jev_status(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_jev_status", args).await
    }

    #[tool(name = "duskrouter_jev_test", description = "Fixed-sample JEV test, cache-bypassed (REST POST /api/jev/test). Requires `run_tests`.")]
    async fn duskrouter_jev_test(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_jev_test", args).await
    }

    #[tool(name = "duskrouter_get_config", description = "Get sanitized merged config + revision/generation (REST GET /api/config). Requires `read`.")]
    async fn duskrouter_get_config(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_get_config", args).await
    }

    #[tool(name = "duskrouter_set_config", description = "Merge a config patch with generation check (REST PUT /api/config). Pass the patch object (optionally with \"revision\"). Requires `edit_routing`; URL/secret fields are master/GUI-only (403).")]
    async fn duskrouter_set_config(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_set_config", args).await
    }

    #[tool(name = "duskrouter_get_efficiency", description = "Efficiency cost-per-clean suggestions (REST GET /api/efficiency/suggestions): {router?, role?, tier?, type?, candidate?}. Requires `read`.")]
    async fn duskrouter_get_efficiency(&self, ctx: RequestContext<RoleServer>, Parameters(args): Parameters<Map<String, Value>>) -> Result<CallToolResponse, ErrorData> {
        self.run(ctx, "duskrouter_get_efficiency", args).await
    }
}

#[tool_handler]
impl ServerHandler for DuskRouterMcp {
    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        rmcp::handler::server::common::reject_cursor(request.as_ref())?;
        let identity = self.identity(&context);
        let tools: Vec<_> = Self::tool_router()
            .list_all()
            .into_iter()
            .filter(|t| self.allowed(identity.as_ref(), &t.name))
            .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.to_string();
        if !TOOL_NAMES.contains(&name.as_str()) {
            return Err(ErrorData::invalid_params(format!("unknown tool `{name}`"), None));
        }
        // Permission re-check (list hiding is not enforcement). Tool
        // fns also gate via `run`; this keeps the error at the
        // protocol layer for direct callers bypassing the list.
        let identity = self.identity(&context);
        if !self.allowed(identity.as_ref(), &name) {
            return Err(Self::denied(&name));
        }
        let tcc = ToolCallContext::new(self, request, context);
        Self::tool_router().call(tcc).await
    }
}

/// Mount `/mcp` Streamable HTTP. Parent (`lib.rs`) merges this router
/// and layers the same Bearer auth REST uses (401
/// `x-should-retry:false` without a key); allowed hosts are never
/// disabled in the production path.
pub fn mcp_router(state: crate::AppState) -> axum::Router {
    let state = state.clone();
    // Tunnel hosts come from the SAME config list /v1 uses
    // (`duskrouter.publicHost` + loopback), so a Cloudflare tunnel
    // hostname works on /mcp exactly like on /v1 (never disabled).
    let hosts = crate::proxy::allowed_hosts(&state.config_value());
    // Pin transport options explicitly (rmcp defaults today: no
    // Origin enforcement, 15 s keepalive, 3 s SSE retry). The
    // axum layer in lib.rs still enforces Origin first; this is
    // defense in depth at the rmcp layer.
    let mut transport = StreamableHttpServerConfig::default()
        .with_allowed_hosts(hosts)
        .with_sse_keep_alive(Some(std::time::Duration::from_secs(15)))
        .with_sse_retry(Some(std::time::Duration::from_secs(3)));
    if let Some(public_host) = state
        .config_value()
        .pointer("/duskrouter/publicHost")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        transport = transport.with_allowed_origins(vec![format!("https://{public_host}")]);
    }
    let service = StreamableHttpService::<DuskRouterMcp, LocalSessionManager>::new(
        move || Ok(DuskRouterMcp::new(state.clone())),
        Arc::new(LocalSessionManager::default()),
        transport,
    );
    axum::Router::new().route_service("/mcp", service)
}

/// stdio entrypoint (`duskrouter mcp-stdio`): same handlers over
/// `transport::io::stdio()`. Identity from `DUSKROUTER_API_KEY`;
/// runs until stdin closes.
pub async fn run_stdio(state: crate::AppState) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let service = DuskRouterMcp::new_stdio(state);
    let (stdin, stdout) = rmcp::transport::io::stdio();
    let running = service.serve((stdin, stdout)).await?;
    running.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::CallToolRequestParams;
    use rmcp::service::ClientServiceExt as _;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use rmcp::transport::StreamableHttpClientTransport;

    fn test_state() -> (tempfile::TempDir, crate::AppState, String) {
        let dir = tempfile::TempDir::new().unwrap();
        let state = crate::AppState::new().with_data_dir(dir.path().to_path_buf());
        let svc = state.auth_service().unwrap();
        let token = std::fs::read_to_string(dir.path().join("setup-token")).unwrap();
        let master = svc.bootstrap(token.trim(), "admin", "test-password-123").unwrap();
        (dir, state, master)
    }

    fn make_key(state: &crate::AppState, profile: &str) -> String {
        let svc = state.auth_service().unwrap();
        // Key names are unique per store; vary the name per call.
        let name = format!(
            "mcp-test-{profile}-{}",
            svc.keys().list_keys().map(|v| v.len()).unwrap_or(0)
        );
        let (_rec, plain) = svc
            .keys()
            .create_key(&name, profile, None, None, "daily", "api")
            .unwrap();
        plain
    }

    /// Real rmcp client over Streamable HTTP against `mcp_router`
    /// mounted in a test axum app. The harness layer stands in for
    /// the lib.rs bearer middleware: it sets the identity extension
    /// that middleware would set (here: from the Bearer token).
    async fn spawn_mcp(state: crate::AppState) -> (String, tokio::task::JoinHandle<()>) {
        let app = axum::Router::new()
            .merge(mcp_router(state.clone()))
            .layer(axum::middleware::from_fn_with_state(
                state,
                |axum::extract::State(st): axum::extract::State<crate::AppState>,
                 mut req: Request<Body>,
                 next: axum::middleware::Next| async move {
                    // Stand-in for lib.rs bearer auth middleware
                    // (mirrors auth::bearer_token: trim both sides).
                    let token = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().strip_prefix("Bearer "))
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(str::to_string);
                    let identity = token.as_deref().and_then(|token| {
                        let svc = st.auth_service()?;
                        if svc.verify_master_token(token) {
                            Some(AuthIdentity::Master)
                        } else {
                            let rec = svc.keys().find_by_token(token)?;
                            let profile = svc.keys().profile_of(&rec);
                            Some(AuthIdentity::Virtual {
                                key_id: rec.id,
                                profile: profile.name,
                                permissions: profile.permissions,
                                allowed_models: rec.allowed_models.clone().unwrap_or_default(),
                            })
                        }
                    });
                    if let Some(identity) = identity {
                        req.extensions_mut().insert(identity);
                    }
                    next.run(req).await
                },
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        (format!("http://{addr}/mcp"), handle)
    }

    async fn connect(uri: &str, token: &str) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
        // `auth_header` is fed to reqwest `bearer_auth`, which adds
        // the `Bearer ` scheme itself — pass the raw token.
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(uri.to_string()).auth_header(token),
        );
        ().serve(transport).await.expect("client initialize")
    }

    #[test]
    fn tool_names_exact_15() {
        let router = DuskRouterMcp::tool_router();
        let names: Vec<String> = router.list_all().iter().map(|t| t.name.to_string()).collect();
        assert_eq!(names.len(), 15, "exactly 15 tools: {names:?}");
        let mut sorted = names.clone();
        sorted.sort();
        let mut expected: Vec<String> = TOOL_NAMES.iter().map(|s| s.to_string()).collect();
        expected.sort();
        assert_eq!(sorted, expected);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_tools_list_15_permission_filtered() {
        let (_dir, state, master) = test_state();
        state.set_config_value(json!({"duskrouter": {"connections": {}}}));
        let (uri, handle) = spawn_mcp(state.clone()).await;

        // Master key lists exactly 15.
        let client = connect(&uri, &master).await;
        let names: Vec<String> = client
            .list_all_tools()
            .await
            .expect("list tools")
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(names.len(), 15, "master lists exactly 15: {names:?}");
        client.cancel();

        // Chat-profile key lists none.
        let chat_key = make_key(&state, "Chat");
        let client = connect(&uri, &chat_key).await;
        let tools = client.list_all_tools().await.expect("chat list");
        assert!(tools.is_empty(), "Chat lists none, got {}", tools.len());
        client.cancel();

        // Viewer key lists only the read-only subset.
        let viewer_key = make_key(&state, "Viewer");
        let client = connect(&uri, &viewer_key).await;
        let vnames: Vec<String> = client
            .list_all_tools()
            .await
            .expect("viewer list")
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        assert!(!vnames.is_empty() && vnames.len() < 15, "Viewer subset: {vnames:?}");
        for n in &vnames {
            assert_eq!(
                keys::mcp_tool_permission(n),
                Some(keys::PERM_READ),
                "Viewer tool {n} must be read-only"
            );
        }
        let read_tools: Vec<&str> = TOOL_NAMES
            .iter()
            .filter(|t| keys::mcp_tool_permission(t) == Some(keys::PERM_READ))
            .copied()
            .collect();
        assert_eq!(vnames.len(), read_tools.len(), "Viewer == read subset {read_tools:?}, got {vnames:?}");
        client.cancel();

        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_list_connections_returns_rest_rows() {
        let (_dir, state, master) = test_state();
        state.set_config_value(json!({
            "duskrouter": {"connections": {
                "prov-a": {"type": "openai-compat", "name": "Provider A", "baseUrl": "http://127.0.0.1:9/v1"}
            }}
        }));
        let (uri, handle) = spawn_mcp(state.clone()).await;
        let client = connect(&uri, &master).await;
        let result = client
            .call_tool(
                CallToolRequestParams::new("duskrouter_list_connections")
                    .with_arguments(json!({}).as_object().cloned().unwrap()),
            )
            .await
            .expect("call list_connections");
        assert_eq!(result.is_error, Some(false));
        let structured = result.structured_content.expect("structured content");
        let providers = structured.get("providers").and_then(Value::as_array).expect("providers array");
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0]["id"], "prov-a");
        assert!(!structured.to_string().contains("sk-"), "no secret leaked: {structured}");
        client.cancel();
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_set_config_edit_routing_gate() {
        let (_dir, state, _master) = test_state();
        state.set_config_value(json!({"duskrouter": {"jevUrl": "http://127.0.0.1:9/v1/systemone"}}));
        let (uri, handle) = spawn_mcp(state.clone()).await;

        // Viewer (read-only) calling a write tool: permission denied.
        let viewer_key = make_key(&state, "Viewer");
        let client = connect(&uri, &viewer_key).await;
        let err = client
            .call_tool(
                CallToolRequestParams::new("duskrouter_set_config")
                    .with_arguments(json!({"auto": {"mode": "enforce"}}).as_object().cloned().unwrap()),
            )
            .await
            .expect_err("viewer must not write");
        assert!(
            err.to_string().contains("403") || err.to_string().contains("does not hold"),
            "403-shaped: {err}"
        );
        client.cancel();

        // Edit-routing virtual key touching a URL field: REST 403
        // shape survives as is_error text.
        let admin_key = make_key(&state, "Admin");
        let client = connect(&uri, &admin_key).await;
        let result = client
            .call_tool(
                CallToolRequestParams::new("duskrouter_set_config")
                    .with_arguments(
                        json!({"duskrouter": {"jevUrl": "http://127.0.0.1:9999/v1/systemone"}})
                            .as_object()
                            .cloned()
                            .unwrap(),
                    ),
            )
            .await
            .expect("call set_config");
        assert_eq!(result.is_error, Some(true), "secret-field write must 403: {result:?}");
        client.cancel();

        handle.abort();
    }
}
