//! Plan Task 11: Anthropic translator (OpenAI Messages ↔ Anthropic Messages).
//!
//! The one sanctioned cross-protocol translation path (decisions §28): OpenAI
//! chat-completions client bodies → Anthropic native `/v1/messages` for
//! `AnthropicMessages` targets, and Anthropic responses/SSE back to OpenAI
//! `chat.completion` / chat chunk streams. Never translates Responses.

use std::collections::{HashMap, VecDeque};
use std::pin::Pin;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::upstream::{Candidate, UpstreamError};

/// Default Anthropic output cap when target limit is zero/unset.
const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 32_768;

/// Anthropic request body (`#[serde(flatten)] rest` keeps unknown non-OpenAI keys).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnthropicRequest {
    pub model: String,
    pub max_tokens: u64,
    pub messages: Vec<AnthropicMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<AnthropicTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<Value>,
    pub stream: bool,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnthropicMessage {
    pub role: String,
    pub content: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnthropicTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

/// OpenAI-only body keys stripped before forwarding (spec §7.9). Remaining keys
/// (sampling params and unknown non-OpenAI extras) ride in `rest` (`flatten`).
const OPENAI_ONLY_KEYS: [&str; 37] = [
    "model",
    "messages",
    "max_tokens",
    "max_completion_tokens",
    "system",
    "tools",
    "tool_choice",
    "thinking",
    "output_config",
    "stream",
    "reasoning_effort",
    "reasoning",
    "stream_options",
    "prompt_cache_key",
    "prompt_cache_retention",
    "prompt_cache_options",
    "presence_penalty",
    "frequency_penalty",
    "logit_bias",
    "logprobs",
    "top_logprobs",
    "n",
    "response_format",
    "seed",
    "parallel_tool_calls",
    "functions",
    "function_call",
    "user",
    "store",
    "modalities",
    "audio",
    "prediction",
    "web_search_options",
    "verbosity",
    "stop",
    "service_tier",
    "tool_stream",
];

/// OpenAI chat body → Anthropic Messages body (spec §7.9). Uses catalog
/// `effortMap` from `target.meta["effortMap"]` when present; for an explicit
/// catalog map parameter use [`openai_to_anthropic_with_effort_map`].
pub fn openai_to_anthropic(body: &Value, target: &Candidate) -> Value {
    openai_to_anthropic_with_effort_map(body, target, None)
}

/// Same translation, with this request's session aliases applied to the
/// `metadata.user_id` surface: a known harness id becomes its
/// UUID-shaped Claude alias (Anthropic-native here — proxy callers
/// already hold the ctx + store), an ordinary client `user` value gets
/// a stable alias from the store rather than being dropped or relayed
/// raw; with no store an unknown value is dropped.
pub fn openai_to_anthropic_aliased(
    body: &Value,
    target: &Candidate,
    aliases: &crate::session_alias::SessionAliases,
    store: Option<&crate::session_alias::SessionAliasStore>,
) -> Value {
    let mut out = openai_to_anthropic_with_effort_map(body, target, None);
    alias_metadata_user_id(&mut out, body, aliases, store);
    out
}

fn alias_metadata_user_id(
    out: &mut Value,
    body: &Value,
    aliases: &crate::session_alias::SessionAliases,
    store: Option<&crate::session_alias::SessionAliasStore>,
) {
    // R4: fall back to a client-supplied metadata.user_id when body.user
    // is absent — it rides `rest` into the output verbatim otherwise.
    let Some(user) = body
        .get("user")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            body.pointer("/metadata/user_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
    else {
        return;
    };
    // Claude surfaces take UUID-shaped aliases: prefer the
    // claude/parent-claude pairs over the ses_-shaped session/parent
    // pairs (map_value checks session first, which would put a ses_
    // alias in metadata.user_id and fingerprint the harness).
    let claude_first = if aliases.parent_claude_raw.as_deref() == Some(user) {
        aliases.parent_claude.as_deref()
    } else if aliases.claude_raw.as_deref() == Some(user) {
        aliases.claude.as_deref()
    } else if aliases.agent_raw.as_deref() == Some(user) {
        aliases.agent.as_deref()
    } else {
        None
    };
    // R5: never let a session-shape (ses_...) alias reach this surface —
    // skip map_value hits of that shape and fall through to the store's
    // UUID derivation (which itself resolves alias-shaped input).
    let not_session_shape = |a: &str| {
        !a.starts_with("ses_") && !crate::session_alias::is_session_token(a)
    };
    let owned: Option<String> = match claude_first.filter(|a| not_session_shape(a)) {
        Some(alias) => Some(alias.to_string()),
        None => aliases
            .map_value(user)
            .filter(|a| not_session_shape(a))
            .map(str::to_string)
            .or_else(|| store.map(|s| s.claude_alias_for(user))),
    };
    let Some(obj) = out.as_object_mut() else { return };
    match owned {
        Some(alias) => {
            let md = obj.entry("metadata".to_string()).or_insert_with(|| json!({}));
            if let Some(m) = md.as_object_mut() {
                m.insert("user_id".to_string(), json!(alias));
            }
        }
        None => {
            if let Some(md) = obj.get_mut("metadata").and_then(Value::as_object_mut) {
                md.remove("user_id");
            }
        }
    }
}

/// Same as [`openai_to_anthropic`], with catalog `effortMap` passed directly
/// (`Option<&HashMap>`; identity fallback `low|medium|high|xhigh`→same, `max`→`high`).
pub fn openai_to_anthropic_with_effort_map(
    body: &Value,
    target: &Candidate,
    effort_map: Option<&HashMap<String, String>>,
) -> Value {
    let model_limit = if target.max_output_tokens > 0 {
        target.max_output_tokens
    } else {
        DEFAULT_MAX_OUTPUT_TOKENS
    };
    let requested = body
        .get("max_completion_tokens")
        .or_else(|| body.get("max_tokens"))
        .and_then(Value::as_u64);
    let cap = requested.map_or(model_limit, |r| r.min(model_limit)).max(1);

    let mut system_blocks: Vec<Value> = Vec::new();
    let mut system_from_blocks = false;
    if let Some(sys) = body.get("system") {
        collect_system(sys, &mut system_blocks, &mut system_from_blocks);
    }

    let mut out_msgs: Vec<AnthropicMessage> = Vec::new();
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            let role_in = msg.get("role").and_then(Value::as_str).unwrap_or("user");
            if role_in == "system" || role_in == "developer" {
                if let Some(c) = msg.get("content") {
                    collect_system(c, &mut system_blocks, &mut system_from_blocks);
                }
                continue;
            }
            let role = if role_in == "assistant" { "assistant" } else { "user" };
            let mut blocks: Vec<Value> = Vec::new();
            if role_in == "tool" {
                blocks.push(tool_result_block(msg));
            } else {
                if let Some(c) = msg.get("content") {
                    content_to_blocks(c, &mut blocks);
                }
                if role == "assistant" {
                    if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
                        for (i, tc) in tcs.iter().enumerate() {
                            blocks.push(tool_use_block(tc, i));
                        }
                    }
                }
            }
            if blocks.is_empty() {
                continue;
            }
            if let Some(last) = out_msgs.last_mut().filter(|m| m.role == role) {
                last.content.extend(blocks);
            } else {
                out_msgs.push(AnthropicMessage { role: role.to_string(), content: blocks });
            }
        }
    }

    let system = if system_blocks.is_empty() {
        None
    } else if system_from_blocks {
        Some(Value::Array(system_blocks))
    } else {
        Some(json!(system_blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n\n")))
    };

    let tools = body
        .get("tools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    let f = t.get("function").unwrap_or(t);
                    let name = f.get("name").and_then(Value::as_str).unwrap_or("");
                    if name.is_empty() {
                        return None;
                    }
                    let input_schema = match f.get("parameters") {
                        Some(v @ Value::Object(_)) => v.clone(),
                        _ => json!({"type": "object", "properties": {}}),
                    };
                    let mut rest = Map::new();
                    if let Some(cc) = f.get("cache_control").or_else(|| t.get("cache_control")) {
                        if !cc.is_null() {
                            rest.insert("cache_control".into(), cc.clone());
                        }
                    }
                    Some(AnthropicTool {
                        name: name.to_string(),
                        description: f
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        input_schema,
                        rest,
                    })
                })
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty());

    let tool_choice = body.get("tool_choice").and_then(|tc| map_tool_choice(tc, body));

    // Effort / thinking (spec §7.9, decisions §84, plan Task 11):
    // gated on supports_reasoning && supports_effort_param; `reasoning_effort` stripped always.
    let mut thinking = None;
    let mut output_config = None;
    if target.supports_reasoning && target.supports_effort_param {
        if let Some(raw) = requested_effort(body, target).filter(|e| *e != "none") {
            let mapped = map_effort(raw, target, effort_map);
            if meta_flag(&target.meta, "supports_output_config_effort", "supportsOutputConfigEffort") {
                // output_config.effort replaces thinking on models that support it.
                let mut oc = body
                    .get("output_config")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                oc.insert("effort".into(), json!(mapped));
                output_config = Some(Value::Object(oc));
            } else if let Some(b) = thinking_budget(&mapped, raw, cap, target) {
                thinking = Some(json!({"type": "enabled", "budget_tokens": b}));
            }
        }
    }

    let mut rest: Map<String, Value> = body
        .as_object()
        .map(|o| {
            o.iter()
                .filter(|(k, v)| !OPENAI_ONLY_KEYS.contains(&k.as_str()) && !v.is_null())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();

    if let Some(stop) = body.get("stop") {
        let seq: Vec<&str> = match stop {
            Value::String(s) if !s.is_empty() => vec![s.as_str()],
            Value::Array(a) => a.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).collect(),
            _ => Vec::new(),
        };
        if !seq.is_empty() {
            rest.insert("stop_sequences".into(), json!(seq));
        }
    }
    if let Some(u) = body.get("user").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        let md = rest.entry("metadata".to_string()).or_insert_with(|| json!({}));
        if let Some(m) = md.as_object_mut() {
            m.entry("user_id".to_string()).or_insert_with(|| json!(u));
        }
    }

    let req = AnthropicRequest {
        model: target.r.model.clone(),
        max_tokens: cap,
        messages: out_msgs,
        system,
        tools,
        tool_choice,
        thinking,
        output_config,
        stream: body.get("stream").and_then(Value::as_bool).unwrap_or(false),
        rest,
    };
    serde_json::to_value(req).unwrap_or_else(|_| Value::Null)
}

