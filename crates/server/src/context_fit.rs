//! Plan Task 7: Context fit - token estimate, candidate filter, output clamp.
//!
//! Spec §7.8: prefix-hit estimate (`last_prompt_tokens` + new/4) else
//! text+tools `/4` + `imageTokenEstimate` (default 2000) per image; fit
//! needs headroom (`min(4096, window/10)` per plan Task 7) and an output
//! cap `>= 256`; images need a vision-capable candidate; an upstream
//! 400/413 matching `contextOverflowPatterns` is a capacity failure
//! (skip candidate, no cooldown - the failover walker owns that call).
//!
//! No shared `Candidate`/`UsageSnapshot` type exists in the server stubs
//! yet (catalog/upstream builders land later), so this module defines the
//! minimal flat shapes Task 7 names; the primary reconciles when the
//! later builders define theirs.

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Minimum clamped output tokens (spec §7.8: cap must be `>= 256`).
pub const MIN_OUTPUT_TOKENS: u64 = 256;

/// Default per-image token estimate (`duskrouter.imageTokenEstimate`).
pub const DEFAULT_IMAGE_TOKEN_ESTIMATE: u64 = 2_000;

/// Client error code when no candidate's window fits the estimate.
pub const CONTEXT_TOO_LARGE_CODE: &str = "context_too_large";

/// Client error code when images are present but no fitting candidate
/// supports vision.
pub const NO_VISION_MODEL_CODE: &str = "no_vision_model";

/// Client error code when documents are present but no fitting
/// candidate accepts them.
pub const NO_DOCUMENT_MODEL_CODE: &str = "no_document_model";

/// Client error code when audio input is present but no fitting
/// candidate accepts it.
pub const NO_AUDIO_MODEL_CODE: &str = "no_audio_model";

/// Client error code when video is present but no fitting candidate
/// accepts it.
pub const NO_VIDEO_MODEL_CODE: &str = "no_video_model";

/// Default `duskrouter.contextOverflowPatterns` (spec §10.1 example).
pub const DEFAULT_CONTEXT_OVERFLOW_PATTERNS: [&str; 4] = [
    "context length",
    "context window",
    "input is too long",
    "maximum context",
];

/// Minimal candidate shape for Task 7 fit checks (flat, decisions §22).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    pub context_window: u64,
    pub max_output_tokens: u64,
    /// Image input: `Some(true)` capable, `Some(false)` known
    /// incapable, `None` unknown (ranked after known-capable).
    pub supports_vision: Option<bool>,
    pub supports_document: Option<bool>,
    pub supports_audio: Option<bool>,
    pub supports_video: Option<bool>,
}

/// One non-text input kind a request can carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Modality {
    Image,
    Document,
    Audio,
    Video,
}

impl Modality {
    pub fn label(self) -> &'static str {
        match self {
            Modality::Image => "image",
            Modality::Document => "document",
            Modality::Audio => "audio",
            Modality::Video => "video",
        }
    }
}

/// Which non-text inputs a request carries (all history, tool
/// results included). Order is Image, Document, Audio, Video.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModalityReq {
    pub has_image: bool,
    pub has_document: bool,
    pub has_audio: bool,
    pub has_video: bool,
}

impl ModalityReq {
    pub fn is_text_only(&self) -> bool {
        !self.has_image && !self.has_document && !self.has_audio && !self.has_video
    }
    pub fn modalities(&self) -> Vec<Modality> {
        let mut out = Vec::new();
        if self.has_image {
            out.push(Modality::Image);
        }
        if self.has_document {
            out.push(Modality::Document);
        }
        if self.has_audio {
            out.push(Modality::Audio);
        }
        if self.has_video {
            out.push(Modality::Video);
        }
        out
    }
    /// Plain-English "image and document" style list for errors.
    pub fn describe(&self) -> String {
        let labels: Vec<&str> = self.modalities().iter().map(|m| m.label()).collect();
        match labels.len() {
            0 => "text".to_string(),
            1 => labels[0].to_string(),
            2 => format!("{} and {}", labels[0], labels[1]),
            _ => format!(
                "{}, and {}",
                labels[..labels.len() - 1].join(", "),
                labels[labels.len() - 1]
            ),
        }
    }
}

/// Three-valued support: known-capable and unknown pass; only a
/// known-incapable (`Some(false)`) model is skipped. `needed=false`
/// always passes (text-only requests never gate).
pub fn modality_supported(known: Option<bool>, needed: bool) -> bool {
    !needed || known != Some(false)
}

