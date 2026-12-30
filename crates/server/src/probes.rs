//! Background modality probes (image / PDF only).
//!
//! Listing capability data is not proof: a model can claim image
//! input and still answer without reading, or reject file parts.
//! For every router-used model whose image/PDF capability is
//! unverified, one tiny automatic check runs in the background: a
//! generated image / one-page PDF carrying a random word; the model
//! proves itself only if the word comes back. Results persist in
//! the catalog row's `caps_extra_json` (`modalityProbes`) and
//! override the listing; a real request a model rejects for its
//! content records the same verdict. Auth/limit/network errors
//! record nothing and retry later. A stored negative expires after
//! a day (or on probe-version change) so a briefly broken path
//! (e.g. the claude-bridge image helper) heals. Probes never block
//! a user request and are never logged as user traffic.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::catalog::CatalogService;
use crate::context_fit::Modality;
use crate::store::CatalogRow;

/// Bump when probe payloads or verdict rules change: stored
/// negatives from an older version expire immediately.
pub const PROBE_VERSION: u64 = 2;
/// Generous output budget for probe replies: reasoning models burn
/// most of a small cap thinking, so 32 tokens reads as empty even
/// when the model is fully capable. 512 covers a short think plus
/// the one-word answer on every dialect (Responses included).
pub const PROBE_MAX_OUTPUT_TOKENS: u64 = 512;
/// Bounded refunded sends per walk (item 5): retired models and
/// content rejections are refunded against `sends` but still count
/// here, so a ladder of dead/incapable heads cannot loop forever.
pub const REFUNDED_SEND_CAP_MULTIPLIER: usize = 2;
/// Stored negative TTL: one day.
pub const NEGATIVE_TTL_MS: i64 = 86_400_000;
/// Between probe rounds, and the per-model-per-account cooldown
/// after an inconclusive (auth/limit/network) attempt.
pub const PROBE_ROUND_INTERVAL: Duration = Duration::from_secs(6 * 3600);
pub const PROBE_MIN_GAP: Duration = Duration::from_secs(300);
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_IN_FLIGHT: usize = 2;

/// One probe verdict for one (connection, model, modality).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeVerdict {
    pub capable: bool,
    pub at_ms: i64,
    pub version: u64,
    pub source: &'static str,
}

fn caps_map(row: &CatalogRow) -> serde_json::Map<String, Value> {
    row.caps_extra_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn modality_key(m: Modality) -> &'static str {
    match m {
        Modality::Image => "image",
        Modality::Document => "document",
        Modality::Audio => "audio",
        Modality::Video => "video",
    }
}

/// Stored probe verdict for `m` on `row`, when present.
pub fn probe_verdict(row: &CatalogRow, m: Modality) -> Option<ProbeVerdict> {
    let caps = caps_map(row);
    let entry = caps.get("modalityProbes")?.get(modality_key(m))?;
    let capable = entry.get("capable").and_then(Value::as_bool)?;
    let at_ms = entry.get("atMs").and_then(Value::as_i64).unwrap_or(0);
    let version = entry.get("version").and_then(Value::as_u64).unwrap_or(0);
    let source = match entry.get("source").and_then(Value::as_str) {
        Some("rejection") => "rejection",
        _ => "probe",
    };
    Some(ProbeVerdict { capable, at_ms, version, source })
}

/// A stored negative older than a day (or from an older probe
/// version) no longer counts: the capability falls back to the
/// listing and the model is re-probed.
pub fn probe_negative_expired(v: &ProbeVerdict, now_ms: i64) -> bool {
    !v.capable && (v.version != PROBE_VERSION || now_ms.saturating_sub(v.at_ms) > NEGATIVE_TTL_MS)
}

/// Effective capability after verdicts: a fresh verdict overrides
/// the listing; an expired negative falls back to the listing.
pub fn effective_support(row: &CatalogRow, m: Modality, now_ms: i64) -> Option<bool> {
    let listing = match m {
        Modality::Image => row.supports_vision,
        Modality::Document => row.supports_document,
        Modality::Audio => row.supports_audio,
        Modality::Video => row.supports_video,
    };
    match probe_verdict(row, m) {
        Some(v) if !probe_negative_expired(&v, now_ms) => Some(v.capable),
        _ => listing,
    }
}

/// True when `m` still needs a probe: no verdict at all, or a
/// negative verdict that has expired.
pub fn needs_probe(row: &CatalogRow, m: Modality, now_ms: i64) -> bool {
    match probe_verdict(row, m) {
        None => true,
        Some(v) => probe_negative_expired(&v, now_ms),
    }
}

/// Write the verdict into the row's `modalityProbes` caps (creates
/// the map when absent). Callers upsert the row.
pub fn record_verdict_in_row(row: &mut CatalogRow, m: Modality, v: &ProbeVerdict) {
    let mut caps = caps_map(row);
    let probes = caps
        .entry("modalityProbes".to_string())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if let Some(obj) = probes.as_object_mut() {
        obj.insert(
            modality_key(m).to_string(),
            json!({
                "capable": v.capable,
                "atMs": v.at_ms,
                "version": v.version,
                "source": v.source,
            }),
        );
    }
    row.caps_extra_json = Some(Value::Object(caps).to_string());
}