fn meta_flag(meta: &Map<String, Value>, snake: &str, camel: &str) -> bool {
    meta.get(snake)
        .or_else(|| meta.get(camel))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn requested_effort<'a>(body: &'a Value, target: &'a Candidate) -> Option<&'a str> {
    let non_empty = |s: &'a str| {
        let t = s.trim();
        (!t.is_empty() && t != "default").then_some(t)
    };
    target
        .r
        .variant
        .as_deref()
        .and_then(non_empty)
        .or_else(|| body.get("reasoning_effort").and_then(Value::as_str).and_then(non_empty))
        .or_else(|| {
            body.get("reasoning")
                .and_then(|r| r.get("effort"))
                .and_then(Value::as_str)
                .and_then(non_empty)
        })
}

/// Applies a non-default tier effort variant (`model#effort`) to a native
/// Anthropic `/v1/messages` request body: overrides any harness/device
/// `reasoning_effort` / `reasoning.effort`, preferring `output_config.effort`
/// on models that support it and falling back to a thinking budget. Also
/// runs before OpenAI→Anthropic translation, which recomputes the same
/// fields idempotently from the same variant.
pub(crate) fn apply_native_effort_override(body: &mut Value, target: &Candidate, variant: &str) {
    let raw = variant.trim();
    if raw.is_empty() || raw == "default" {
        return;
    }
    let mapped = map_effort(raw, target, None);
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    obj.remove("reasoning_effort");
    let mut reasoning_empty = false;
    if let Some(r) = obj.get_mut("reasoning").and_then(Value::as_object_mut) {
        r.remove("effort");
        reasoning_empty = r.is_empty();
    }
    if reasoning_empty {
        obj.remove("reasoning");
    }
    if meta_flag(&target.meta, "supports_output_config_effort", "supportsOutputConfigEffort") {
        let mut oc = obj
            .get("output_config")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        oc.insert("effort".into(), json!(mapped));
        obj.insert("output_config".into(), Value::Object(oc));
        // output_config.effort replaces thinking; a leftover client
        // thinking object can 400 on newer models.
        obj.remove("thinking");
        return;
    }
    let model_limit = if target.max_output_tokens > 0 {
        target.max_output_tokens
    } else {
        DEFAULT_MAX_OUTPUT_TOKENS
    };
    let requested = obj
        .get("max_tokens")
        .and_then(Value::as_u64)
        .or_else(|| obj.get("max_completion_tokens").and_then(Value::as_u64));
    let cap = requested.map_or(model_limit, |r| r.min(model_limit)).max(1);
    if let Some(b) = thinking_budget(&mapped, raw, cap, target) {
        obj.insert("thinking".into(), json!({"type": "enabled", "budget_tokens": b}));
    }
}

pub(crate) fn map_effort(raw: &str, target: &Candidate, explicit_map: Option<&HashMap<String, String>>) -> String {
    if let Some(map) = explicit_map {
        if let Some(m) = map.get(raw).map(String::as_str).filter(|s| !s.is_empty()) {
            return m.to_string();
        }
    } else if let Some(m) = target
        .meta
        .get("effortMap")
        .and_then(Value::as_object)
        .and_then(|o| o.get(raw))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return m.to_string();
    }
    match raw {
        "low" => "low",
        "medium" => "medium",
        "high" => "high",
        "xhigh" => "xhigh",
        "max" => "high",
        other => other,
    }
    .to_string()
}

/// Budget rule (spec §7.9 + plan Task 11, pinned in T17 test comment):
/// base B = catalog override else `low` 4000 / `medium` 10000 / `high` 24000 /
/// `xhigh` 48000 (`max` already mapped to `high`, default 24000); clamp
/// `B = min(B, cap - 1024)` iff `cap - 1024 >= 1024` (`cap >= 2048`), then
/// `B = min(B, cap - 1)`; emit iff `B >= 1024` so `1024 <= B < max_tokens`.
fn thinking_budget(mapped: &str, raw: &str, cap: u64, target: &Candidate) -> Option<u64> {
    let override_b = ["thinkingBudgets", "thinking_budgets"]
        .iter()
        .filter_map(|k| target.meta.get(*k).and_then(Value::as_object))
        .find_map(|m| m.get(raw).or_else(|| m.get(mapped)).and_then(Value::as_u64))
        .or_else(|| {
            target
                .meta
                .get("budgetTokens")
                .or_else(|| target.meta.get("budget_tokens"))
                .and_then(Value::as_u64)
        });
    let base = override_b.unwrap_or_else(|| match mapped {
        "low" => 4_000,
        "medium" => 10_000,
        "xhigh" => 48_000,
        _ => 24_000, // high (and mapped max -> high, plus unknown fallback)
    });
    let b = if cap >= 2_048 { base.min(cap - 1_024) } else { base }.min(cap.saturating_sub(1));
    (b >= 1_024).then_some(b)
}

fn collect_system(content: &Value, blocks: &mut Vec<Value>, from_blocks: &mut bool) {
    match content {
        Value::String(s) => push_text_block(blocks, s, None),
        Value::Array(parts) => {
            *from_blocks = true;
            for p in parts {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    push_text_block(blocks, t, Some(p));
                }
            }
        }
        _ => {}
    }
}

fn push_text_block(blocks: &mut Vec<Value>, text: &str, src: Option<&Value>) {
    if text.is_empty() {
        return;
    }
    let mut b = Map::new();
    b.insert("type".into(), json!("text"));
    b.insert("text".into(), json!(text));
    if let Some(cc) = src.and_then(|s| s.get("cache_control")).filter(|v| !v.is_null()) {
        b.insert("cache_control".into(), cc.clone());
    }
    blocks.push(Value::Object(b));
}

fn image_block(url: &str) -> Option<Value> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    if let Some(rest) = url.strip_prefix("data:") {
        let (header, data) = rest.split_once(',').unwrap_or((rest, ""));
        let media_type = header
            .split(';')
            .next()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or("image/png");
        Some(json!({
            "type": "image",
            "source": {"type": "base64", "media_type": media_type, "data": data}
        }))
    } else {
        // URL source — never fetched by the router.
        Some(json!({
            "type": "image",
            "source": {"type": "url", "url": url}
        }))
    }
}

fn document_block(part: &Value) -> Option<Value> {
    let file = part.get("file").unwrap_or(part);
    let filename = file
        .get("filename")
        .and_then(Value::as_str)
        .or_else(|| part.get("filename").and_then(Value::as_str))
        .unwrap_or("");
    let raw = file
        .get("file_data")
        .and_then(Value::as_str)
        .or_else(|| file.get("url").and_then(Value::as_str))
        .or_else(|| part.get("file_data").and_then(Value::as_str))
        .or_else(|| part.get("url").and_then(Value::as_str))
        .unwrap_or("");
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let source = if let Some(rest) = trimmed.strip_prefix("data:") {
        let (header, data) = rest.split_once(',').unwrap_or((rest, ""));
        let media_type = header
            .split(';')
            .next()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or("");
        if media_type != "application/pdf" || data.trim().is_empty() {
            return None;
        }
        json!({"type": "base64", "media_type": media_type, "data": data})
    } else {
        // URL source — never fetched by the router.
        json!({"type": "url", "url": trimmed})
    };
    let mut block = Map::new();
    block.insert("type".into(), json!("document"));
    block.insert("source".into(), source);
    if !filename.is_empty() {
        let title: String = filename.chars().take(500).collect();
        if !title.is_empty() {
            block.insert("title".into(), json!(title));
        }
    }
    Some(Value::Object(block))
}