/// Prior-turn usage used for the prefix-hit estimate.
///
/// `prompt_tokens` is the last request's prompt-token total
/// (`last_prompt_tokens`, spec §7.11); `last_message_prefix_hash` is
/// [`message_prefix_hash`] of that request's body and
/// `last_message_count` its message count, so a later body that extends
/// it (same leading messages/system/tools) can reuse the exact total.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageSnapshot {
    pub prompt_tokens: u64,
    pub last_message_prefix_hash: Option<String>,
    pub last_message_count: usize,
}

/// Builds a [`UsageSnapshot`] from a sent request body and its actual
/// prompt-token usage, for use as `prior` on the next turn.
pub fn snapshot_for(body: &Value, prompt_tokens: u64) -> UsageSnapshot {
    UsageSnapshot {
        prompt_tokens,
        last_message_prefix_hash: Some(message_prefix_hash(body)),
        last_message_count: messages_of(body).map_or(0, |m| m.len()),
    }
}

fn hex_sha256(material: &Value) -> String {
    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_string(material).unwrap_or_default().as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// SHA-256 (hex) of the body's full message list plus system/tools -
/// the prefix a later body must start with for a prefix hit.
pub fn message_prefix_hash(body: &Value) -> String {
    let messages: Vec<Value> = messages_of(body).map_or_else(Vec::new, |m| m.to_vec());
    hex_sha256(&serde_json::json!({
        "messages": messages,
        "system": body.get("system"),
        "tools": body.get("tools").or_else(|| body.get("functions")),
    }))
}

fn messages_of(body: &Value) -> Option<&Vec<Value>> {
    body.get("messages").and_then(Value::as_array)
}

#[derive(Default)]
struct Scan {
    chars: u64,
    images: u64,
    documents: u64,
    audios: u64,
    videos: u64,
}

/// Counts text chars and image blocks under a messages/system/input node.
fn scan_value(value: &Value, scan: &mut Scan) {
    match value {
        Value::String(text) => scan.chars += text.chars().count() as u64,
        Value::Array(items) => {
            for item in items {
                scan_value(item, scan);
            }
        }
        Value::Object(obj) => {
            let part_type = obj.get("type").and_then(Value::as_str).unwrap_or_default();
            match part_type {
                "text" => {
                    if let Some(text) = obj.get("text").and_then(Value::as_str) {
                        scan.chars += text.chars().count() as u64;
                    }
                }
                "image_url" | "image" | "input_image" => scan.images += 1,
                "input_audio" | "audio" => scan.audios += 1,
                "input_video" | "video_url" | "video" => scan.videos += 1,
                "document" | "file" | "input_file" => {
                    scan.documents += 1;
                    for key in ["file_data", "url", "filename", "data"] {
                        if let Some(payload) = obj.get(key).and_then(Value::as_str) {
                            scan.chars += payload.chars().count() as u64;
                        }
                    }
                    if let Some(file) = obj.get("file") {
                        if let Some(payload) = file.get("file_data").and_then(Value::as_str) {
                            scan.chars += payload.chars().count() as u64;
                        }
                        if let Some(payload) = file.get("url").and_then(Value::as_str) {
                            scan.chars += payload.chars().count() as u64;
                        }
                        if let Some(name) = file.get("filename").and_then(Value::as_str) {
                            scan.chars += name.chars().count() as u64;
                        }
                    }
                    if let Some(source_data) = obj
                        .get("source")
                        .and_then(|s| s.get("data"))
                        .and_then(Value::as_str)
                    {
                        scan.chars += source_data.chars().count() as u64;
                    }
                    if let Some(source_url) = obj
                        .get("source")
                        .and_then(|s| s.get("url"))
                        .and_then(Value::as_str)
                    {
                        scan.chars += source_url.chars().count() as u64;
                    }
                }
                // Message-shaped objects: only their text payload
                // counts, not role/name/id metadata.
                _ if obj.contains_key("content") || obj.contains_key("tool_calls") => {
                    if let Some(content) = obj.get("content") {
                        scan_value(content, scan);
                    }
                    for call in obj
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[])
                    {
                        if let Some(args) = call
                            .pointer("/function/arguments")
                            .and_then(Value::as_str)
                        {
                            scan.chars += args.chars().count() as u64;
                        }
                    }
                }
                _ => {
                    for (key, val) in obj {
                        match key.as_str() {
                            "image_url" => scan.images += 1,
                            "input_audio" | "audio" => scan.audios += 1,
                            "input_video" | "video_url" | "video" => scan.videos += 1,
                            _ => scan_value(val, scan),
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// Scan of the request's textual roots: messages (else Responses
/// `input`), plus Anthropic top-level `system`. Tools are counted
/// separately as serialized JSON (spec: text + tools `/4`).
fn scan_body(body: &Value) -> Scan {
    let mut scan = Scan::default();
    if let Some(messages) = body.get("messages").or_else(|| body.get("input")) {
        scan_value(messages, &mut scan);
    }
    if let Some(system) = body.get("system") {
        scan_value(system, &mut scan);
    }
    scan
}

fn tools_chars(body: &Value) -> u64 {
    body.get("tools")
        .or_else(|| body.get("functions"))
        .and_then(|tools| serde_json::to_string(tools).ok())
        .map_or(0, |s| s.chars().count() as u64)
}

/// Number of image blocks in the request (OpenAI `image_url` parts,
/// Anthropic `image` blocks, Responses `input_image` parts).
pub fn count_images(body: &Value) -> u64 {
    scan_body(body).images
}

/// True when the request carries at least one image block.
pub fn has_images(body: &Value) -> bool {
    count_images(body) > 0
}

/// Number of document blocks in the request (OpenAI `file`/`input_file`
/// parts, Anthropic `document` blocks).
pub fn count_documents(body: &Value) -> u64 {
    scan_body(body).documents
}

/// True when the request carries at least one document block.
pub fn has_documents(body: &Value) -> bool {
    count_documents(body) > 0
}

/// Number of audio input blocks in the request.
pub fn count_audio(body: &Value) -> u64 {
    scan_body(body).audios
}

/// True when the request carries at least one audio input block.
pub fn has_audio(body: &Value) -> bool {
    count_audio(body) > 0
}

/// Number of video blocks in the request.
pub fn count_video(body: &Value) -> u64 {
    scan_body(body).videos
}

/// True when the request carries at least one video block.
pub fn has_video(body: &Value) -> bool {
    count_video(body) > 0
}

/// Non-text inputs anywhere in the request: every accepted API
/// shape (OpenAI chat/`input_file`/`input_audio`/`input_video`,
/// Anthropic `image`/`document`, Responses `input_image`/`input_file`
/// under `input`), files deep in history and inside tool results.
/// The scan already walks message content recursively, so a file in
/// an old turn or a tool reply counts — the conversation stays on a
/// capable model while any such block remains in history.
pub fn modality_requirements(body: &Value) -> ModalityReq {
    let scan = scan_body(body);
    ModalityReq {
        has_image: scan.images > 0,
        has_document: scan.documents > 0,
        has_audio: scan.audios > 0,
        has_video: scan.videos > 0,
    }
}

/// Prefix-hit check: the prior snapshot's message list (count + hash of
/// leading messages/system/tools) is a prefix of this body.
fn prefix_hit(body: &Value, prior: &UsageSnapshot) -> Option<usize> {
    let prior_hash = prior.last_message_prefix_hash.as_ref()?;
    if prior.last_message_count == 0 || prior.prompt_tokens == 0 {
        return None;
    }
    let messages = messages_of(body)?;
    if messages.len() < prior.last_message_count {
        return None;
    }
    let material = serde_json::json!({
        "messages": &messages[..prior.last_message_count],
        "system": body.get("system"),
        "tools": body.get("tools").or_else(|| body.get("functions")),
    });
    (hex_sha256(&material) == *prior_hash).then_some(prior.last_message_count)
}

/// Estimates input tokens: chars/4 (rounded up) over message text,
/// system text and serialized tool schemas, plus
/// `image_token_estimate` per image block. On a prefix hit against
/// `prior`, reuses its exact prompt-token total and adds only the
/// extension (messages after the prior count) at the same rates.
pub fn estimate_input_tokens_with(
    body: &Value,
    prior: Option<&UsageSnapshot>,
    image_token_estimate: u64,
) -> u64 {
    if let Some(prior) = prior {
        if let Some(applied) = prefix_hit(body, prior) {
            let mut scan = Scan::default();
            if let Some(messages) = messages_of(body) {
                for message in &messages[applied..] {
                    scan_value(message, &mut scan);
                }
            }
            return prior
                .prompt_tokens
                .saturating_add(scan.chars.div_ceil(4))
                .saturating_add(scan.images.saturating_mul(image_token_estimate));
        }
    }
    let scan = scan_body(body);
    scan.chars
        .saturating_add(tools_chars(body))
        .div_ceil(4)
        .saturating_add(scan.images.saturating_mul(image_token_estimate))
}

/// [`estimate_input_tokens_with`] at the default 2000/image estimate.
pub fn estimate_input_tokens(body: &Value, prior: Option<&UsageSnapshot>) -> u64 {
    estimate_input_tokens_with(body, prior, DEFAULT_IMAGE_TOKEN_ESTIMATE)
}

/// Plan Task 7 fit: `window >= est + min(4096, window * 0.1)`.
pub fn candidate_fits(candidate: &Candidate, est: u64) -> bool {
    let headroom = (candidate.context_window / 10).min(4_096);
    est.saturating_add(headroom) <= candidate.context_window
}

/// Fit plus vision gate: images require a model not known-incapable
/// of vision (unknown passes; the send-time backstop covers it).
pub fn candidate_fits_request(candidate: &Candidate, est: u64, has_images: bool) -> bool {
    candidate_fits(candidate, est) && modality_supported(candidate.supports_vision, has_images)
}

/// Candidates fitting `est` (and vision when `has_images`), order
/// preserved (primary/fallback walk order is the caller's).
pub fn filter_candidates<'a>(
    candidates: &'a [Candidate],
    est: u64,
    has_images: bool,
) -> Vec<&'a Candidate> {
    candidates
        .iter()
        .filter(|c| candidate_fits_request(c, est, has_images))
        .collect()
}

/// True when the candidate fits `est` and accepts every modality in
/// `req` (known-incapable models are skipped; unknown is allowed —
/// the failure backstop covers it).
pub fn candidate_fits_modalities(candidate: &Candidate, est: u64, req: &ModalityReq) -> bool {
    candidate_fits(candidate, est)
        && modality_supported(candidate.supports_vision, req.has_image)
        && modality_supported(candidate.supports_document, req.has_document)
        && modality_supported(candidate.supports_audio, req.has_audio)
        && modality_supported(candidate.supports_video, req.has_video)
}

/// Rank for one modality: known-capable 0, unknown 1, known-incapable
/// 2 (sorted after everything; walk filters them out entirely).
pub fn modality_rank(known: Option<bool>) -> u8 {
    match known {
        Some(true) => 0,
        None => 1,
        Some(false) => 2,
    }
}

/// Walk rank for a candidate against `req`: the worst per-modality
/// rank. Text-only requests rank every candidate 0 (original order).
pub fn candidate_modality_rank(candidate: &Candidate, req: &ModalityReq) -> u8 {
    let mut rank = 0u8;
    if req.has_image {
        rank = rank.max(modality_rank(candidate.supports_vision));
    }
    if req.has_document {
        rank = rank.max(modality_rank(candidate.supports_document));
    }
    if req.has_audio {
        rank = rank.max(modality_rank(candidate.supports_audio));
    }
    if req.has_video {
        rank = rank.max(modality_rank(candidate.supports_video));
    }
    rank
}

/// Candidates fitting `est` and accepting every modality in `req`,
/// known-capable before unknown (stable within each rank).
pub fn filter_candidates_modalities<'a>(
    candidates: &'a [Candidate],
    est: u64,
    req: &ModalityReq,
) -> Vec<&'a Candidate> {
    let mut fitting: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| candidate_fits_modalities(c, est, req))
        .collect();
    if !req.is_text_only() {
        fitting.sort_by_key(|c| candidate_modality_rank(c, req));
    }
    fitting
}

/// Why no candidate can serve: `None` when at least one fits; the
/// no-X code for the first required modality some fitting candidate
/// is known-incapable of and none accepts; else context-too-large.
pub fn rejection_for(
    candidates: &[Candidate],
    est: u64,
    req: &ModalityReq,
) -> Option<&'static str> {
    if candidates
        .iter()
        .any(|c| candidate_fits_modalities(c, est, req))
    {
        return None;
    }
    let any_fit = candidates.iter().any(|c| candidate_fits(c, est));
    if any_fit {
        if req.has_image {
            return Some(NO_VISION_MODEL_CODE);
        }
        if req.has_document {
            return Some(NO_DOCUMENT_MODEL_CODE);
        }
        if req.has_audio {
            return Some(NO_AUDIO_MODEL_CODE);
        }
        if req.has_video {
            return Some(NO_VIDEO_MODEL_CODE);
        }
    }
    Some(CONTEXT_TOO_LARGE_CODE)
}

/// Human message for [`rejection_for`] codes.
pub fn rejection_message(code: &str, req: &ModalityReq) -> String {
    match code {
        NO_VISION_MODEL_CODE => "image input is not supported by any model in this router; pick a router with an image-capable model".to_string(),
        NO_DOCUMENT_MODEL_CODE => "document input is not supported by any model in this router; pick a router with a document-capable model".to_string(),
        NO_AUDIO_MODEL_CODE => "audio input is not supported by any model in this router; pick a router with an audio-capable model".to_string(),
        NO_VIDEO_MODEL_CODE => "video input is not supported by any model in this router; pick a router with a video-capable model".to_string(),
        _ => format!("request exceeds every candidate context window ({} input)", req.describe()),
    }
}

/// Why no candidate can serve: `None` when at least one fits; the
/// no-vision code when images are present, some candidate fits the
/// window but none with vision; else the context-too-large code.
pub fn rejection_code(
    candidates: &[Candidate],
    est: u64,
    has_images: bool,
) -> Option<&'static str> {
    rejection_for(
        candidates,
        est,
        &ModalityReq { has_image: has_images, ..Default::default() },
    )
}

