//! ACP wire framing: NDJSON JSON-RPC 2.0 encode/decode.
//!
//! Ported from `crates/gemini-sidecar/src/acp.rs` (which the next wave
//! deletes with the sidecar crates). Outbound frames are single NDJSON
//! lines with embedded newlines stripped. Inbound accepts both NDJSON
//! lines and LSP-style `Content-Length` frames, hard-caps the buffered
//! bytes, and resyncs past malformed LSP headers instead of stalling.

use serde_json::{json, Value};

/// Hard cap on buffered undecodable agent output. No single ACP frame
/// legitimately approaches this; past it the caller must kill the child
/// rather than buffer forever.
pub const MAX_FRAME_BUFFER: usize = 8 * 1024 * 1024;

/// Inbound classification of one decoded JSON value.
#[derive(Clone, Debug, PartialEq)]
pub enum Inbound {
    /// Response to one of our requests (id matches an outstanding id).
    Response { id: Value, result: Option<Value>, error: Option<Value> },
    /// Agent -> client method call (needs a `result`/`error` reply).
    Request { id: Value, method: String, params: Value },
    /// Agent -> client notification (no reply).
    Notification { method: String, params: Value },
    /// Not a JSON-RPC message we understand; caller decides.
    Other(Value),
}

pub fn classify(msg: &Value) -> Inbound {
    let method = msg.get("method").and_then(|v| v.as_str());
    match (msg.get("id"), method) {
        (Some(id), Some(m)) => Inbound::Request {
            id: id.clone(),
            method: m.to_string(),
            params: msg.get("params").cloned().unwrap_or(Value::Null),
        },
        (Some(id), None) => Inbound::Response {
            id: id.clone(),
            result: msg.get("result").cloned(),
            error: msg.get("error").cloned(),
        },
        (None, Some(m)) => Inbound::Notification {
            method: m.to_string(),
            params: msg.get("params").cloned().unwrap_or(Value::Null),
        },
        _ => Inbound::Other(msg.clone()),
    }
}