fn content_to_blocks(content: &Value, blocks: &mut Vec<Value>) {
    match content {
        Value::String(s) => push_text_block(blocks, s, None),
        Value::Array(parts) => {
            for p in parts {
                let ty = p.get("type").and_then(Value::as_str).unwrap_or("");
                match ty {
                    "text" | "input_text" => {
                        push_text_block(blocks, p.get("text").and_then(Value::as_str).unwrap_or(""), Some(p));
                    }
                    "image_url" | "input_image" => {
                        let img = p.get("image_url").unwrap_or(&Value::Null);
                        let url = img
                            .as_str()
                            .or_else(|| img.get("url").and_then(Value::as_str))
                            .or_else(|| p.get("url").and_then(Value::as_str));
                        if let Some(u) = url.and_then(image_block) {
                            blocks.push(u);
                        }
                    }
                    "file" | "input_file" => {
                        if let Some(d) = document_block(p) {
                            blocks.push(d);
                        }
                    }
                    "document" if p.get("source").is_none() => {
                        if let Some(d) = document_block(p) {
                            blocks.push(d);
                        }
                    }
                    "image" | "tool_use" | "tool_result" => blocks.push(p.clone()),
                    "document" => blocks.push(p.clone()),
                    "" if p.get("text").is_some() => {
                        push_text_block(blocks, p.get("text").and_then(Value::as_str).unwrap_or(""), Some(p));
                    }
                    _ if p.is_object() => blocks.push(p.clone()),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn tool_use_block(tc: &Value, idx: usize) -> Value {
    let f = tc.get("function").unwrap_or(tc);
    let id = tc
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("toolu_{idx}"));
    let name = f.get("name").and_then(Value::as_str).unwrap_or("");
    let input = match f.get("arguments") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
        Some(v @ Value::Object(_)) => v.clone(),
        _ => json!({}),
    };
    json!({"type": "tool_use", "id": id, "name": name, "input": input})
}

fn tool_result_block(msg: &Value) -> Value {
    let tool_use_id = msg
        .get("tool_call_id")
        .or_else(|| msg.get("tool_use_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let content_val = msg.get("content").unwrap_or(&Value::Null);
    let content = match content_val {
        Value::String(s) => Value::String(s.clone()),
        Value::Array(_) => {
            let mut blocks = Vec::new();
            content_to_blocks(content_val, &mut blocks);
            if blocks.is_empty() { json!("") } else { Value::Array(blocks) }
        }
        _ => json!(""),
    };
    let part_error = content_val
        .as_array()
        .map(|a| a.iter().any(|p| p.get("is_error").and_then(Value::as_bool) == Some(true)))
        .unwrap_or(false);
    let is_error = msg.get("is_error").and_then(Value::as_bool).unwrap_or(false)
        || msg.get("isError").and_then(Value::as_bool).unwrap_or(false)
        || msg.get("resultType").and_then(Value::as_str) == Some("error")
        || part_error;
    let mut b = Map::new();
    b.insert("type".into(), json!("tool_result"));
    b.insert("tool_use_id".into(), json!(tool_use_id));
    b.insert("content".into(), content);
    if is_error {
        b.insert("is_error".into(), json!(true));
    }
    Value::Object(b)
}

/// Rejection codes for [`validate_document_audio`].
pub const UNSUPPORTED_AUDIO_CODE: &str = "unsupported_audio";
pub const UNSUPPORTED_DOCUMENT_CODE: &str = "unsupported_document";

/// Pure validator: `Some((code, message))` when an OpenAI-chat body carries
/// audio input or an unconvertible document for a Claude target. Scans
/// user/assistant/tool message content parts (tool_result contents ride in
/// `content_to_blocks`, so scanning `content` covers them).
pub fn validate_document_audio(body: &Value) -> Option<(&'static str, &'static str)> {
    let messages = body.get("messages").and_then(Value::as_array)?;
    for msg in messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if !matches!(role, "user" | "assistant" | "tool") {
            continue;
        }
        let Some(parts) = msg.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part in parts {
            let ty = part.get("type").and_then(Value::as_str).unwrap_or("");
            match ty {
                "input_audio" | "audio" => {
                    let has_data = part
                        .get("input_audio")
                        .and_then(|a| a.get("data"))
                        .filter(|d| !d.is_null())
                        .is_some()
                        || part.get("data").filter(|d| !d.is_null()).is_some();
                    if has_data {
                        return Some((
                            UNSUPPORTED_AUDIO_CODE,
                            "audio input is not supported for Claude models",
                        ));
                    }
                }
                "file" | "input_file" => {
                    let file = part.get("file").unwrap_or(part);
                    if file
                        .get("file_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .is_some()
                    {
                        return Some((
                            UNSUPPORTED_DOCUMENT_CODE,
                            "document file_id references are not supported for Claude models; send inline PDF data or a URL",
                        ));
                    }
                    let raw = file
                        .get("file_data")
                        .and_then(Value::as_str)
                        .or_else(|| file.get("url").and_then(Value::as_str))
                        .or_else(|| part.get("file_data").and_then(Value::as_str))
                        .or_else(|| part.get("url").and_then(Value::as_str))
                        .unwrap_or("");
                    if let Some(reject) = document_payload_rejection(raw) {
                        return Some(reject);
                    }
                }
                "document" if part.get("source").is_none() => {
                    let raw = part
                        .get("file_data")
                        .and_then(Value::as_str)
                        .or_else(|| part.get("url").and_then(Value::as_str))
                        .unwrap_or("");
                    if let Some(reject) = document_payload_rejection(raw) {
                        return Some(reject);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

fn document_payload_rejection(raw: &str) -> Option<(&'static str, &'static str)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some((
            UNSUPPORTED_DOCUMENT_CODE,
            "document payload is empty",
        ));
    }
    if let Some(rest) = trimmed.strip_prefix("data:") {
        let (header, data) = rest.split_once(',').unwrap_or((rest, ""));
        let media_type = header
            .split(';')
            .next()
            .map(str::trim)
            .unwrap_or("");
        if data.trim().is_empty() {
            return Some((UNSUPPORTED_DOCUMENT_CODE, "document payload is empty"));
        }
        if media_type == "text/plain" {
            return Some((
                UNSUPPORTED_DOCUMENT_CODE,
                "text documents via file parts are not supported for Claude models; PDF documents are supported",
            ));
        }
        if media_type != "application/pdf" {
            return Some((
                UNSUPPORTED_DOCUMENT_CODE,
                "only PDF documents are supported for Claude models",
            ));
        }
    }
    None
}

fn map_tool_choice(tc: &Value, body: &Value) -> Option<Value> {
    let mut mapped = match tc {
        Value::String(s) => match s.as_str() {
            "auto" => json!({"type": "auto"}),
            "required" | "any" => json!({"type": "any"}),
            "none" => json!({"type": "none"}),
            _ => return None,
        },
        Value::Object(o) => match o.get("type").and_then(Value::as_str).unwrap_or("") {
            "function" => {
                let name = o
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .or_else(|| o.get("name").and_then(Value::as_str))?;
                json!({"type": "tool", "name": name})
            }
            "tool" => {
                let name = o.get("name").and_then(Value::as_str)?;
                json!({"type": "tool", "name": name})
            }
            "auto" => json!({"type": "auto"}),
            "any" | "required" => json!({"type": "any"}),
            "none" => json!({"type": "none"}),
            _ => return None,
        },
        _ => return None,
    };
    if body.get("parallel_tool_calls").and_then(Value::as_bool) == Some(false) {
        if let Some(m) = mapped.as_object_mut() {
            m.insert("disable_parallel_tool_use".into(), json!(true));
        }
    }
    Some(mapped)
}

/// Anthropic non-stream `message` response → OpenAI `chat.completion`.
pub fn anthropic_response_to_openai(response: &Value) -> Value {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    if let Some(blocks) = response.get("content").and_then(Value::as_array) {
        for block in blocks {
            match block.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        text.push_str(t);
                    }
                }
                "thinking" => {
                    if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                        reasoning.push_str(t);
                    }
                }
                "tool_use" => {
                    let id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("call_{}", tool_calls.len()));
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                    let input = block.get("input").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!({}));
                    let args = serde_json::to_string(&input).unwrap_or_else(|_| "{}".into());
                    tool_calls.push(json!({
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": args}
                    }));
                }
                _ => {}
            }
        }
    }
    let mut message = json!({
        "role": "assistant",
        "content": if text.is_empty() { Value::Null } else { json!(text) },
    });
    if !reasoning.is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(tool_calls);
    }
    let finish_reason = finish_reason_from_anthropic(
        response.get("stop_reason").and_then(Value::as_str),
        message.get("tool_calls").is_some(),
    );
    json!({
        "id": response.get("id").and_then(Value::as_str).unwrap_or(""),
        "object": "chat.completion",
        "created": response.get("created").and_then(Value::as_i64).unwrap_or_else(|| chrono::Utc::now().timestamp()),
        "model": response.get("model").and_then(Value::as_str).unwrap_or(""),
        "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}],
        "usage": normalize_anthropic_usage(response.get("usage").unwrap_or(&Value::Null)),
    })
}

fn finish_reason_from_anthropic(stop: Option<&str>, has_tools: bool) -> &'static str {
    match stop.unwrap_or("") {
        "end_turn" | "stop_sequence" => "stop",
        "max_tokens" => "length",
        "tool_use" => "tool_calls",
        "refusal" => "content_filter",
        _ => if has_tools { "tool_calls" } else { "stop" },
    }
}

/// Anthropic `usage` → OpenAI `usage` (spec §8.3: prompt = input + cache_read +
/// cache_creation, uncached = input, `cached_tokens` from `cache_read_input_tokens`).
pub fn normalize_anthropic_usage(usage: &Value) -> Value {
    let get = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
    let anthropic = usage.get("input_tokens").is_some() || usage.get("output_tokens").is_some();
    let cached = if anthropic {
        get("cache_read_input_tokens")
    } else {
        get("cached_tokens").max(
            usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        )
    };
    let (prompt, completion) = if anthropic {
        (get("input_tokens") + get("cache_read_input_tokens") + get("cache_creation_input_tokens"), get("output_tokens"))
    } else {
        (get("prompt_tokens"), get("completion_tokens"))
    };
    let write = if anthropic {
        get("cache_creation_input_tokens")
    } else {
        get("cache_write_tokens")
    };
    let mut details = Map::new();
    details.insert("cached_tokens".into(), json!(cached));
    if write > 0 {
        details.insert("cache_write_tokens".into(), json!(write));
    }
    let mut out = json!({
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "total_tokens": prompt + completion,
        "cached_tokens": cached,
        "prompt_tokens_details": Value::Object(details),
    });
    if write > 0 {
        out["cache_write_tokens"] = json!(write);
    }
    if let Some(cost) = usage.get("cost").and_then(Value::as_f64).filter(|c| c.is_finite() && *c >= 0.0) {
        out["cost"] = json!(cost);
    }
    out
}

struct ToolBlockState {
    tool_index: u64,
    initial_args: String,
    saw_partial: bool,
}

struct AnthropicToOpenAiState<S> {
    input: Pin<Box<S>>,
    line_buf: Vec<u8>,
    event_data: Vec<String>,
    raw_body_lines: Vec<String>,
    pending: VecDeque<Result<Bytes, UpstreamError>>,
    id: String,
    model: String,
    created: i64,
    role_sent: bool,
    saw_sse_data: bool,
    usage_acc: Map<String, Value>,
    usage_out: Option<Value>,
    stop_reason: Option<String>,
    saw_tool_use: bool,
    next_tool_index: u64,
    tools_by_block: HashMap<u64, ToolBlockState>,
    finish_sent: bool,
    usage_sent: bool,
    saw_done: bool,
    upstream_eof: bool,
    transport_err: bool,
}

impl<S> AnthropicToOpenAiState<S> {
    fn new(input: S) -> Self {
        Self {
            input: Box::pin(input),
            line_buf: Vec::new(),
            event_data: Vec::new(),
            raw_body_lines: Vec::new(),
            pending: VecDeque::new(),
            id: String::new(),
            model: String::new(),
            created: chrono::Utc::now().timestamp(),
            role_sent: false,
            saw_sse_data: false,
            usage_acc: Map::new(),
            usage_out: None,
            stop_reason: None,
            saw_tool_use: false,
            next_tool_index: 0,
            tools_by_block: HashMap::new(),
            finish_sent: false,
            usage_sent: false,
            saw_done: false,
            upstream_eof: false,
            transport_err: false,
        }
    }

    fn chunk_bytes(&self, choices: Value, usage: Option<Value>) -> Result<Bytes, UpstreamError> {
        let mut v = json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": choices,
        });
        if let Some(u) = usage {
            v["usage"] = u;
        }
        Ok(Bytes::from(format!("data: {v}\n\n")))
    }

    fn ensure_role(&mut self) {
        if !self.role_sent {
            self.role_sent = true;
            let item = self.chunk_bytes(json!([{"index": 0, "delta": {"role": "assistant"}, "finish_reason": null}]), None);
            self.pending.push_back(item);
        }
    }

    fn push_delta(&mut self, delta: Value) {
        self.ensure_role();
        let item = self.chunk_bytes(json!([{"index": 0, "delta": delta, "finish_reason": null}]), None);
        self.pending.push_back(item);
    }

    fn push_tool_delta(&mut self, tool_index: u64, value: Value) {
        let mut delta = Map::new();
        delta.insert("tool_calls".into(), json!([value_with_index(value, tool_index)]));
        self.push_delta(Value::Object(delta));
    }

    fn merge_usage(&mut self, usage: Option<&Value>) {
        let Some(obj) = usage.and_then(Value::as_object) else {
            return;
        };
        for (k, v) in obj {
            if !v.is_null() {
                self.usage_acc.insert(k.clone(), v.clone());
            }
        }
    }

    fn finalize(&mut self) {
        if self.saw_done {
            return;
        }
        // Flush any tool input that arrived only in content_block_start without partial_json.
        let mut pending_initial: Vec<(u64, String)> = self
            .tools_by_block
            .values_mut()
            .filter(|tb| !tb.saw_partial && !tb.initial_args.is_empty())
            .map(|tb| {
                let args = std::mem::take(&mut tb.initial_args);
                (tb.tool_index, args)
            })
            .collect();
        pending_initial.sort_by_key(|(idx, _)| *idx);
        for (tool_index, args) in pending_initial {
            self.push_tool_delta(tool_index, json!({"function": {"arguments": args}}));
        }

        self.ensure_role();
        if !self.finish_sent {
            self.finish_sent = true;
            let fr = finish_reason_from_anthropic(self.stop_reason.as_deref(), self.saw_tool_use);
            let item = self.chunk_bytes(json!([{"index": 0, "delta": {}, "finish_reason": fr}]), None);
            self.pending.push_back(item);
        }
        if !self.usage_sent {
            self.usage_sent = true;
            let usage = self
                .usage_out
                .clone()
                .unwrap_or_else(|| normalize_anthropic_usage(&Value::Object(self.usage_acc.clone())));
            let item = self.chunk_bytes(json!([]), Some(usage));
            self.pending.push_back(item);
        }
        self.pending.push_back(Ok(Bytes::from_static(b"data: [DONE]\n\n")));
        self.saw_done = true;
        self.upstream_eof = true;
    }

    fn handle_data(&mut self, data: &str) {
        if self.saw_done {
            return;
        }
        let data = data.trim();
        if data.is_empty() {
            return;
        }
        if data == "[DONE]" {
            self.finalize();
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return;
        };
        if v.get("type").and_then(Value::as_str) == Some("error") || v.get("error").is_some() {
            let err_body = if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
                json!({"error": e})
            } else {
                json!({"error": {"message": "anthropic upstream error", "type": "upstream_error"}})
            };
            self.pending.push_back(Ok(Bytes::from(format!("data: {err_body}\n\n"))));
            self.pending.push_back(Ok(Bytes::from_static(b"data: [DONE]\n\n")));
            self.saw_done = true;
            self.upstream_eof = true;
            return;
        }
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                if let Some(msg) = v.get("message") {
                    if let Some(id) = msg.get("id").and_then(Value::as_str) {
                        self.id = id.to_string();
                    }
                    if let Some(m) = msg.get("model").and_then(Value::as_str) {
                        self.model = m.to_string();
                    }
                    self.merge_usage(msg.get("usage"));
                }
            }
            "content_block_start" => {
                let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0);
                let cb = v.get("content_block").unwrap_or(&Value::Null);
                match cb.get("type").and_then(Value::as_str).unwrap_or("") {
                    "tool_use" => {
                        self.saw_tool_use = true;
                        let tool_index = self.next_tool_index;
                        self.next_tool_index += 1;
                        let id = cb.get("id").and_then(Value::as_str).unwrap_or("");
                        let name = cb.get("name").and_then(Value::as_str).unwrap_or("");
                        let initial_args = match cb.get("input") {
                            Some(o @ Value::Object(m)) if !m.is_empty() => {
                                serde_json::to_string(o).unwrap_or_default()
                            }
                            _ => String::new(),
                        };
                        self.tools_by_block.insert(
                            idx,
                            ToolBlockState {
                                tool_index,
                                initial_args,
                                saw_partial: false,
                            },
                        );
                        self.push_tool_delta(
                            tool_index,
                            json!({"id": id, "type": "function", "function": {"name": name, "arguments": ""}}),
                        );
                    }
                    "text" => {
                        if let Some(t) = cb.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            self.push_delta(json!({"content": t}));
                        }
                    }
                    "thinking" => {
                        if let Some(t) = cb.get("thinking").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            self.push_delta(json!({"reasoning_content": t}));
                        }
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0);
                let d = v.get("delta").unwrap_or(&Value::Null);
                match d.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => {
                        if let Some(t) = d.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            self.push_delta(json!({"content": t}));
                        }
                    }
                    "thinking_delta" => {
                        if let Some(t) = d.get("thinking").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            self.push_delta(json!({"reasoning_content": t}));
                        }
                    }
                    "input_json_delta" => {
                        if let Some(pj) = d.get("partial_json").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            let tool_index = if let Some(tb) = self.tools_by_block.get_mut(&idx) {
                                tb.saw_partial = true;
                                tb.tool_index
                            } else {
                                // Delta without preceding start: still emit in tool order.
                                let ti = self.next_tool_index;
                                self.next_tool_index += 1;
                                self.tools_by_block.insert(
                                    idx,
                                    ToolBlockState {
                                        tool_index: ti,
                                        initial_args: String::new(),
                                        saw_partial: true,
                                    },
                                );
                                ti
                            };
                            self.push_tool_delta(tool_index, json!({"function": {"arguments": pj}}));
                        }
                    }
                    _ => {} // signature_delta, citations_delta etc. never forwarded.
                }
            }
            "content_block_stop" => {
                let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(tb) = self.tools_by_block.get_mut(&idx) {
                    if !tb.saw_partial && !tb.initial_args.is_empty() {
                        let args = std::mem::take(&mut tb.initial_args);
                        let ti = tb.tool_index;
                        self.push_tool_delta(ti, json!({"function": {"arguments": args}}));
                    }
                }
            }
            "message_delta" => {
                if let Some(sr) = v
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.stop_reason = Some(sr.to_string());
                }
                self.merge_usage(v.get("usage"));
            }
            "message_stop" => self.finalize(),
            _ => {} // ping etc.
        }
    }

    fn handle_line(&mut self, line: &str) {
        if line.is_empty() {
            if !self.event_data.is_empty() {
                let data = std::mem::take(&mut self.event_data).join("\n");
                self.saw_sse_data = true;
                self.handle_data(&data);
            }
            return;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            self.event_data.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        } else if !self.saw_sse_data
            && !line.starts_with("event:")
            && !line.starts_with("id:")
            && !line.starts_with("retry:")
            && !line.starts_with(':')
        {
            // Candidate non-stream bare JSON body line (kept only until first SSE `data:`).
            self.raw_body_lines.push(line.to_string());
        }
        // event:, id:, retry:, :comment lines ignored (JSON carries its own `type`).
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        if self.saw_done {
            return;
        }
        self.line_buf.extend_from_slice(bytes);
        while let Some(pos) = self.line_buf.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = self.line_buf.drain(..=pos).collect();
            let text = String::from_utf8_lossy(&raw);
            let line = text.trim_end_matches(['\r', '\n']).to_string();
            self.handle_line(&line);
            if self.saw_done {
                self.line_buf.clear();
                self.event_data.clear();
                return;
            }
        }
    }

    fn finish_input(&mut self) {
        if self.saw_done {
            return;
        }
        if !self.line_buf.is_empty() {
            let text = String::from_utf8_lossy(&self.line_buf);
            let line = text.trim_end_matches(['\r', '\n']).to_string();
            self.line_buf.clear();
            self.handle_line(&line);
        }
        if !self.event_data.is_empty() {
            let data = std::mem::take(&mut self.event_data).join("\n");
            self.saw_sse_data = true;
            self.handle_data(&data);
        }
        if self.saw_done {
            return;
        }
        if !self.saw_sse_data && !self.raw_body_lines.is_empty() {
            // Non-stream fallback: caller fed a bare Anthropic `message` JSON body.
            let raw = self.raw_body_lines.join("\n");
            self.raw_body_lines.clear();
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if v.get("choices").is_none()
                    && (v.get("type").and_then(Value::as_str) == Some("message")
                        || v.get("content").is_some_and(Value::is_array))
                {
                    let comp = anthropic_response_to_openai(&v);
                    let choice = &comp["choices"][0];
                    let msg = &choice["message"];
                    let mut delta = Map::new();
                    if !msg["content"].is_null() {
                        delta.insert("content".into(), msg["content"].clone());
                    }
                    if let Some(r) = msg.get("reasoning_content").filter(|r| !r.is_null()) {
                        delta.insert("reasoning_content".into(), r.clone());
                    }
                    if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
                        let arr: Vec<Value> = tcs
                            .iter()
                            .enumerate()
                            .map(|(i, tc)| value_with_index(tc.clone(), i as u64))
                            .collect();
                        delta.insert("tool_calls".into(), Value::Array(arr));
                    }
                    if !delta.is_empty() {
                        self.push_delta(Value::Object(delta));
                    }
                    self.stop_reason = match choice["finish_reason"].as_str() {
                        Some("length") => Some("max_tokens".into()),
                        Some("tool_calls") => Some("tool_use".into()),
                        _ => Some("end_turn".into()),
                    };
                    self.usage_out = comp.get("usage").cloned();
                    self.finalize();
                    return;
                }
            }
        }
        self.finalize();
    }
}