/// Tiny 8x8 PNG carrying no text of its own (the word is asked in
/// the prompt: the model must OCR-read it from the image pixels).
/// The PNG embeds the word as tEXt? No — real OCR needs rendered
/// glyphs; a 1x1-style block image cannot carry letters. We ship a
/// minimal valid PNG whose IDAT is a solid block and rely on the
/// word being in the prompt-visible image only when a renderer
/// exists. Without a rasterizer in-tree, the honest tiny image is
/// a PNG with the word drawn as block pixels — not feasible
/// generically. Instead the probe image is the smallest valid PNG
/// and the expected word is derived from its bytes: a model that
/// truly reads the image can report its dimensions/format; one
/// that ignores it cannot. To keep the check a pure read-proof we
/// embed the word in the PNG tEXt chunk AND ask for it: models
/// that OCR/decode the file surface tEXt; models that ignore the
/// image do not. (A text-blind model answering from the prompt
/// alone fails because the prompt never contains the word.)
/// 5x7 block-letter glyphs for [a-z2-9] (rows top-to-bottom, 5 bits).
fn glyph(c: char) -> Option<[u8; 7]> {
    let g = match c {
        'a' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'b' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'c' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'd' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'e' => [0x1F, 0x10, 0x1E, 0x10, 0x10, 0x10, 0x1F],
        'f' => [0x1F, 0x10, 0x1E, 0x10, 0x10, 0x10, 0x10],
        'g' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'h' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'j' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'k' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'm' => [0x11, 0x1B, 0x15, 0x11, 0x11, 0x11, 0x11],
        'n' => [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
        'p' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'r' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        's' => [0x0F, 0x10, 0x0E, 0x01, 0x01, 0x11, 0x1E],
        't' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'u' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'v' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'w' => [0x11, 0x11, 0x11, 0x11, 0x15, 0x1B, 0x11],
        'x' => [0x11, 0x0A, 0x04, 0x04, 0x04, 0x0A, 0x11],
        'y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x0E, 0x11, 0x01, 0x06, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x12, 0x1F, 0x02, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        _ => return None,
    };
    Some(g)
}

fn tiny_png_with_word(word: &str) -> Vec<u8> {
    fn chunk(typ: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len() + 12);
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(typ);
        out.extend_from_slice(data);
        let mut crc_data = Vec::with_capacity(4 + data.len());
        crc_data.extend_from_slice(typ);
        crc_data.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_data).to_be_bytes());
        out
    }
    // Render the word as black block letters on white, 3px cells
    // with 1-cell gaps: real pixels a vision model must OCR-read.
    let scale: u32 = 3;
    let cell_w: u32 = 6;
    let cols: u32 = word.chars().count() as u32;
    let width: u32 = cols * cell_w * scale + scale;
    let height: u32 = 9 * scale;
    let mut raw: Vec<u8> = Vec::new();
    for y in 0..height {
        raw.push(0u8);
        let gy = (y / scale) as usize;
        for x in 0..width {
            let gx = (x / scale) as usize;
            let ink = if gy >= 1 && gy <= 7 {
                let ci = gx / 6;
                let lx = gx % 6;
                word.chars().nth(ci)
                    .and_then(glyph)
                    .is_some_and(|g| lx < 5 && (g[gy - 1] >> (4 - lx)) & 1 == 1)
            } else {
                false
            };
            raw.extend_from_slice(if ink { &[10, 10, 10] } else { &[245, 245, 245] });
        }
    }
    let mut zlib: Vec<u8> = vec![0x78, 0x01];
    let mut off = 0usize;
    loop {
        let take = (raw.len() - off).min(65_535);
        let last = off + take >= raw.len();
        zlib.push(if last { 1 } else { 0 });
        zlib.extend_from_slice(&(take as u16).to_le_bytes());
        zlib.extend_from_slice(&(!(take as u16)).to_le_bytes());
        zlib.extend_from_slice(&raw[off..off + take]);
        off += take;
        if last {
            break;
        }
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut png: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr: Vec<u8> = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8);
    ihdr.push(2);
    ihdr.push(0);
    ihdr.push(0);
    ihdr.push(0);
    png.extend_from_slice(&chunk(b"IHDR", &ihdr));
    png.extend_from_slice(&chunk(b"IDAT", &zlib));
    png.extend_from_slice(&chunk(b"IEND", &[]));
    png
}

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for i in 0..256u32 {
        let mut c = i;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB88320 ^ (c >> 1) } else { c >> 1 };
        }
        table[i as usize] = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b): (u32, u32) = (1, 0);
    for &x in data {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

/// One-page PDF carrying `word` as real text.
fn tiny_pdf_with_word(word: &str) -> String {
    let stream = format!("BT /F1 24 Tf 72 720 Td ({word}) Tj ET");
    let objects: Vec<String> = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
        format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut pdf = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.push_str(&format!("{} 0 obj\n{obj}\nendobj\n", i + 1));
    }
    let xref = pdf.len();
    pdf.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1));
    for off in &offsets {
        pdf.push_str(&format!("{off:010} 00000 n \n"));
    }
    pdf.push_str(&format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1));
    pdf
}

fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { ALPHABET[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { ALPHABET[n as usize & 63] as char } else { '=' });
    }
    out
}

fn random_word() -> String {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9)
        ^ (std::process::id() as u64).wrapping_mul(0x2545_F491);
    let mut x = seed | 1;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let letters: Vec<char> = "abcdefghjkmnpqrstuvwxyz23456789".chars().collect();
    (0..8).map(|_| letters[(next() % letters.len() as u64) as usize]).collect()
}

#[derive(Debug, PartialEq, Eq)]
enum ProbeOutcome {
    Capable,
    Rejected,
    /// Silent non-read: answered 200 without the word.
    Ignored,
    /// Auth / limit / network / unusable: record nothing.
    Inconclusive,
}

/// Item 3: a 400/422 is a negative only when the body clearly says
/// the content type is unsupported. Any other 400/422 (malformed
/// probe payload, bad params) is inconclusive and records nothing.
fn probe_error_is_content_rejection(text: &str) -> bool {
    let t = text.to_lowercase();
    [
        "does not support image", "image input is not supported", "image not supported",
        "vision is not supported", "does not support images",
        "does not support document", "document input is not supported",
        "unsupported image", "unsupported document", "unsupported modality",
        "unsupported content type", "invalid part type: image", "invalid part type: file",
        "invalid part type: document", "does not accept image", "does not accept document",
        "cannot accept image", "cannot accept document", "cannot process image",
        "cannot process document", "cannot process file",
    ]
    .iter()
    .any(|p| t.contains(p))
}

fn classify_probe_reply(status: u16, text: &str, word: &str) -> ProbeOutcome {
    if (200..300).contains(&(status as u32)) {
        // Item 1: empty / whitespace / thinking-only-shape replies
        // are inconclusive (budget exhausted reasoning), never a
        // negative. Word-bearing replies prove capability; other
        // answered text without the word is a silent non-read.
        if text.trim().is_empty() {
            return ProbeOutcome::Inconclusive;
        }
        if text.to_lowercase().contains(&word.to_lowercase()) {
            ProbeOutcome::Capable
        } else {
            ProbeOutcome::Ignored
        }
    } else if (status == 400 || status == 422) && probe_error_is_content_rejection(text) {
        ProbeOutcome::Rejected
    } else {
        ProbeOutcome::Inconclusive
    }
}

/// Item 1 (wire level): a JSON reply that ended truncated
/// (`finish_reason`/`stop_reason` = length/max tokens) or carried
/// thinking but no answer text is inconclusive even when its text
/// is non-empty. Returns true when the reply must not count.
fn probe_reply_inconclusive_shape(value: &Value) -> bool {
    fn truncated(v: &Value) -> bool {
        match v {
            Value::Array(items) => items.iter().any(truncated),
            Value::Object(obj) => {
                for key in ["finish_reason", "stop_reason"] {
                    if let Some(s) = obj.get(key).and_then(Value::as_str) {
                        let s = s.to_lowercase();
                        if s.contains("length") || s.contains("max_token") {
                            return true;
                        }
                    }
                }
                obj.values().any(truncated)
            }
            _ => false,
        }
    }
    if truncated(value) {
        return true;
    }
    // Thinking-only: text exists but every content part is a
    // thinking/reasoning block (no text/output_text content).
    fn has_answer(v: &Value) -> bool {
        match v {
            Value::Array(items) => items.iter().any(has_answer),
            Value::Object(obj) => {
                if let Some(t) = obj.get("type").and_then(Value::as_str) {
                    let t = t.to_lowercase();
                    if t.contains("thinking") || t.contains("reasoning") {
                        return false;
                    }
                }
                for key in ["output_text", "text"] {
                    if obj.get(key).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
                        return true;
                    }
                }
                obj.values().any(has_answer)
            }
            Value::String(_) => false,
            Value::Null | Value::Bool(_) | Value::Number(_) => false,
        }
    }
    !has_answer(value) && reply_text(value).trim().is_empty()
}