pub fn encode_request(id: i64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

pub fn encode_notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

pub fn encode_result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// Serialize one message as a single NDJSON line (no embedded newline).
pub fn encode_frame(msg: &Value) -> String {
    let mut s = serde_json::to_string(msg).unwrap_or_default();
    s.retain(|c| c != '\n' && c != '\r');
    s.push('\n');
    s
}

/// Incremental frame decoder: accepts NDJSON lines and LSP-style
/// `Content-Length: N\r\n\r\n<bytes>` frames transparently. Feed
/// arbitrary chunks; drain complete decoded JSON values.
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        FrameDecoder { buf: Vec::new() }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        // Never grow past the cap: excess bytes dropped (caller kills
        // the child when `buffered()` stays pinned at the cap).
        let room = MAX_FRAME_BUFFER.saturating_sub(self.buf.len());
        self.buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }

    /// Pop the next complete JSON value, if one is buffered.
    pub fn next_value(&mut self) -> Option<Value> {
        // Skip leading whitespace/newlines between frames.
        if let Some(start) = self.buf.iter().position(|b| *b != b'\n' && *b != b'\r' && *b != b' ' && *b != b'\t') {
            if start > 0 {
                self.buf.drain(..start);
            }
        } else {
            self.buf.clear();
            return None;
        }
        if self.buf.starts_with(b"Content-Length:") {
            return self.next_lsp_value();
        }
        let nl = self.buf.iter().position(|b| *b == b'\n')?;
        let line: Vec<u8> = self.buf.drain(..=nl).collect();
        let text = String::from_utf8_lossy(&line);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return self.next_value();
        }
        serde_json::from_str(trimmed).ok()
    }

    fn next_lsp_value(&mut self) -> Option<Value> {
        let header_end = find_subslice(&self.buf, b"\r\n\r\n")?;
        let header = String::from_utf8_lossy(&self.buf[..header_end]).into_owned();
        let mut len: Option<usize> = None;
        for line in header.lines() {
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().ok();
            }
        }
        // Missing/unparsable/oversize length would stall the head of the
        // buffer forever (hopeless bytes keep being waited on). Drop
        // through the terminator and resync at the next frame boundary.
        let Some(len) = len.filter(|n| *n <= MAX_FRAME_BUFFER) else {
            self.buf.drain(..header_end + 4);
            return self.next_value();
        };
        let body_start = header_end + 4;
        // Checked arithmetic: a huge declared length must never wrap
        // into a small drain bound (panic / desync).
        let Some(frame_end) = body_start.checked_add(len) else {
            self.buf.drain(..body_start);
            return self.next_value();
        };
        if self.buf.len() < frame_end {
            return None;
        }
        let body: Vec<u8> = self.buf.drain(..frame_end).skip(body_start).collect();
        serde_json::from_slice(&body).ok()
    }

    pub fn buffered(&self) -> usize {
        self.buf.len()
    }
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn encode_frame_is_single_line_ndjson() {
        let v = encode_request(7, "initialize", json!({"protocolVersion": 1}));
        let f = encode_frame(&v);
        assert!(f.ends_with('\n'));
        assert_eq!(f.matches('\n').count(), 1, "exactly one newline: {f:?}");
        let parsed: Value = serde_json::from_str(f.trim()).unwrap();
        assert_eq!(parsed["jsonrpc"], "2.0");
        assert_eq!(parsed["id"], 7);
        assert_eq!(parsed["method"], "initialize");
        assert_eq!(parsed["params"]["protocolVersion"], 1);
    }

    #[test]
    fn encode_frame_strips_embedded_newlines() {
        // Text with newlines must never break NDJSON framing: the
        // serialized frame carries exactly one newline (the terminator).
        // serde escapes \n inside strings, so the value round-trips.
        let v = json!({"jsonrpc": "2.0", "id": 1, "result": {"text": "a\nb\r\nc"}});
        let f = encode_frame(&v);
        assert_eq!(f.matches('\n').count(), 1, "single-line frame: {f:?}");
        assert!(f.ends_with('\n'));
        let parsed: Value = serde_json::from_str(f.trim()).unwrap();
        assert_eq!(parsed["result"]["text"], "a\nb\r\nc");
    }

    #[test]
    fn classify_request_response_notification() {
        let req: Value = serde_json::from_str(r#"{"jsonrpc":"2.0","id":5,"method":"session/request_permission","params":{"sessionId":"s1"}}"#).unwrap();
        match classify(&req) {
            Inbound::Request { id, method, .. } => {
                assert_eq!(id, 5);
                assert_eq!(method, "session/request_permission");
            }
            other => panic!("expected Request, got {other:?}"),
        }
        let resp: Value = serde_json::from_str(r#"{"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}"#).unwrap();
        match classify(&resp) {
            Inbound::Response { id, result, .. } => {
                assert_eq!(id, 2);
                assert_eq!(result.unwrap()["stopReason"], "end_turn");
            }
            other => panic!("expected Response, got {other:?}"),
        }
        let notif: Value = serde_json::from_str(r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}}"#).unwrap();
        match classify(&notif) {
            Inbound::Notification { method, .. } => assert_eq!(method, "session/update"),
            other => panic!("expected Notification, got {other:?}"),
        }
    }

    #[test]
    fn decoder_ndjson_split_chunks() {
        let mut d = FrameDecoder::new();
        d.feed(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n{\"jsonrpc\":\"2.0\",\"method\":\"session/up");
        let v1 = d.next_value().expect("first frame");
        assert_eq!(v1["id"], 1);
        assert!(d.next_value().is_none(), "partial second line must wait for rest");
        d.feed(b"date\",\"params\":{}}\n");
        let v2 = d.next_value().expect("second frame after rest chunk");
        assert_eq!(v2["method"], "session/update");
    }

    #[test]
    fn decoder_skips_blank_lines() {
        let mut d = FrameDecoder::new();
        d.feed(b"\n\n{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}\n\n");
        let v = d.next_value().expect("frame after blank lines");
        assert_eq!(v["id"], 3);
        assert!(d.next_value().is_none());
    }

    #[test]
    fn decoder_lsp_content_length_framing() {
        let body = r#"{"jsonrpc":"2.0","id":9,"result":{"ok":true}}"#;
        let frame = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        let mut d = FrameDecoder::new();
        d.feed(frame.as_bytes());
        let v = d.next_value().expect("lsp frame");
        assert_eq!(v["id"], 9);
        assert_eq!(v["result"]["ok"], true);
        assert!(d.next_value().is_none());
    }

    #[test]
    fn decoder_lsp_split_chunks() {
        let body = r#"{"jsonrpc":"2.0","id":9,"result":{"ok":true}}"#;
        let frame = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        let bytes = frame.as_bytes();
        let mut d = FrameDecoder::new();
        d.feed(&bytes[..bytes.len() - 3]);
        assert!(d.next_value().is_none(), "partial LSP body must wait");
        d.feed(&bytes[bytes.len() - 3..]);
        let v = d.next_value().expect("complete lsp frame");
        assert_eq!(v["id"], 9);
    }

    #[test]
    fn frame_decoder_caps_buffer_and_resyncs_bad_lsp_header() {
        // Oversize / unparsable Content-Length must not stall the buffer
        // head forever: decoder drops the bad header and resyncs.
        let mut d = FrameDecoder::new();
        d.feed(b"Content-Length: 999999999\r\n\r\n");
        d.feed(b"{\"jsonrpc\":\"2.0\",\"id\":42,\"result\":{}}\n");
        let v = d.next_value().expect("resync NDJSON frame after oversize header");
        assert_eq!(v["id"], 42);

        let mut d2 = FrameDecoder::new();
        d2.feed(b"Content-Length: abc\r\n\r\n");
        d2.feed(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n");
        let v2 = d2.next_value().expect("resync header without length");
        assert_eq!(v2["id"], 7);

        let mut d3 = FrameDecoder::new();
        d3.feed(&vec![b'x'; MAX_FRAME_BUFFER + 1024]);
        assert!(d3.buffered() <= MAX_FRAME_BUFFER, "buffer capped at MAX_FRAME_BUFFER");

        let mut d4 = FrameDecoder::new();
        d4.feed(b"Content-Length: 18446744073709551615\r\n\r\n");
        d4.feed(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n");
        assert_eq!(d4.next_value().expect("overflow length resync")["id"], 1);
    }
}