fn value_with_index(mut v: Value, index: u64) -> Value {
    if let Some(m) = v.as_object_mut() {
        m.insert("index".into(), json!(index));
    }
    v
}

/// Anthropic upstream SSE byte stream (`ByteStream` items) → OpenAI
/// `chat.completion.chunk` SSE byte stream ending in `data: [DONE]`.
pub fn anthropic_chunks_to_openai<S>(
    chunks: S,
) -> impl Stream<Item = Result<Bytes, UpstreamError>> + Send
where
    S: Stream<Item = Result<Bytes, UpstreamError>> + Send + 'static,
{
    let state = AnthropicToOpenAiState::new(chunks);
    futures_util::stream::unfold(state, |mut st| async move {
        loop {
            if let Some(item) = st.pending.pop_front() {
                return Some((item, st));
            }
            if st.upstream_eof || st.transport_err {
                return None;
            }
            match st.input.next().await {
                Some(Ok(bytes)) => st.push_bytes(&bytes),
                Some(Err(e)) => {
                    st.transport_err = true;
                    st.pending.push_back(Err(e));
                }
                None => {
                    st.upstream_eof = true;
                    st.finish_input();
                    st.upstream_eof = true;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upstream::{ByteStream, Dialect};
    use autorouter_core_impl::ModelRef;

    fn anthropic_target(variant: Option<&str>) -> Candidate {
        Candidate {
            r: ModelRef {
                provider: "anthropic".into(),
                model: "claude-sonnet-test".into(),
                variant: variant.map(str::to_string),
                cost_per_1k: None,
            },
            max_output_tokens: 64_000,
            supports_vision: Some(true),
            supports_reasoning: true,
            supports_effort_param: true,
            dialect: Dialect::AnthropicMessages,
            ..Default::default()
        }
    }

    #[test]
    fn metadata_user_id_prefers_claude_uuid_alias() {
        let store = crate::session_alias::SessionAliasStore::with_salt("anthropic-alias-test");
        let raw = format!("ses_{}", "metadatauser1234");
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-opencode-session-id", raw.parse().unwrap());
        let ctx = crate::pipeline::SessionContext::from_headers(
            &headers, "auto".into(), crate::pipeline::RouterCfg::default(),
        ).with_aliases(&store);
        let target = anthropic_target(None);
        let body = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}], "user": raw, "max_tokens": 16});
        let out = openai_to_anthropic_aliased(&body, &target, &ctx.aliases, Some(&store));
        let uid = out["metadata"]["user_id"].as_str().expect("user_id present");
        assert_eq!(uid, store.claude_alias_for(&raw), "metadata.user_id is the UUID-shaped claude alias");
        assert!(!uid.starts_with("ses_"), "never the ses_ alias: {uid}");
    }

    #[test]
    fn metadata_user_id_ordinary_user_gets_stable_alias() {
        let store = crate::session_alias::SessionAliasStore::with_salt("anthropic-alias-test");
        let target = anthropic_target(None);
        let body = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}], "user": "someone@example.com", "max_tokens": 16});
        let aliases = crate::session_alias::SessionAliases::default();
        let out1 = openai_to_anthropic_aliased(&body, &target, &aliases, Some(&store));
        let out2 = openai_to_anthropic_aliased(&body, &target, &aliases, Some(&store));
        let uid1 = out1["metadata"]["user_id"].as_str().expect("ordinary user kept as alias, not dropped");
        assert_ne!(uid1, "someone@example.com", "raw ordinary user never relayed");
        assert_eq!(uid1, out2["metadata"]["user_id"].as_str().unwrap(), "stable alias");
        assert_eq!(uid1.len(), 36, "UUID-shaped on Anthropic surface: {uid1}");
    }

    #[test]
    fn metadata_only_user_id_gets_claude_uuid_alias() {
        // R4: client-supplied metadata.user_id without body.user must
        // still alias (UUID via the claude alias), not relay raw.
        let store = crate::session_alias::SessionAliasStore::with_salt("anthropic-alias-test");
        let raw = format!("ses_{}", "metadataonly1234");
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-opencode-session-id", raw.parse().unwrap());
        let ctx = crate::pipeline::SessionContext::from_headers(
            &headers, "auto".into(), crate::pipeline::RouterCfg::default(),
        ).with_aliases(&store);
        let target = anthropic_target(None);
        let body = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}], "metadata": {"user_id": raw}, "max_tokens": 16});
        let out = openai_to_anthropic_aliased(&body, &target, &ctx.aliases, Some(&store));
        let uid = out["metadata"]["user_id"].as_str().expect("user_id present");
        assert_eq!(uid, store.claude_alias_for(&raw), "metadata-only user_id becomes the UUID claude alias");
        assert_eq!(uid.len(), 36, "UUID-shaped: {uid}");
        assert!(!out.to_string().contains(&raw), "raw id never on the Anthropic wire: {out}");
    }

    #[test]
    fn alias_shaped_user_id_gets_uuid_not_ses_alias() {
        // R5: ses_-shaped input (already an alias) must resolve to the
        // UUID claude alias — via the store, and skipping a map_value
        // hit that is itself the ses_ session alias.
        let store = crate::session_alias::SessionAliasStore::with_salt("anthropic-alias-test");
        let raw = format!("ses_{}", "aliasshaped12345");
        let ses_alias = store.alias_for(&raw);
        let expected_uuid = store.claude_alias_for(&raw);
        let target = anthropic_target(None);
        // Case 1: body.user IS the ses_ alias (store resolves original).
        let body = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}], "user": ses_alias, "max_tokens": 16});
        let out = openai_to_anthropic_aliased(&body, &target, &crate::session_alias::SessionAliases::default(), Some(&store));
        let uid = out["metadata"]["user_id"].as_str().expect("user_id present");
        assert_eq!(uid, expected_uuid, "alias-shaped user resolves to UUID alias");
        assert!(!uid.starts_with("ses_"), "never the ses_ shape: {uid}");
        // Case 2: aliases map the raw id to the ses_ session alias only;
        // that fallthrough must be skipped for the UUID fallback.
        let aliases = crate::session_alias::SessionAliases {
            session: Some(ses_alias.clone()),
            session_raw: Some(raw.clone()),
            ..Default::default()
        };
        let body2 = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}], "user": raw, "max_tokens": 16});
        let out2 = openai_to_anthropic_aliased(&body2, &target, &aliases, Some(&store));
        let uid2 = out2["metadata"]["user_id"].as_str().expect("user_id present");
        assert_eq!(uid2, expected_uuid, "ses_ map_value hit skipped for UUID fallback");
    }

    fn sse_frames(events: &[(&str, Value)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (event, data) in events {
            out.extend_from_slice(format!("event: {event}\ndata: {data}\n\n").as_bytes());
        }
        out
    }

    fn parse_openai_sse(raw: &str) -> (Vec<Value>, usize, bool) {
        let mut chunks = Vec::new();
        let mut done_count = 0;
        let mut after_done = false;
        for block in raw.split("\n\n") {
            for line in block.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    let data = data.trim();
                    if data.is_empty() {
                        continue;
                    }
                    if data == "[DONE]" {
                        done_count += 1;
                    } else {
                        if done_count > 0 {
                            after_done = true;
                        }
                        chunks.push(serde_json::from_str(data).expect("valid OpenAI chunk JSON"));
                    }
                }
            }
        }
        (chunks, done_count, after_done)
    }

    async fn run_sse(input: Vec<u8>) -> String {
        // Irregular tiny pieces prove SSE framing survives arbitrary TCP splits.
        let mut pieces: Vec<Result<Bytes, UpstreamError>> = Vec::new();
        let mut offset = 0;
        let steps = [1usize, 3, 17, 2, 64, 5, 128, 7];
        let mut step = 0;
        while offset < input.len() {
            let end = (offset + steps[step % steps.len()]).min(input.len());
            pieces.push(Ok(Bytes::copy_from_slice(&input[offset..end])));
            offset = end;
            step += 1;
        }
        let stream: ByteStream = Box::pin(futures_util::stream::iter(pieces));
        let out = anthropic_chunks_to_openai(stream);
        futures_util::pin_mut!(out);
        let mut raw = Vec::new();
        while let Some(item) = out.next().await {
            raw.extend_from_slice(&item.expect("no stream error").to_vec());
        }
        String::from_utf8(raw).expect("utf8 SSE output")
    }

    #[tokio::test]
    async fn anthropic_translation_roundtrip_and_effort() {
        let target = anthropic_target(Some("high"));
        let body = json!({
            "model": "duskrouter/Auto",
            "max_tokens": 32768,
            "reasoning_effort": "xhigh",
            "stream": true,
            "stream_options": {"include_usage": true},
            "prompt_cache_key": "affinity-key",
            "prompt_cache_retention": "24h",
            "prompt_cache_options": {"ttl": "12h"},
            "presence_penalty": 0.5,
            "top_k": 40,
            "messages": [
                {"role": "system", "content": "You are terse."},
                {"role": "user", "content": [
                    {"type": "text", "text": "Weather in Paris?"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}}
                ]},
                {"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": "https://example.com/cat.png"}}
                ]},
                {"role": "assistant", "content": "Checking.", "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}},
                    {"id": "call_2", "type": "function", "function": {"name": "get_time", "arguments": "not-json"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": "sunny"},
                {"role": "tool", "tool_call_id": "call_2", "content": "boom", "is_error": true}
            ],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "description": "Weather lookup",
                    "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]},
                    "strict": true
                }
            }],
            "tool_choice": {"type": "function", "function": {"name": "get_weather"}}
        });

        let out = openai_to_anthropic(&body, &target);

        // Model/system/limit.
        assert_eq!(out["model"], json!("claude-sonnet-test"));
        assert_eq!(out["system"], json!("You are terse."));
        assert_eq!(out["max_tokens"], json!(32768));
        assert!(out.get("max_tokens").is_some(), "max_tokens never dropped");

        // OpenAI-only keys stripped, non-OpenAI extras kept via flatten rest.
        for key in [
            "reasoning_effort",
            "stream_options",
            "prompt_cache_key",
            "prompt_cache_retention",
            "prompt_cache_options",
            "presence_penalty",
            "max_completion_tokens",
        ] {
            assert!(out.get(key).is_none(), "expected {key} stripped: {out}");
        }
        assert_eq!(out["top_k"], json!(40));
        assert_eq!(out["stream"], json!(true));

        // Roles alternate; consecutive users merged; tool results merged under user.
        let msgs = out["messages"].as_array().expect("messages array");
        let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, vec!["user", "assistant", "user"]);
        for pair in roles.windows(2) {
            assert_ne!(pair[0], pair[1], "roles must alternate: {roles:?}");
        }

        // First user turn: two user messages merged (text, base64 image, url image).
        let u0 = msgs[0]["content"].as_array().unwrap();
        assert_eq!(u0.len(), 3, "merged user content blocks: {u0:?}");
        assert_eq!(u0[0]["type"], json!("text"));
        assert_eq!(u0[1]["type"], json!("image"));
        assert_eq!(u0[1]["source"]["type"], json!("base64"));
        assert_eq!(u0[1]["source"]["media_type"], json!("image/png"));
        assert_eq!(u0[1]["source"]["data"], json!("QUJD"));
        assert_eq!(u0[2]["type"], json!("image"));
        assert_eq!(u0[2]["source"]["type"], json!("url"));
        assert_eq!(u0[2]["source"]["url"], json!("https://example.com/cat.png"));

        // Assistant tool_use blocks: input parsed JSON or {}.
        let a1 = msgs[1]["content"].as_array().unwrap();
        let tool_uses: Vec<&Value> = a1.iter().filter(|b| b["type"] == "tool_use").collect();
        assert_eq!(tool_uses.len(), 2);
        assert_eq!(tool_uses[0]["id"], json!("call_1"));
        assert_eq!(tool_uses[0]["input"], json!({"city": "Paris"}));
        assert_eq!(tool_uses[1]["input"], json!({}), "invalid JSON arguments -> {{}}");

        // tool_result is_error:true under user role; consecutive tool rows merged.
        let u2 = msgs[2]["content"].as_array().unwrap();
        assert_eq!(u2.len(), 2, "tool results merged into one user turn: {u2:?}");
        assert_eq!(u2[0]["type"], json!("tool_result"));
        assert_eq!(u2[0]["tool_use_id"], json!("call_1"));
        assert_eq!(u2[1]["type"], json!("tool_result"));
        assert_eq!(u2[1]["tool_use_id"], json!("call_2"));
        assert_eq!(u2[1]["is_error"], json!(true));
        assert_eq!(msgs[2]["role"], json!("user"));

        // Tools -> {name, description, input_schema}; tool_choice function -> type/name.
        let tools = out["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], json!("get_weather"));
        assert_eq!(tools[0]["description"], json!("Weather lookup"));
        assert_eq!(tools[0]["input_schema"]["type"], json!("object"));
        assert_eq!(
            tools[0]["input_schema"]["required"],
            json!(["city"]),
            "input_schema from parameters"
        );
        assert!(tools[0].get("input_schema").is_some());
        assert!(tools[0].get("parameters").is_none());
        assert_eq!(out["tool_choice"], json!({"type": "tool", "name": "get_weather"}));

        // Effort budget rule (pinned):
        // base B: low=4000, medium=10000, high=24000, xhigh=48000 (`max`→high);
        // B = min(B, cap-1024) iff (cap-1024) >= 1024, then B = min(B, cap-1);
        // emit iff B >= 1024, so budget_tokens is always >=1024 and < max_tokens.
        // Here variant `high` -> 24000 (beats client reasoning_effort `xhigh`), < 32768.
        assert_eq!(out["thinking"]["type"], json!("enabled"));
        assert_eq!(out["thinking"]["budget_tokens"], json!(24_000));
        let budget = out["thinking"]["budget_tokens"].as_u64().unwrap();
        assert!(budget < out["max_tokens"].as_u64().unwrap());
        assert!(budget >= 1024);

        // Non-stream roundtrip: tool_use -> tool_calls, tool input stringified,
        // tool_use -> finish_reason "tool_calls", cached_tokens from cache_read_input_tokens.
        let anthropic_resp = json!({
            "id": "msg_01",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-test",
            "content": [
                {"type": "text", "text": "Calling tools"},
                {"type": "tool_use", "id": "call_1", "name": "get_weather", "input": {"city": "Paris"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 100, "cache_read_input_tokens": 40, "cache_creation_input_tokens": 10, "output_tokens": 25}
        });
        let completion = anthropic_response_to_openai(&anthropic_resp);
        assert_eq!(completion["object"], json!("chat.completion"));
        assert_eq!(completion["model"], json!("claude-sonnet-test"));
        assert_eq!(completion["choices"][0]["message"]["role"], json!("assistant"));
        assert_eq!(completion["choices"][0]["message"]["content"], json!("Calling tools"));
        assert_eq!(completion["choices"][0]["finish_reason"], json!("tool_calls"));
        let tc = &completion["choices"][0]["message"]["tool_calls"][0];
        assert_eq!(tc["id"], json!("call_1"));
        assert_eq!(tc["type"], json!("function"));
        assert_eq!(tc["function"]["name"], json!("get_weather"));
        let args_str = tc["function"]["arguments"].as_str().expect("stringified input");
        assert_eq!(serde_json::from_str::<Value>(args_str).unwrap(), json!({"city": "Paris"}));
        assert_eq!(completion["usage"]["prompt_tokens"], json!(150)); // 100 + 40 + 10 (§8.3)
        assert_eq!(completion["usage"]["completion_tokens"], json!(25));
        assert_eq!(completion["usage"]["cached_tokens"], json!(40));
        assert_eq!(completion["usage"]["prompt_tokens_details"]["cached_tokens"], json!(40));

        // SSE roundtrip across arbitrary byte splits.
        let sse = sse_frames(&[
            ("message_start", json!({"type": "message_start", "message": {"id": "msg_01", "type": "message", "role": "assistant", "model": "claude-sonnet-test", "content": [], "usage": {"input_tokens": 100, "cache_read_input_tokens": 40, "cache_creation_input_tokens": 10, "output_tokens": 0}}})),
            ("content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": "Calling "}})),
            ("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "tools"}})),
            ("content_block_stop", json!({"type": "content_block_stop", "index": 0})),
            ("content_block_start", json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "call_1", "name": "get_weather", "input": {}}})),
            ("content_block_delta", json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"city\":"}})),
            ("content_block_delta", json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "\"Paris\"}"}})),
            ("content_block_stop", json!({"type": "content_block_stop", "index": 1})),
            ("content_block_start", json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "call_2", "name": "get_time", "input": {}}})),
            ("content_block_delta", json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"tz\":\"UTC\"}"}})),
            ("content_block_stop", json!({"type": "content_block_stop", "index": 2})),
            ("message_delta", json!({"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": null}, "usage": {"output_tokens": 25}})),
            ("message_stop", json!({"type": "message_stop"})),
        ]);
        let raw = run_sse(sse).await;
        let (chunks, done_count, after_done) = parse_openai_sse(&raw);
        assert_eq!(done_count, 1, "exactly one [DONE]: {raw}");
        assert!(!after_done, "no chunks after [DONE]: {raw}");
        assert!(!chunks.is_empty());

        // Role first.
        assert_eq!(chunks[0]["object"], json!("chat.completion.chunk"));
        assert_eq!(chunks[0]["choices"][0]["delta"]["role"], json!("assistant"));

        // Content + tool_calls deltas by tool-use order (dense indices 0, 1 even
        // though Anthropic content block indices were 1 and 2).
        let mut text_acc = String::new();
        let mut args_acc: HashMap<u64, String> = HashMap::new();
        let mut tool_starts: Vec<(u64, String, String)> = Vec::new();
        let mut finish_seen_at = None;
        let mut usage_seen_at = None;
        let mut last_usage = Value::Null;
        for (i, c) in chunks.iter().enumerate() {
            assert_eq!(c["object"], json!("chat.completion.chunk"));
            assert_eq!(c["model"], json!("claude-sonnet-test"));
            let choice = &c["choices"][0];
            if let Some(s) = choice["delta"]["content"].as_str() {
                text_acc.push_str(s);
            }
            if let Some(tcs) = choice["delta"]["tool_calls"].as_array() {
                for tc in tcs {
                    let idx = tc["index"].as_u64().expect("tool index");
                    if let Some(name) = tc["function"]["name"].as_str() {
                        if !name.is_empty() {
                            tool_starts.push((
                                idx,
                                tc["id"].as_str().unwrap_or("").to_string(),
                                name.to_string(),
                            ));
                        }
                    }
                    if let Some(part) = tc["function"]["arguments"].as_str() {
                        args_acc.entry(idx).or_default().push_str(part);
                    }
                }
            }
            if let Some(fr) = choice["finish_reason"].as_str() {
                assert!(finish_seen_at.is_none(), "only one finish chunk");
                assert_eq!(fr, "tool_calls");
                finish_seen_at = Some(i);
            }
            if !c["usage"].is_null() {
                usage_seen_at = Some(i);
                last_usage = c["usage"].clone();
            }
        }
        assert_eq!(text_acc, "Calling tools");
        assert_eq!(
            tool_starts,
            vec![
                (0, "call_1".to_string(), "get_weather".to_string()),
                (1, "call_2".to_string(), "get_time".to_string()),
            ]
        );
        assert_eq!(
            serde_json::from_str::<Value>(&args_acc[&0]).unwrap(),
            json!({"city": "Paris"})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&args_acc[&1]).unwrap(),
            json!({"tz": "UTC"})
        );
        let finish_at = finish_seen_at.expect("finish chunk present");
        let usage_at = usage_seen_at.expect("usage chunk present");
        assert!(finish_at < usage_at, "finish chunk before usage chunk");
        assert_eq!(last_usage["cached_tokens"], json!(40));
        assert_eq!(last_usage["prompt_tokens"], json!(150));
        assert_eq!(last_usage["completion_tokens"], json!(25));
    }

    #[test]
    fn system_merge_tool_choice_variants_and_max_tokens_defaults() {
        let target = anthropic_target(None);
        let body = json!({
            "max_completion_tokens": 4096,
            "stop": ["END", "STOP"],
            "messages": [
                {"role": "system", "content": "First system"},
                {"role": "system", "content": "Second system"},
                {"role": "user", "content": "one"},
                {"role": "user", "content": "two"},
                {"role": "assistant", "content": "reply"},
                {"role": "assistant", "content": "more"},
                {"role": "user", "content": "next"}
            ]
        });
        let out = openai_to_anthropic(&body, &target);
        assert_eq!(out["system"], json!("First system\n\nSecond system"));
        // Text-block system input -> top-level Anthropic system text blocks.
        let block_sys = openai_to_anthropic(
            &json!({"messages": [{"role": "system", "content": [
                {"type": "text", "text": "Part A"},
                {"type": "text", "text": "Part B", "cache_control": {"type": "ephemeral"}}
            ]}]}),
            &target,
        );
        assert_eq!(
            block_sys["system"],
            json!([
                {"type": "text", "text": "Part A"},
                {"type": "text", "text": "Part B", "cache_control": {"type": "ephemeral"}}
            ])
        );
        assert_eq!(out["max_tokens"], json!(4096), "max_completion_tokens mapped to max_tokens");
        assert_eq!(out["stop_sequences"], json!(["END", "STOP"]));
        assert!(out.get("stop").is_none());
        assert!(out.get("max_completion_tokens").is_none());
        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["content"], json!([{"type": "text", "text": "one"}, {"type": "text", "text": "two"}]));
        assert_eq!(msgs[1]["content"], json!([{"type": "text", "text": "reply"}, {"type": "text", "text": "more"}]));
        assert_eq!(msgs[2]["role"], json!("user"));

        // max_tokens default = target max output when omitted.
        let no_limit = openai_to_anthropic(&json!({"messages": [{"role": "user", "content": "hi"}]}), &target);
        assert_eq!(no_limit["max_tokens"], json!(64_000));

        // tool_choice table: auto/required/none/function -> type/name.
        for (input, expected) in [
            (json!("auto"), json!({"type": "auto"})),
            (json!("required"), json!({"type": "any"})),
            (json!("none"), json!({"type": "none"})),
            (json!({"type": "function", "function": {"name": "f"}}), json!({"type": "tool", "name": "f"})),
        ] {
            let b = json!({"max_tokens": 2048, "messages": [{"role": "user", "content": "x"}], "tool_choice": input});
            assert_eq!(openai_to_anthropic(&b, &target)["tool_choice"], expected);
        }
    }

    #[test]
    fn thinking_budget_caps_effort_map_and_output_config_replacement() {
        // Same pinned budget rule as T17: base table low 4k / medium 10k / high 24k /
        // xhigh 48k (`max`→high); `min(B, cap-1024)` when `cap-1024 >= 1024`, then
        // `min(B, cap-1)`; emitted iff `>= 1024` (hence `< max_tokens` always).
        for (variant, expected_b) in [
            ("low", 4_000),
            ("medium", 10_000),
            ("high", 24_000),
            ("xhigh", 48_000),
            ("max", 24_000),
        ] {
            let target = anthropic_target(Some(variant));
            let out = openai_to_anthropic(&json!({"max_tokens": 64_000, "messages": []}), &target);
            assert_eq!(out["thinking"]["budget_tokens"], json!(expected_b), "variant {variant}");
        }

        // Cap clamps below max_tokens.
        let xhigh = anthropic_target(Some("xhigh"));
        let clamped = openai_to_anthropic(&json!({"max_tokens": 20_000, "messages": []}), &xhigh);
        assert_eq!(clamped["thinking"]["budget_tokens"], json!(20_000 - 1024));
        let tight = openai_to_anthropic(&json!({"max_tokens": 1_500, "messages": []}), &xhigh);
        assert_eq!(tight["thinking"]["budget_tokens"], json!(1_499));
        let tiny = openai_to_anthropic(&json!({"max_tokens": 1_024, "messages": []}), &xhigh);
        assert!(tiny.get("thinking").is_none(), "no budget can be >=1024 and <1024");

        // Both-flags gate: either flag false -> omit thinking, strip reasoning_effort.
        for (reasoning, effort_param) in [(false, true), (true, false), (false, false)] {
            let mut t = anthropic_target(Some("high"));
            t.supports_reasoning = reasoning;
            t.supports_effort_param = effort_param;
            let out = openai_to_anthropic(
                &json!({"max_tokens": 32768, "messages": [], "reasoning_effort": "high"}),
                &t,
            );
            assert!(out.get("thinking").is_none());
            assert!(out.get("output_config").is_none());
            assert!(out.get("reasoning_effort").is_none());
        }

        // Client reasoning_effort used when variant is None.
        let client_effort = openai_to_anthropic(
            &json!({"max_tokens": 32768, "messages": [], "reasoning_effort": "low"}),
            &anthropic_target(None),
        );
        assert_eq!(client_effort["thinking"]["budget_tokens"], json!(4_000));

        // default variant with no client effort -> omit.
        let def_v = openai_to_anthropic(&json!({"max_tokens": 32768, "messages": []}), &anthropic_target(Some("default")));
        assert!(def_v.get("thinking").is_none());

        // Client reasoning_effort used when variant is None; output_config replaces thinking when extra flag set.
        let mut oc_target = anthropic_target(Some("max"));
        oc_target.meta.insert("supports_output_config_effort".into(), json!(true));
        let mut effort_map = HashMap::new();
        effort_map.insert("max".to_string(), "xhigh".to_string());
        let oc = openai_to_anthropic_with_effort_map(
            &json!({"max_tokens": 32768, "messages": []}),
            &oc_target,
            Some(&effort_map),
        );
        assert!(oc.get("thinking").is_none(), "output_config replaces thinking");
        assert_eq!(oc["output_config"]["effort"], json!("xhigh"), "catalog effortMap first");

        // Identity fallback with max->high when no catalog map.
        let oc_identity = openai_to_anthropic_with_effort_map(
            &json!({"max_tokens": 32768, "messages": []}),
            &oc_target,
            None,
        );
        assert_eq!(oc_identity["output_config"]["effort"], json!("high"), "max -> high");

        // Also identity low/medium/high/xhigh -> same.
        for e in ["low", "medium", "high", "xhigh"] {
            let mut t = anthropic_target(Some(e));
            t.meta.insert("supports_output_config_effort".into(), json!(true));
            let out = openai_to_anthropic(&json!({"max_tokens": 32768, "messages": []}), &t);
            assert_eq!(out["output_config"]["effort"], json!(e));
        }
    }

    #[test]
    fn non_stream_content_null_stop_reasons_and_reasoning() {
        let r1 = anthropic_response_to_openai(&json!({
            "id": "m1", "type": "message", "model": "claude",
            "content": [{"type": "thinking", "thinking": "ponder"}, {"type": "text", "text": "hello"}],
            "stop_reason": "max_tokens",
            "usage": {"input_tokens": 5, "output_tokens": 7}
        }));
        assert_eq!(r1["choices"][0]["message"]["content"], json!("hello"));
        assert_eq!(r1["choices"][0]["message"]["reasoning_content"], json!("ponder"));
        assert_eq!(r1["choices"][0]["finish_reason"], json!("length"));
        assert_eq!(r1["usage"]["prompt_tokens"], json!(5));

        let r2 = anthropic_response_to_openai(&json!({
            "id": "m2", "type": "message", "model": "claude",
            "content": [{"type": "tool_use", "id": "t1", "name": "f", "input": {}}],
            "stop_reason": "tool_use", "usage": {"input_tokens": 1, "output_tokens": 2}
        }));
        assert!(r2["choices"][0]["message"]["content"].is_null(), "text absent -> null");
        assert_eq!(r2["choices"][0]["finish_reason"], json!("tool_calls"));

        let r3 = anthropic_response_to_openai(&json!({
            "id": "m3", "type": "message", "model": "claude",
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 2}
        }));
        assert_eq!(r3["choices"][0]["finish_reason"], json!("stop"));
    }

    #[tokio::test]
    async fn sse_thinking_tool_input_at_start_and_end_of_stream_flush() {
        // Thinking deltas -> reasoning_content (never content), tool input supplied
        // only in content_block_start flushed without partial_json, finish+usage+[DONE]
        // emitted exactly once even when upstream appends [DONE] after message_stop.
        let mut bytes = sse_frames(&[
            ("message_start", json!({"type": "message_start", "message": {"id": "m1", "model": "claude", "usage": {"input_tokens": 12, "cache_read_input_tokens": 3, "output_tokens": 1}}})),
            ("content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}})),
            ("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "hmm"}})),
            ("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig"}})),
            ("content_block_stop", json!({"type": "content_block_stop", "index": 0})),
            ("content_block_start", json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "t9", "name": "lookup", "input": {"q": "rust"}}})),
            ("content_block_stop", json!({"type": "content_block_stop", "index": 1})),
            ("message_delta", json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}})),
            ("message_delta", json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 11}})),
            ("message_stop", json!({"type": "message_stop"})),
        ]);
        bytes.extend_from_slice(b"data: [DONE]\n\n");

        let raw = run_sse(bytes).await;
        let (chunks, done_count, after_done) = parse_openai_sse(&raw);
        assert_eq!(done_count, 1);
        assert!(!after_done);
        let mut reasoning = String::new();
        let mut args = String::new();
        let mut finish_count = 0;
        let mut usage_count = 0;
        let mut last_out_tokens = 0;
        for c in &chunks {
            if let Some(r) = c["choices"][0]["delta"]["reasoning_content"].as_str() {
                reasoning.push_str(r);
            }
            assert!(c["choices"][0]["delta"]["content"].is_null() || c["choices"][0]["delta"]["content"] == "");
            if let Some(tcs) = c["choices"][0]["delta"]["tool_calls"].as_array() {
                for tc in tcs {
                    assert_eq!(tc["index"], json!(0), "dense tool index 0 despite block index 1");
                    if let Some(a) = tc["function"]["arguments"].as_str() {
                        args.push_str(a);
                    }
                }
            }
            if c["choices"][0]["finish_reason"].is_string() {
                finish_count += 1;
            }
            if !c["usage"].is_null() {
                usage_count += 1;
                last_out_tokens = c["usage"]["completion_tokens"].as_u64().unwrap();
            }
        }
        assert_eq!(reasoning, "hmm");
        assert_eq!(serde_json::from_str::<Value>(&args).unwrap(), json!({"q": "rust"}));
        assert_eq!(finish_count, 1);
        assert_eq!(usage_count, 1);
        assert_eq!(last_out_tokens, 11, "last cumulative output_tokens wins");
    }

    #[tokio::test]
    async fn bare_json_fallback_and_meta_effort_map() {
        // Catalog effortMap on target.meta honored by the 2-arg entry point.
        let mut t = anthropic_target(Some("max"));
        t.meta.insert("effortMap".into(), json!({"max": "medium"}));
        let out = openai_to_anthropic(&json!({"max_tokens": 32768, "messages": []}), &t);
        assert_eq!(out["thinking"]["budget_tokens"], json!(10_000), "max mapped to medium via effortMap");

        // Bare non-stream Anthropic JSON fed to the chunk stream still yields OpenAI chunks.
        let raw = sse_frames(&[]);
        assert!(raw.is_empty());
        let body = Bytes::from(
            json!({
                "id": "m_bare", "type": "message", "model": "claude",
                "content": [{"type": "tool_use", "id": "b1", "name": "f", "input": {"x": 1}}],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 10, "cache_read_input_tokens": 5, "output_tokens": 4}
            })
            .to_string(),
        );
        let stream = futures_util::stream::iter(vec![Ok::<Bytes, UpstreamError>(body)]);
        let out = anthropic_chunks_to_openai(stream);
        futures_util::pin_mut!(out);
        let mut text = String::new();
        while let Some(item) = out.next().await {
            text.push_str(std::str::from_utf8(&item.unwrap()).unwrap());
        }
        let (chunks, done_count, _) = parse_openai_sse(&text);
        assert_eq!(done_count, 1);
        assert_eq!(chunks[0]["choices"][0]["delta"]["role"], json!("assistant"));
        assert_eq!(chunks[1]["choices"][0]["delta"]["tool_calls"][0]["index"], json!(0));
        assert_eq!(chunks[2]["choices"][0]["finish_reason"], json!("tool_calls"));
        assert_eq!(chunks[3]["usage"]["cached_tokens"], json!(5));
        assert_eq!(chunks[3]["usage"]["prompt_tokens"], json!(15));
    }

    #[test]
    fn document_conversions_and_title() {
        let target = anthropic_target(None);
        let long_name = "n".repeat(600);
        let body = json!({
            "model": "duskrouter/Auto",
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "Read this."},
                    {"type": "file", "file": {"filename": "report.pdf", "file_data": "data:application/pdf;base64,JVBERi0x"}},
                    {"type": "input_file", "file": {"filename": "spec.pdf", "file_data": "data:application/pdf;base64,QUJD"}},
                    {"type": "file", "file": {"filename": "remote.pdf", "file_data": "https://example.com/remote.pdf"}},
                    {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "native"}, "title": "native.pdf"},
                    {"type": "file", "file": {"filename": long_name, "file_data": "data:application/pdf;base64,QUJD"}}
                ]}
            ]
        });
        let out = openai_to_anthropic(&body, &target);
        let content = out["messages"][0]["content"].as_array().unwrap();
        let docs: Vec<&Value> = content.iter().filter(|b| b["type"] == json!("document")).collect();
        assert_eq!(docs.len(), 5, "documents: {content:?}");
        assert_eq!(docs[0]["source"], json!({"type": "base64", "media_type": "application/pdf", "data": "JVBERi0x"}));
        assert_eq!(docs[0]["title"], json!("report.pdf"));
        assert_eq!(docs[1]["source"], json!({"type": "base64", "media_type": "application/pdf", "data": "QUJD"}));
        assert_eq!(docs[1]["title"], json!("spec.pdf"));
        assert_eq!(docs[2]["source"], json!({"type": "url", "url": "https://example.com/remote.pdf"}));
        assert_eq!(docs[3]["source"], json!({"type": "text", "media_type": "text/plain", "data": "native"}), "native document cloned unchanged");
        assert_eq!(docs[3]["title"], json!("native.pdf"));
        assert_eq!(docs[4]["title"].as_str().unwrap().chars().count(), 500, "title truncated to 500 chars");
    }

    #[test]
    fn document_audio_validator_rejections() {
        let wrap = |part: Value| json!({"messages": [{"role": "user", "content": [part]}]});
        let audio = wrap(json!({"type": "input_audio", "input_audio": {"data": "AAAA", "format": "wav"}}));
        assert_eq!(
            validate_document_audio(&audio),
            Some(("unsupported_audio", "audio input is not supported for Claude models"))
        );
        let audio2 = wrap(json!({"type": "audio", "data": "AAAA"}));
        assert_eq!(validate_document_audio(&audio2).map(|v| v.0), Some("unsupported_audio"));
        let file_id = wrap(json!({"type": "file", "file": {"file_id": "file-123"}}));
        assert_eq!(
            validate_document_audio(&file_id),
            Some(("unsupported_document", "document file_id references are not supported for Claude models; send inline PDF data or a URL"))
        );
        let docx = wrap(json!({"type": "file", "file": {"file_data": "data:application/vnd.openxmlformats-officedocument.wordprocessingml.document;base64,QUJD"}}));
        assert_eq!(validate_document_audio(&docx).map(|v| v.0), Some("unsupported_document"));
        let text_plain = wrap(json!({"type": "file", "file": {"filename": "notes.txt", "file_data": "data:text/plain;base64,QUJD"}}));
        assert_eq!(
            validate_document_audio(&text_plain),
            Some(("unsupported_document", "text documents via file parts are not supported for Claude models; PDF documents are supported"))
        );
        let empty = wrap(json!({"type": "file", "file": {"file_data": ""}}));
        assert_eq!(validate_document_audio(&empty).map(|v| v.0), Some("unsupported_document"));
        let pdf = wrap(json!({"type": "file", "file": {"filename": "a.pdf", "file_data": "data:application/pdf;base64,QUJD"}}));
        assert_eq!(validate_document_audio(&pdf), None);
        let https = wrap(json!({"type": "input_file", "file": {"file_data": "https://example.com/a.pdf"}}));
        assert_eq!(validate_document_audio(&https), None);
        let native = wrap(json!({"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "QUJD"}}));
        assert_eq!(validate_document_audio(&native), None);
        let tool_part = json!({"messages": [{"role": "tool", "tool_call_id": "c1", "content": [{"type": "input_audio", "input_audio": {"data": "AAAA"}}]}]});
        assert_eq!(validate_document_audio(&tool_part).map(|v| v.0), Some("unsupported_audio"));
        let no_data = wrap(json!({"type": "input_audio", "input_audio": {"format": "wav"}}));
        assert_eq!(validate_document_audio(&no_data), None);
    }
}