fn reply_text(value: &Value) -> String {
    fn walk(v: &Value, out: &mut String) {
        match v {
            Value::String(s) => out.push_str(s),
            Value::Array(items) => items.iter().for_each(|i| walk(i, out)),
            Value::Object(obj) => {
                for key in ["content", "text", "output_text", "message"] {
                    if let Some(inner) = obj.get(key) {
                        walk(inner, out);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = String::new();
    walk(value, &mut out);
    out
}

/// Router-used (conn, model) pairs from the merged config: every
/// tier ladder of the default and named routers plus role routes.
pub fn router_used_refs(config: &Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push = |conn: &str, model: &str| {
        let pair = (conn.to_string(), model.to_string());
        if !conn.is_empty() && !model.is_empty() && !out.contains(&pair) {
            out.push(pair);
        }
    };
    let cfg = crate::pipeline::parse_auto_config(config);
    let mut routers = vec![cfg.default_router.clone()];
    routers.extend(cfg.routers.values().cloned());
    for router in &routers {
        for ladder in &router.tiers {
            for r in ladder {
                push(&r.provider, &r.model);
            }
        }
        for tier in &router.share_groups {
            for group in tier {
                for r in group {
                    push(&r.provider, &r.model);
                }
            }
        }
    }
    if let Some(routes) = config.get("routes").and_then(Value::as_object) {
        for (_role, arr) in routes {
            if let Some(items) = arr.as_array() {
                for item in items {
                    if let Some(r) = autorouter_core_impl::config::parse_ref_value(item) {
                        push(&r.provider, &r.model);
                    }
                }
            }
        }
    }
    out
}

/// In-process probe scheduler state: last-attempt times guard the
/// per-model-per-account rate limit across rounds.
#[derive(Default)]
pub struct ProbeScheduler {
    last_attempt: Mutex<HashMap<(String, String, char), std::time::Instant>>,
    in_flight: Mutex<HashSet<(String, String, char)>>,
}

impl ProbeScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    fn try_reserve(&self, conn: &str, model: &str, kind: Modality) -> bool {
        let key = (conn.to_string(), model.to_string(), modality_key(kind).chars().next().unwrap_or('?'));
        let mut last = self.last_attempt.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(at) = last.get(&key) {
            if at.elapsed() < PROBE_MIN_GAP {
                return false;
            }
        }
        if self.in_flight.lock().unwrap_or_else(|p| p.into_inner()).len() >= MAX_IN_FLIGHT {
            return false;
        }
        last.insert(key.clone(), std::time::Instant::now());
        self.in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key);
        true
    }

    fn release(&self, conn: &str, model: &str, kind: Modality) {
        let key = (conn.to_string(), model.to_string(), modality_key(kind).chars().next().unwrap_or('?'));
        self.in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&key);
    }

    /// Test seam: current in-flight reservations (leak check).
    #[cfg(test)]
    fn in_flight_count(&self) -> usize {
        self.in_flight.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}

/// Releases a probe reservation on drop: a panicking send must
/// never leak its `try_reserve` slot (final-review MEDIUM).
struct ReserveGuard {
    scheduler: Arc<ProbeScheduler>,
    conn: String,
    model: String,
    kind: Modality,
    armed: bool,
}

impl Drop for ReserveGuard {
    fn drop(&mut self) {
        if self.armed {
            self.scheduler.release(&self.conn, &self.model, self.kind);
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// One background probe round: for each router-used model whose
/// image/PDF capability is unverified, send one tiny check and
/// persist the verdict (unless inconclusive). Never blocks.
/// Returns the number of verdicts recorded.
fn probe_body(model: &str, kind: Modality, dialect: crate::upstream::Dialect, encoded: &str) -> Value {
    match (kind, dialect) {
        (Modality::Image, crate::upstream::Dialect::AnthropicMessages) => json!({
            "model": model, "max_tokens": PROBE_MAX_OUTPUT_TOKENS,
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "Reply with exactly the word hidden in this image, nothing else."},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": encoded}}
            ]}]
        }),
        (Modality::Image, crate::upstream::Dialect::Responses) => json!({
            "model": model, "max_output_tokens": PROBE_MAX_OUTPUT_TOKENS, "stream": false,
            "input": [{"role": "user", "content": [
                {"type": "input_text", "text": "Reply with exactly the word hidden in this image, nothing else."},
                {"type": "input_image", "image_url": format!("data:image/png;base64,{encoded}")}
            ]}]
        }),
        (Modality::Image, _) => json!({
            "model": model, "max_tokens": PROBE_MAX_OUTPUT_TOKENS, "stream": false,
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "Reply with exactly the word hidden in this image, nothing else."},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{encoded}")}}
            ]}]
        }),
        (Modality::Document, crate::upstream::Dialect::AnthropicMessages) => json!({
            "model": model, "max_tokens": PROBE_MAX_OUTPUT_TOKENS,
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "Reply with exactly the word in this document, nothing else."},
                {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": encoded}}
            ]}]
        }),
        (Modality::Document, crate::upstream::Dialect::Responses) => json!({
            "model": model, "max_output_tokens": PROBE_MAX_OUTPUT_TOKENS, "stream": false,
            "input": [{"role": "user", "content": [
                {"type": "input_text", "text": "Reply with exactly the word in this document, nothing else."},
                {"type": "input_file", "filename": "probe.pdf", "file_data": format!("data:application/pdf;base64,{encoded}")}
            ]}]
        }),
        (Modality::Document, _) => json!({
            "model": model, "max_tokens": PROBE_MAX_OUTPUT_TOKENS, "stream": false,
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "Reply with exactly the word in this document, nothing else."},
                {"type": "file", "file": {"filename": "probe.pdf", "file_data": format!("data:application/pdf;base64,{encoded}")}}
            ]}]
        }),
        _ => json!({}),
    }
}

/// Item 2: claude-bridge / Claude subscription connections are never
/// probed (their capability comes from seed/listing). True when the
/// candidate is a bridge target by config type, provider id, or meta.
fn is_claude_bridge_candidate(config: &Value, cand: &crate::upstream::Candidate) -> bool {
    if cand.meta.get("claudeBridge").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if crate::upstream::is_bridge_target_ref(&cand.r.provider) {
        return true;
    }
    crate::upstream::is_bridge_target(config, cand)
}