/// Effective routed window: `min(base, router_budget, cap)` where a
/// `0` budget and a `None` cap are ignored (no bound from that knob).
pub fn effective_window(base: u64, router_budget: u64, cap: Option<u64>) -> u64 {
    let mut window = base;
    if router_budget > 0 {
        window = window.min(router_budget);
    }
    if let Some(cap) = cap {
        window = window.min(cap);
    }
    window
}

/// Output clamp (spec §7.8): `min(requested, cand.max_out, window-est)`,
/// `None` when that headroom/result is below [`MIN_OUTPUT_TOKENS`].
pub fn clamp_output(requested: u64, candidate: &Candidate, est: u64) -> Option<u64> {
    let headroom = candidate.context_window.saturating_sub(est);
    if headroom < MIN_OUTPUT_TOKENS {
        return None;
    }
    let cap = requested.min(candidate.max_output_tokens).min(headroom);
    (cap >= MIN_OUTPUT_TOKENS).then_some(cap)
}

/// The client's requested output limit, preserving which field name it
/// used (`max_completion_tokens` wins when both are present).
pub fn requested_output_tokens(body: &Value) -> Option<u64> {
    body.get("max_completion_tokens")
        .or_else(|| body.get("max_tokens"))
        .and_then(Value::as_u64)
}