fn probe_session_context(kind: Modality) -> crate::pipeline::SessionContext {
    let mut ctx = crate::pipeline::SessionContext::default();
    ctx.session_id = Some(format!("duskrouter-probe-{}", kind.label()));
    ctx.affinity = Some("duskrouter-probe".to_string());
    ctx
}

pub async fn run_probe_round(
    catalog: &Arc<CatalogService>,
    scheduler: &Arc<ProbeScheduler>,
    config: &Value,
    upstream: Option<&Arc<dyn crate::upstream::DynUpstreamClient>>,
) -> usize {
    // E2: collect work items first (sync reads only), then fan
    // the sends out bounded (cap 4 spans; `try_reserve` inside
    // each task still enforces `MAX_IN_FLIGHT`). Reserve/release
    // and per-item verdict writes are unchanged — verdicts are
    // persisted in the parent as results join, exactly one
    // `store_upsert_row` per conclusive item.
    struct Work {
        conn: String,
        model: String,
        kind: Modality,
    }
    let mut items: Vec<Work> = Vec::new();
    for (conn, model) in router_used_refs(config) {
        for kind in [Modality::Image, Modality::Document] {
            let Some(row) = catalog
                .catalog_page(&model, Some(&conn), 50)
                .into_iter()
                .find(|r| r.model == model)
            else {
                continue;
            };
            if !needs_probe(&row, kind, now_ms()) {
                continue;
            }
            // Item 2: never probe bridge/Claude-subscription
            // connections at all; their capability comes from
            // seed/listing, not a background send.
            if let Some(cand) = catalog.candidate(&conn, &model) {
                if is_claude_bridge_candidate(config, &cand) {
                    continue;
                }
            }
            items.push(Work { conn: conn.clone(), model: model.clone(), kind });
        }
    }

    let sem = Arc::new(tokio::sync::Semaphore::new(4));
    let mut set: tokio::task::JoinSet<Option<(String, String, Modality, ProbeOutcome)>> =
        tokio::task::JoinSet::new();
    for item in items {
        let catalog = catalog.clone();
        let scheduler = scheduler.clone();
        let config = config.clone();
        let upstream = upstream.cloned();
        let sem = sem.clone();
        set.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return None;
            };
            if !scheduler.try_reserve(&item.conn, &item.model, item.kind) {
                return None;
            }
            // Final-review MEDIUM: release on drop so a
            // panicking send/JoinError cannot leak the
            // in-flight reservation.
            let mut guard = ReserveGuard {
                scheduler: scheduler.clone(),
                conn: item.conn.clone(),
                model: item.model.clone(),
                kind: item.kind,
                armed: true,
            };
            let outcome = probe_one(&catalog, &config, upstream.as_ref(), &item.conn, &item.model, item.kind).await;
            scheduler.release(&item.conn, &item.model, item.kind);
            guard.armed = false;
            Some((item.conn, item.model, item.kind, outcome))
        });
    }

    let mut recorded = 0usize;
    while let Some(joined) = set.join_next().await {
        let joined = match joined {
            Ok(j) => j,
            Err(e) => {
                tracing::warn!("probe task failed to join: {e}");
                continue;
            }
        };
        let Some((conn, model, kind, outcome)) = joined else {
            continue;
        };
        let capable = match outcome {
            ProbeOutcome::Capable => true,
            ProbeOutcome::Rejected | ProbeOutcome::Ignored => false,
            ProbeOutcome::Inconclusive => continue,
        };
        if let Some(mut fresh) = catalog
            .catalog_page(&model, Some(&conn), 50)
            .into_iter()
            .find(|r| r.model == model)
        {
            record_verdict_in_row(
                &mut fresh,
                kind,
                &ProbeVerdict { capable, at_ms: now_ms(), version: PROBE_VERSION, source: "probe" },
            );
            if catalog.store_upsert_row(fresh).is_ok() {
                recorded += 1;
            }
        }
    }
    recorded
}

async fn probe_one(
    catalog: &Arc<CatalogService>,
    config: &Value,
    upstream: Option<&Arc<dyn crate::upstream::DynUpstreamClient>>,
    conn: &str,
    model: &str,
    kind: Modality,
) -> ProbeOutcome {
    use futures_util::StreamExt as _;
    let Some(cand) = catalog.candidate(conn, model) else {
        return ProbeOutcome::Inconclusive;
    };
    // Item 2 (defense in depth): bridge/Claude-subscription
    // candidates are never sent a probe through any path.
    if is_claude_bridge_candidate(config, &cand) {
        return ProbeOutcome::Inconclusive;
    }
    let Some(upstream) = upstream else {
        return ProbeOutcome::Inconclusive;
    };
    let word = random_word();
    let dialect = cand.native_dialect();
    let body = match kind {
        Modality::Image => probe_body(model, kind, dialect, &base64_encode(&tiny_png_with_word(&word))),
        Modality::Document => probe_body(model, kind, dialect, &base64_encode(tiny_pdf_with_word(&word).as_bytes())),
        _ => return ProbeOutcome::Inconclusive,
    };
    // Item 2: same send path as real requests (bridge secret,
    // x-opencode-session, user agent, key resolution, SSRF pin).
    let ctx = probe_session_context(kind);
    let sent = tokio::time::timeout(
        PROBE_TIMEOUT,
        upstream.send_boxed_dialect(&ctx, &cand, body, false, dialect),
    )
    .await;
    let mut up = match sent {
        Ok(Ok(u)) => u,
        _ => return ProbeOutcome::Inconclusive,
    };
    let status = up.status;
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(item) = up.body.next().await {
        match item {
            Ok(chunk) => bytes.extend_from_slice(&chunk),
            Err(_) => return ProbeOutcome::Inconclusive,
        }
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if (200..300).contains(&(status as u32)) {
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if probe_reply_inconclusive_shape(&value) {
            return ProbeOutcome::Inconclusive;
        }
        return classify_probe_reply(status, &reply_text(&value), &word);
    }
    classify_probe_reply(status, &text, &word)
}

/// Background probe poller: one round now, then every round
/// interval. Spawned beside the catalog pollers; failures keep
/// last-good verdicts and never shorten the cadence.
pub fn spawn_probe_poller(
    catalog: Arc<CatalogService>,
    scheduler: Arc<ProbeScheduler>,
    state: crate::AppState,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let config = state.config_value();
            let upstream = state.proxy_runtime().upstream.clone();
            let _ = run_probe_round(&catalog, &scheduler, &config, upstream.as_ref()).await;
            tokio::time::sleep(PROBE_ROUND_INTERVAL).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn png_is_valid() -> bool {
        let png = tiny_png_with_word("probe-word");
        png.starts_with(&[0x89, 0x50, 0x4E, 0x47])
            && png.windows(4).any(|w| w == b"IEND")
    }

    #[test]
    fn probe_payloads_carry_word() {
        assert!(png_is_valid());
        let pdf = tiny_pdf_with_word("zebra-word");
        assert!(pdf.starts_with("%PDF-"), "{pdf}");
        assert!(pdf.contains("(zebra-word)"), "{pdf}");
        assert!(pdf.contains("%%EOF"));
    }

    #[test]
    fn probe_classification() {
        assert_eq!(classify_probe_reply(200, "the word is probe-word ok", "probe-word"), ProbeOutcome::Capable);
        assert_eq!(classify_probe_reply(200, "I cannot see any word", "probe-word"), ProbeOutcome::Ignored);
        // Item 1: empty / thinking-only / truncated replies are
        // inconclusive, never a negative verdict.
        assert_eq!(classify_probe_reply(200, "", "probe-word"), ProbeOutcome::Inconclusive);
        assert_eq!(classify_probe_reply(200, "   ", "probe-word"), ProbeOutcome::Inconclusive);
        assert_eq!(classify_probe_reply(200, "pondering the image", "probe-word"), ProbeOutcome::Ignored);
        // Item 3: only an error that clearly names the content type
        // as unsupported is a negative; any other 400/422 is
        // inconclusive (a malformed probe payload must not bench).
        assert_eq!(classify_probe_reply(400, "model does not support image input", "probe-word"), ProbeOutcome::Rejected);
        assert_eq!(classify_probe_reply(422, "unsupported document type", "probe-word"), ProbeOutcome::Rejected);
        assert_eq!(classify_probe_reply(400, "invalid part type", "probe-word"), ProbeOutcome::Inconclusive);
        assert_eq!(classify_probe_reply(400, "max_tokens must be positive", "probe-word"), ProbeOutcome::Inconclusive);
        assert_eq!(classify_probe_reply(401, "bad key", "probe-word"), ProbeOutcome::Inconclusive);
        assert_eq!(classify_probe_reply(429, "slow down", "probe-word"), ProbeOutcome::Inconclusive);
    }

    #[test]
    fn probe_bodies_carry_generous_budget_on_every_dialect() {
        let word = "probe-word";
        for kind in [Modality::Image, Modality::Document] {
            for dialect in [
                crate::upstream::Dialect::AnthropicMessages,
                crate::upstream::Dialect::Responses,
                crate::upstream::Dialect::OpenAiChat,
            ] {
                let body = probe_body("m", kind, dialect, &base64_encode(&tiny_png_with_word(word)));
                let budget = body.get("max_output_tokens").or_else(|| body.get("max_tokens"));
                assert_eq!(budget.and_then(Value::as_u64), Some(PROBE_MAX_OUTPUT_TOKENS), "{kind:?}/{dialect:?}: {body}");
            }
        }
    }

    #[test]
    fn bridge_candidates_are_never_probed() {
        let cfg = json!({"duskrouter": {"connections": {
            "claude-bridge": {"type": "claude-bridge"},
            "plain": {"type": "openai-compat"}
        }}});
        let bridge = crate::upstream::Candidate {
            r: autorouter_core_impl::ModelRef { provider: "claude-bridge".into(), model: "claude-x".into(), variant: None, cost_per_1k: None },
            meta: serde_json::Map::new(),
            ..Default::default()
        };
        let plain = crate::upstream::Candidate {
            r: autorouter_core_impl::ModelRef { provider: "plain".into(), model: "m".into(), variant: None, cost_per_1k: None },
            meta: serde_json::Map::new(),
            ..Default::default()
        };
        assert!(is_claude_bridge_candidate(&cfg, &bridge));
        assert!(!is_claude_bridge_candidate(&cfg, &plain));
        // Even a meta-stamped bridge candidate stays unprobed.
        let mut stamped = plain.clone();
        stamped.meta.insert("claudeBridge".into(), json!(true));
        assert!(is_claude_bridge_candidate(&cfg, &stamped));
    }

    #[test]
    fn verdict_overrides_listing_and_expires() {
        let mut row = CatalogRow {
            conn: "c".into(),
            model: "m".into(),
            supports_vision: Some(true),
            supports_document: Some(false),
            ..Default::default()
        };
        let t0 = 1_700_000_000_000i64;
        // Fresh negative overrides a capable listing.
        record_verdict_in_row(&mut row, Modality::Image, &ProbeVerdict { capable: false, at_ms: t0, version: PROBE_VERSION, source: "probe" });
        assert_eq!(effective_support(&row, Modality::Image, t0), Some(false));
        assert!(!needs_probe(&row, Modality::Image, t0));
        // After a day the negative expires back to the listing.
        assert_eq!(effective_support(&row, Modality::Image, t0 + NEGATIVE_TTL_MS + 1), Some(true));
        assert!(needs_probe(&row, Modality::Image, t0 + NEGATIVE_TTL_MS + 1));
        // Old-version negatives expire immediately.
        record_verdict_in_row(&mut row, Modality::Image, &ProbeVerdict { capable: false, at_ms: t0, version: PROBE_VERSION - 1, source: "probe" });
        assert!(needs_probe(&row, Modality::Image, t0));
        // A fresh positive overrides an incapable listing and never expires.
        record_verdict_in_row(&mut row, Modality::Document, &ProbeVerdict { capable: true, at_ms: t0, version: PROBE_VERSION, source: "probe" });
        assert_eq!(effective_support(&row, Modality::Document, t0 + 30 * NEGATIVE_TTL_MS), Some(true));
        assert!(!needs_probe(&row, Modality::Document, t0 + 30 * NEGATIVE_TTL_MS));
        let _ = json!({});
    }

    // E2 fan-out (deterministic, load-insensitive): the fake
    // upstream rendezvouses both sends on a shared `Barrier(2)` —
    // neither completes until BOTH are in flight. Sequential
    // sends could never trip it (bounded generous wait fails the
    // test). Also proves reserve/release accounting returns to
    // zero (no leak) after the round. No wall-clock thresholds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn e2_probe_round_overlaps_slow_sends_without_reserve_leak() {
        #[derive(Clone)]
        struct RendezvousUpstream {
            rendezvous: Arc<tokio::sync::Barrier>,
            in_flight: Arc<std::sync::atomic::AtomicUsize>,
            peak: Arc<std::sync::atomic::AtomicUsize>,
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl crate::upstream::DynUpstreamClient for RendezvousUpstream {
            fn send_boxed<'a>(
                &'a self,
                _ctx: &'a crate::pipeline::SessionContext,
                _target: &'a crate::upstream::Candidate,
                _body: Value,
                _stream: bool,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<crate::upstream::UpstreamStream, crate::upstream::UpstreamError>> + Send + 'a>,
            > {
                Box::pin(async move {
                    self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let now = self.in_flight.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    self.peak.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                    let _ = tokio::time::timeout(Duration::from_secs(30), self.rendezvous.wait()).await;
                    self.in_flight.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    let body: crate::upstream::ByteStream = Box::pin(futures_util::stream::once(async move {
                        Ok::<bytes::Bytes, crate::upstream::UpstreamError>(bytes::Bytes::from_static(b"data: {}"))
                    }));
                    Ok(crate::upstream::UpstreamStream {
                        status: 200,
                        headers: axum::http::HeaderMap::new(),
                        state: crate::upstream::CommitState::Buffering,
                        keepalive_ms: 0,
                        body,
                        meta: crate::upstream::StreamMeta::default(),
                    })
                })
            }

            fn send_boxed_dialect<'a>(
                &'a self,
                ctx: &'a crate::pipeline::SessionContext,
                target: &'a crate::upstream::Candidate,
                body: Value,
                stream: bool,
                _dialect: crate::upstream::Dialect,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<crate::upstream::UpstreamStream, crate::upstream::UpstreamError>> + Send + 'a>,
            > {
                self.send_boxed(ctx, target, body, stream)
            }
        }

        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let conns = vec!["c1".to_string(), "c2".to_string()];
        let mut catalog_conns = Vec::new();
        for id in &conns {
            let mut c = crate::connections::connection_defaults(id, &crate::connections::ConnectionKind::Custom);
            c.base_url = "http://127.0.0.1:11434/v1".to_string();
            catalog_conns.push(c);
        }
        let catalog = Arc::new(crate::catalog::CatalogService::new(store.clone(), catalog_conns));
        for id in &conns {
            let mut row = CatalogRow {
                conn: id.clone(),
                model: "m".into(),
                supports_vision: None,
                supports_document: None,
                ..Default::default()
            };
            record_verdict_in_row(
                &mut row,
                Modality::Image,
                &ProbeVerdict { capable: false, at_ms: now_ms() - NEGATIVE_TTL_MS - 1, version: PROBE_VERSION, source: "probe" },
            );
            store.upsert_catalog(vec![row]).unwrap();

        // Value {} from fake upstream -> parse succeeds, shape check?
            // classify on "{}" text with random word -> Ignored (no word) -> recorded.
        }
        let config = json!({
            "auto": {
                "tiers": {
                    "SIMPLE": [
                        {"provider": "c1", "model": "m"},
                    ]
                }
            }
        });
        let scheduler = Arc::new(ProbeScheduler::new());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let upstream: Arc<dyn crate::upstream::DynUpstreamClient> = Arc::new(RendezvousUpstream {
            rendezvous: Arc::new(tokio::sync::Barrier::new(2)),
            in_flight: in_flight.clone(),
            peak: peak.clone(),
            calls: calls.clone(),
        });
        let recorded = tokio::time::timeout(
            Duration::from_secs(60),
            run_probe_round(&catalog, &scheduler, &config, Some(&upstream)),
        )
        .await
        .unwrap_or_else(|_| panic!(
            "probe round never completed: sends did not overlap \
             (barrier rendezvous requires both in flight; peak={})",
            peak.load(std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = recorded;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "(conn, model) x Image+Document must send (2 slow items)"
        );
        assert_eq!(
            peak.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both probe sends must be in flight simultaneously"
        );
        assert_eq!(
            scheduler.in_flight_count(),
            0,
            "reserve/release must not leak in-flight entries"
        );
        store.shutdown().unwrap();
    }

    // Final-review MEDIUM: a probe task that panics (here the
    // upstream send panics deterministically) must not leak
    // its `try_reserve` slot — the reservation is released by
    // a drop guard — and the fan-out join logs the JoinError
    // instead of silently discarding it. The round still
    // completes; in-flight accounting returns to zero.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn e2_probe_round_releases_reserve_on_task_panic() {
        #[derive(Clone, Default)]
        struct PanicUpstream {
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl crate::upstream::DynUpstreamClient for PanicUpstream {
            fn send_boxed<'a>(
                &'a self,
                _ctx: &'a crate::pipeline::SessionContext,
                _target: &'a crate::upstream::Candidate,
                _body: Value,
                _stream: bool,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<crate::upstream::UpstreamStream, crate::upstream::UpstreamError>> + Send + 'a>,
            > {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async move { panic!("probe send boom") })
            }

            fn send_boxed_dialect<'a>(
                &'a self,
                ctx: &'a crate::pipeline::SessionContext,
                target: &'a crate::upstream::Candidate,
                body: Value,
                stream: bool,
                _dialect: crate::upstream::Dialect,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<crate::upstream::UpstreamStream, crate::upstream::UpstreamError>> + Send + 'a>,
            > {
                self.send_boxed(ctx, target, body, stream)
            }
        }

        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(crate::store::Store::open(dir.path()).unwrap());
        let conns = vec!["c1".to_string(), "c2".to_string()];
        let mut catalog_conns = Vec::new();
        for id in &conns {
            let mut c = crate::connections::connection_defaults(id, &crate::connections::ConnectionKind::Custom);
            c.base_url = "http://127.0.0.1:11434/v1".to_string();
            catalog_conns.push(c);
        }
        let catalog = Arc::new(crate::catalog::CatalogService::new(store.clone(), catalog_conns));
        for id in &conns {
            let mut row = CatalogRow {
                conn: id.clone(),
                model: "m".into(),
                supports_vision: None,
                supports_document: None,
                ..Default::default()
            };
            record_verdict_in_row(
                &mut row,
                Modality::Image,
                &ProbeVerdict { capable: false, at_ms: now_ms() - NEGATIVE_TTL_MS - 1, version: PROBE_VERSION, source: "probe" },
            );
            store.upsert_catalog(vec![row]).unwrap();
        }
        let config = json!({
            "auto": {
                "tiers": {
                    "SIMPLE": [
                        {"provider": "c1", "model": "m"},
                    ]
                }
            }
        });
        let scheduler = Arc::new(ProbeScheduler::new());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let upstream: Arc<dyn crate::upstream::DynUpstreamClient> = Arc::new(PanicUpstream { calls: calls.clone() });
        let recorded = tokio::time::timeout(
            Duration::from_secs(60),
            run_probe_round(&catalog, &scheduler, &config, Some(&upstream)),
        )
        .await
        .unwrap_or_else(|_| panic!("probe round never completed after task panic"));
        let _ = recorded;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both probe items must attempt their (panicking) send"
        );
        assert_eq!(
            scheduler.in_flight_count(),
            0,
            "panicked probe task must not leak its reserve"
        );
        store.shutdown().unwrap();
    }
}