/// Writes `clamped` into the body under the client's limit-field name
/// (`max_completion_tokens` preserved; otherwise `max_tokens`, which is
/// also what Anthropic always uses). Returns the field name written.
/// No-op returning `""` when the body is not a JSON object.
pub fn apply_output_clamp(body: &mut Value, clamped: u64) -> &'static str {
    let Some(obj) = body.as_object_mut() else {
        return "";
    };
    if obj.contains_key("max_completion_tokens") {
        obj.insert("max_completion_tokens".into(), clamped.into());
        "max_completion_tokens"
    } else {
        obj.insert("max_tokens".into(), clamped.into());
        "max_tokens"
    }
}

/// True when an upstream 400/413 body matches any context-overflow
/// pattern (case-insensitive substring; empty patterns skipped).
/// Callers treat this as candidate-capacity failure: skip the request
/// only, no cooldown, try a larger-context candidate once (spec §7.8).
pub fn is_context_overflow(status: u16, text: &str, patterns: &[&str]) -> bool {
    if status != 400 && status != 413 {
        return false;
    }
    let haystack = text.to_lowercase();
    patterns
        .iter()
        .filter(|pattern| !pattern.is_empty())
        .any(|pattern| haystack.contains(&pattern.to_lowercase()))
}

/// [`is_context_overflow`] with the default pattern list.
pub fn is_context_overflow_default(status: u16, text: &str) -> bool {
    is_context_overflow(status, text, &DEFAULT_CONTEXT_OVERFLOW_PATTERNS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn candidate(window: u64, max_out: u64, vision: bool) -> Candidate {
        Candidate {
            context_window: window,
            max_output_tokens: max_out,
            supports_vision: Some(vision),
            supports_document: Some(vision),
            supports_audio: Some(vision),
            supports_video: Some(vision),
        }
    }

    #[test]
    #[test]
    fn effective_window_applies_budget_and_cap() {
        // min semantics; budget 0 and None cap are ignored.
        assert_eq!(effective_window(1_000_000, 400_000, Some(400_000)), 400_000);
        assert_eq!(effective_window(1_000_000, 0, None), 1_000_000);
        assert_eq!(effective_window(1_000_000, 0, Some(400_000)), 400_000);
        assert_eq!(effective_window(1_000_000, 400_000, None), 400_000);
        assert_eq!(effective_window(256_000, 400_000, Some(400_000)), 256_000);
        // Routed fit: a 1M catalog model under a 400k router budget
        // rejects a ~500k estimate, fits ~200k (headroom rule applies).
        let mut c = candidate(1_000_000, 32_768, true);
        c.context_window = effective_window(c.context_window, 400_000, None);
        assert!(!candidate_fits(&c, 500_000), "500k est must exceed the 400k budget window");
        assert!(candidate_fits(&c, 200_000), "200k est must fit the 400k budget window");
    }

    #[test]
    fn context_window_filter_and_max_tokens_clamp() {
        let small = candidate(32_768, 8_192, true);
        let big = candidate(200_000, 16_384, true);
        let est = 100_000;

        assert!(!candidate_fits(&small, est), "32k window must be excluded");
        assert!(candidate_fits(&big, est), "200k window must fit 100k est");
        assert_eq!(clamp_output(32_768, &big, est), Some(16_384));

        let both = [small, big];
        let fitting = filter_candidates(&both, est, false);
        assert_eq!(fitting, vec![&big]);

        // All candidates too small -> 400 context_too_large.
        assert!(filter_candidates(&[small], est, false).is_empty());
        assert_eq!(
            rejection_code(&[small], est, false),
            Some(CONTEXT_TOO_LARGE_CODE)
        );
        assert_eq!(CONTEXT_TOO_LARGE_CODE, "context_too_large");

        // The clamped value lands in max_tokens on the wire body.
        let mut body = json!({"model": "m", "max_tokens": 32_768, "messages": []});
        assert_eq!(apply_output_clamp(&mut body, 16_384), "max_tokens");
        assert_eq!(body["max_tokens"], 16_384);
    }

    #[test]
    fn document_chars_counted() {
        let payload = "A".repeat(400);
        let with_doc = json!({"messages": [{"role": "user", "content": [
            {"type": "file", "file": {"filename": "a.pdf", "file_data": payload.clone()}}
        ]}]});
        assert_eq!(count_documents(&with_doc), 1);
        assert!(has_documents(&with_doc));
        // filename (5) + file_data (400) chars / 4 = 405 / 4 ceil.
        assert_eq!(estimate_input_tokens(&with_doc, None), 405u64.div_ceil(4));
        let native = json!({"messages": [{"role": "user", "content": [
            {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": payload}}
        ]}]});
        assert_eq!(count_documents(&native), 1);
        assert_eq!(estimate_input_tokens(&native, None), 100);
        assert_eq!(count_documents(&json!({"messages": []})), 0);
        assert!(!has_documents(&json!({"messages": []})));
    }

    #[test]
    fn image_tokens_counted() {
        let text_only = json!({"messages": [{"role": "user", "content": "abcd"}]});
        let with_image = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "abcd"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]}]});
        // Default imageTokenEstimate is 2000 per image.
        assert_eq!(
            estimate_input_tokens(&with_image, None)
                - estimate_input_tokens(&text_only, None),
            2_000
        );
        // Configured estimate is honored.
        assert_eq!(
            estimate_input_tokens_with(&with_image, None, 500)
                - estimate_input_tokens_with(&text_only, None, 500),
            500
        );
        // Anthropic image blocks count too (and their base64 does not
        // leak in as text chars).
        let anthropic = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "abcd"},
            {"type": "image", "source": {"type": "base64", "data": "AAAA"}}
        ]}]});
        assert_eq!(count_images(&anthropic), 1);
        assert_eq!(
            estimate_input_tokens(&anthropic, None)
                - estimate_input_tokens(&text_only, None),
            2_000
        );
    }

    #[test]
    fn chars_div4_over_text_and_tool_schemas() {
        // 8 text chars + [{"name":"t"}] (14 serialized chars) = 22 -> 6.
        let body = json!({
            "messages": [{"role": "user", "content": "12345678"}],
            "tools": [{"name": "t"}],
        });
        assert_eq!(estimate_input_tokens(&body, None), 6);
        assert_eq!(estimate_input_tokens(&json!({}), None), 0);
    }

    #[test]
    fn prefix_hit_extends_prior_usage() {
        let first = json!({"role": "user", "content": "a".repeat(4_000)});
        let prior_body = json!({"messages": [first.clone()]});
        let prior = snapshot_for(&prior_body, 10_000);

        let extended = json!({"messages": [first.clone(),
            {"role": "user", "content": "b".repeat(400)}]});
        // 10_000 exact prior + 400 new chars / 4.
        assert_eq!(estimate_input_tokens(&extended, Some(&prior)), 10_100);

        // Divergent history -> fallback chars/4 over the whole body.
        let divergent = json!({"messages": [
            {"role": "user", "content": "c".repeat(4_000)},
            {"role": "user", "content": "b".repeat(400)}]});
        assert_eq!(
            estimate_input_tokens(&divergent, Some(&prior)),
            (4_400u64).div_ceil(4)
        );

        // Tool-schema change also invalidates the prefix:
        // (4400 + 14 serialized tool chars) / 4 rounded up.
        let retooled = json!({"messages": [first,
            {"role": "user", "content": "b".repeat(400)}],
            "tools": [{"name": "t"}]});
        assert_eq!(
            estimate_input_tokens(&retooled, Some(&prior)),
            4_414u64.div_ceil(4)
        );
    }

    #[test]
    fn vision_gate_and_rejection_codes() {
        let text_only = candidate(200_000, 16_384, false);
        let vision = candidate(200_000, 16_384, true);
        let est = 100_000;

        assert!(!candidate_fits_request(&text_only, est, true));
        assert!(candidate_fits_request(&text_only, est, false));
        assert!(candidate_fits_request(&vision, est, true));
        let pair = [text_only, vision];
        assert_eq!(filter_candidates(&pair, est, true), vec![&vision]);

        // Images with only text-only fitting candidates -> no-vision;
        // no images -> no rejection; nothing fits at all -> too large.
        assert_eq!(
            rejection_code(&[text_only], est, true),
            Some(NO_VISION_MODEL_CODE)
        );
        assert_eq!(NO_VISION_MODEL_CODE, "no_vision_model");
        assert_eq!(rejection_code(&[text_only], est, false), None);
        let tiny = candidate(32_768, 8_192, false);
        assert_eq!(
            rejection_code(&[tiny], est, true),
            Some(CONTEXT_TOO_LARGE_CODE)
        );
    }

    #[test]
    fn clamp_output_edges() {
        let big = candidate(200_000, 16_384, true);
        // Requested below the 256 floor.
        assert_eq!(clamp_output(100, &big, 10_000), None);
        // Headroom below the 256 floor.
        assert_eq!(clamp_output(4_096, &big, 200_000 - 100), None);
        // Candidate max_out below the floor.
        assert_eq!(
            clamp_output(4_096, &candidate(200_000, 128, true), 10_000),
            None
        );
        // Headroom binds before requested/max_out.
        assert_eq!(clamp_output(32_768, &big, 200_000 - 1_000), Some(1_000));
    }

    #[test]
    fn clamp_preserves_max_completion_tokens() {
        let mut body = json!({"max_completion_tokens": 32_768});
        assert_eq!(requested_output_tokens(&body), Some(32_768));
        assert_eq!(apply_output_clamp(&mut body, 16_384), "max_completion_tokens");
        assert_eq!(body["max_completion_tokens"], 16_384);
        assert!(body.get("max_tokens").is_none());

        let mut bare = json!({"model": "m"});
        assert_eq!(requested_output_tokens(&bare), None);
        assert_eq!(apply_output_clamp(&mut bare, 4_096), "max_tokens");
        assert_eq!(bare["max_tokens"], 4_096);
    }

    #[test]
    fn modality_requirements_detect_every_shape() {
        use crate::context_fit::{modality_requirements, Modality};
        let wrap = |part: Value| json!({"messages":[{"role":"user","content":[part]}]});
        assert_eq!(modality_requirements(&wrap(json!({"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}))).modalities(), vec![Modality::Image]);
        assert_eq!(modality_requirements(&wrap(json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}))).modalities(), vec![Modality::Image]);
        assert_eq!(modality_requirements(&wrap(json!({"type":"input_image","image_url":"data:image/png;base64,AAAA"}))).modalities(), vec![Modality::Image]);
        assert_eq!(modality_requirements(&wrap(json!({"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"AAAA"}}))).modalities(), vec![Modality::Document]);
        assert_eq!(modality_requirements(&wrap(json!({"type":"file","file":{"filename":"a.pdf","file_data":"data:application/pdf;base64,AAAA"}}))).modalities(), vec![Modality::Document]);
        assert_eq!(modality_requirements(&wrap(json!({"type":"input_file","file_id":"f1"}))).modalities(), vec![Modality::Document]);
        assert_eq!(modality_requirements(&wrap(json!({"type":"input_audio","input_audio":{"data":"AAAA","format":"wav"}}))).modalities(), vec![Modality::Audio]);
        assert_eq!(modality_requirements(&wrap(json!({"type":"audio","data":"AAAA"}))).modalities(), vec![Modality::Audio]);
        assert_eq!(modality_requirements(&wrap(json!({"type":"input_video","video_url":{"url":"https://x/v.mp4"}}))).modalities(), vec![Modality::Video]);
        assert_eq!(modality_requirements(&wrap(json!({"type":"video_url","video_url":{"url":"https://x/v.mp4"}}))).modalities(), vec![Modality::Video]);
        // Responses `input` root, files deep in history and in tool results.
        let resp = json!({"input":[{"role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,AAAA"}]}]});
        assert_eq!(modality_requirements(&resp).modalities(), vec![Modality::Image]);
        let tool = json!({"messages":[
            {"role":"user","content":"first"},
            {"role":"tool","tool_call_id":"c1","content":[{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"AAAA"}}]},
            {"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}]}
        ]});
        assert_eq!(modality_requirements(&tool).modalities(), vec![Modality::Image, Modality::Document]);
        // Tool-result blocks nested inside content parts (Anthropic shape).
        let nested = json!({"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":"AAAA"}}]}]}]});
        assert_eq!(modality_requirements(&nested).modalities(), vec![Modality::Image]);
        // Plain text carries nothing; output-side `modalities` config is not input.
        assert!(modality_requirements(&json!({"messages":[{"role":"user","content":"hi"}],"modalities":["text","audio"]})).modalities().is_empty());
    }

    #[test]
    fn modality_support_known_unknown_incapable() {
        use crate::context_fit::{filter_candidates_modalities, modality_supported, rejection_for, Candidate, ModalityReq};
        assert!(modality_supported(Some(true), true));
        assert!(modality_supported(Some(true), false));
        assert!(modality_supported(None, true), "unknown is allowed (backstop covers it)");
        assert!(modality_supported(None, false));
        assert!(!modality_supported(Some(false), true), "known-incapable is skipped");
        assert!(modality_supported(Some(false), false));
        let mut text_only = candidate(200_000, 16_384, false);
        text_only.supports_document = Some(false);
        text_only.supports_audio = Some(false);
        text_only.supports_video = Some(false);
        let mut unknown = candidate(200_000, 16_384, false);
        unknown.supports_vision = None;
        unknown.supports_document = None;
        unknown.supports_audio = None;
        unknown.supports_video = None;
        let mut full = candidate(200_000, 16_384, true);
        full.supports_document = Some(true);
        full.supports_audio = Some(true);
        full.supports_video = Some(true);
        let all = [text_only, unknown, full];
        let image_req = ModalityReq { has_image: true, ..Default::default() };
        assert_eq!(filter_candidates_modalities(&all, 1_000, &image_req), vec![&full, &unknown]);
        let doc_req = ModalityReq { has_document: true, ..Default::default() };
        assert_eq!(filter_candidates_modalities(&all, 1_000, &doc_req), vec![&full, &unknown]);
        assert_eq!(rejection_for(&[text_only], 1_000, &image_req), Some(crate::context_fit::NO_VISION_MODEL_CODE));
        // Only unknowns fit -> no rejection; backstop decides at send time.
        assert_eq!(rejection_for(&[unknown], 1_000, &image_req), None);
    }

    #[test]
    fn context_overflow_pattern_helper() {
        assert!(is_context_overflow_default(
            400,
            "Maximum Context Length exceeded"
        ));
        assert!(is_context_overflow_default(
            413,
            "input is too long for this model"
        ));
        assert!(!is_context_overflow_default(400, "invalid tool name"));
        assert!(!is_context_overflow_default(500, "context length"));
        assert!(is_context_overflow(400, "OUT OF TOKENS", &["out of tokens"]));
        assert!(!is_context_overflow(400, "anything", &[""]));
    }
}
