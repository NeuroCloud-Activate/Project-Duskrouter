//! Plan Task 17 (decisions §25): Provider-reset parser (provider-stated
//! cooldowns and limits).
//!
//! Principle: when a provider states when capacity returns, DuskRouter
//! honors that time to the second; no guessed cooldown overrides a
//! stated one. Signal precedence (first match wins):
//! 1. structured reset fields in the error body (`resets_in_seconds` /
//!    `resets_at` / `reset_at` / `retry_after` / `retry_after_ms`);
//! 2. `Retry-After` header (seconds, HTTP-date, Go duration) or
//!    `retry-after-ms`;
//! 3. provider reset headers (`anthropic-ratelimit-*-reset`,
//!    `x-ratelimit-reset*`);
//! 4. an explicit RFC3339 reset time in the message text, only when a
//!    named window/limit is also present (`5-hour`, `weekly`, ...).
//! The parser never invents a reset time: no signal -> `None`, and the
//! failover walker falls back to its 240 s error-class cooldown.

use axum::http::HeaderMap;
use serde_json::Value;

/// Seconds until the provider-stated reset, per the §25 chain.
/// First match wins; `None` when no provider signal exists.
pub fn stated_reset_seconds(headers: &HeaderMap, body_text: &str, now_ms: u64) -> Option<u64> {
    if let Some(v) = body_reset_seconds(body_text, now_ms) {
        return Some(v);
    }
    // Retry-After / retry-after-ms (seconds, HTTP-date, or ms).
    if let Some(ms) = header_str(headers, "retry-after-ms") {
        if let Ok(v) = ms.parse::<u64>() {
            return Some(v.div_ceil(1000).max(1));
        }
    }
    if let Some(raw) = header_str(headers, "retry-after") {
        if let Some(v) = parse_retry_after_value(&raw, now_ms) {
            return Some(v);
        }
    }
    // Provider reset headers (Anthropic RFC3339 timestamps, OpenAI durations).
    for name in [
        "anthropic-ratelimit-requests-reset",
        "anthropic-ratelimit-tokens-reset",
        "anthropic-ratelimit-input-tokens-reset",
        "anthropic-ratelimit-output-tokens-reset",
        "x-ratelimit-reset-requests",
        "x-ratelimit-reset-tokens",
        "x-ratelimit-reset",
    ] {
        if let Some(raw) = header_str(headers, name) {
            if let Some(v) = parse_retry_after_value(&raw, now_ms) {
                return Some(v);
            }
        }
    }
    // (4) Explicit reset time in the message text, only with a named
    // window/limit present (decisions §25) -- never invented.
    message_reset_seconds(body_text, now_ms)
}

/// Step (4) of the §25 chain: an RFC3339 timestamp in free text,
/// gated on a named window (`hour`/`weekly`/`monthly`/`daily`/
/// `window`/`limit`/`quota`) so a stray timestamp never cools.
fn message_reset_seconds(text: &str, now_ms: u64) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    if !["hour", "weekly", "monthly", "daily", "window", "limit", "quota"]
        .iter()
        .any(|w| lower.contains(w))
    {
        return None;
    }
    for token in text.split(|c: char| c.is_whitespace()) {
        let tok = token.trim_matches(|c: char| {
            matches!(c, '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | ':')
        });
        if tok.len() < 18 {
            continue;
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(tok) {
            let target_ms = dt.timestamp_millis();
            return Some(if target_ms > now_ms as i64 {
                ((target_ms - now_ms as i64) / 1000) as u64
            } else {
                0
            });
        }
    }
    None
}

fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// Parses Go/OpenAI duration strings (`2m30s`, `500ms`, `1h`, `1.5s`).
fn parse_duration_secs(raw: &str) -> Option<u64> {
    let mut rest = raw.trim();
    if rest.is_empty() {
        return None;
    }
    let mut total = 0f64;
    let mut seen = false;
    while !rest.is_empty() {
        let num_end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
        if num_end == 0 {
            return None;
        }
        let n: f64 = rest[..num_end].parse().ok()?;
        let (mult, consumed) = if rest[num_end..].starts_with("ms") {
            (0.001, 2)
        } else if rest[num_end..].starts_with("\u{00b5}s") {
            (0.000_001, 2)
        } else if rest[num_end..].starts_with("us") {
            (0.000_001, 2)
        } else if rest[num_end..].starts_with("ns") {
            (0.000_000_001, 2)
        } else if rest[num_end..].starts_with('h') {
            (3600.0, 1)
        } else if rest[num_end..].starts_with('m') {
            (60.0, 1)
        } else if rest[num_end..].starts_with('s') {
            (1.0, 1)
        } else {
            return None;
        };
        seen = true;
        total += n * mult;
        rest = rest[num_end + consumed..].trim();
    }
    if seen {
        Some(total.ceil() as u64)
    } else {
        None
    }
}

fn parse_retry_after_value(raw: &str, now_ms: u64) -> Option<u64> {
    let raw = raw.trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(secs);
    }
    if let Some(secs) = parse_duration_secs(raw) {
        return Some(secs);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        let target_ms = dt.timestamp_millis();
        return Some(if target_ms > now_ms as i64 { ((target_ms - now_ms as i64) / 1000) as u64 } else { 0 });
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) {
        let target_ms = dt.timestamp_millis();
        return Some(if target_ms > now_ms as i64 { ((target_ms - now_ms as i64) / 1000) as u64 } else { 0 });
    }
    None
}

fn body_reset_seconds(body_text: &str, now_ms: u64) -> Option<u64> {
    let parsed: Value = serde_json::from_str(body_text).ok()?;
    let mut stack: Vec<&Value> = vec![&parsed];
    while let Some(v) = stack.pop() {
        if let Some(obj) = v.as_object() {
            for key in ["resets_in_seconds", "retry_after", "resets_at", "reset_at", "retry_after_ms"] {
                if let Some(found) = obj.get(key) {
                    if key == "retry_after_ms" {
                        if let Some(ms) = found.as_u64() {
                            return Some(ms.div_ceil(1000).max(1));
                        }
                        if let Some(ms) = found.as_f64() {
                            if ms.is_finite() && ms >= 0.0 {
                                return Some((ms / 1000.0).ceil() as u64);
                            }
                        }
                        continue;
                    }
                    if let Some(secs) = found.as_u64() {
                        return Some(secs);
                    }
                    if let Some(f) = found.as_f64() {
                        if f.is_finite() && f >= 0.0 {
                            return Some(f.ceil() as u64);
                        }
                    }
                    if let Some(s) = found.as_str() {
                        if key == "resets_at" || key == "reset_at" {
                            if let Ok(secs) = s.parse::<u64>() {
                                if secs >= 10_000_000_000 {
                                    // Epoch milliseconds.
                                    if secs > now_ms {
                                        return Some((secs - now_ms) / 1000);
                                    }
                                    return Some(0);
                                }
                                if secs * 1000 > now_ms {
                                    return Some((secs * 1000 - now_ms) / 1000);
                                }
                                return Some(0);
                            }
                            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                                let target_ms = dt.timestamp_millis();
                                if target_ms > now_ms as i64 {
                                    return Some(((target_ms - now_ms as i64) / 1000) as u64);
                                }
                                return Some(0);
                            }
                        }
                        if let Some(secs) = parse_retry_after_value(s, now_ms) {
                            return Some(secs);
                        }
                    }
                }
            }
            for child in obj.values() {
                stack.push(child);
            }
        } else if let Some(arr) = v.as_array() {
            for child in arr {
                stack.push(child);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // §25 precedence chain in one place: (1) body fields >
    // (2) Retry-After/retry-after-ms > (3) provider reset headers >
    // (4) message text with a named window. No signal -> None.
    #[test]
    fn stated_reset_precedence_chain() {
        let now = 1_798_056_000_000u64; // 2026-12-23T20:00:00Z
        // (1) body resets_in_seconds beats (2) Retry-After header.
        let mut h = HeaderMap::new();
        h.insert("retry-after", "30".parse().unwrap());
        assert_eq!(
            stated_reset_seconds(&h, "{\"resets_in_seconds\": 90}", now),
            Some(90)
        );
        // (2) Retry-After beats (3) provider reset header.
        let mut h2 = HeaderMap::new();
        h2.insert("retry-after", "30".parse().unwrap());
        h2.insert(
            "anthropic-ratelimit-requests-reset",
            "2026-12-23T20:00:45Z".parse().unwrap(),
        );
        assert_eq!(stated_reset_seconds(&h2, "{}", now), Some(30));
        // (2b) retry-after-ms (2500 ms -> 3 s).
        let mut h2b = HeaderMap::new();
        h2b.insert("retry-after-ms", "2500".parse().unwrap());
        assert_eq!(stated_reset_seconds(&h2b, "{}", now), Some(3));
        // (3) provider reset header when nothing above it.
        let mut h3 = HeaderMap::new();
        h3.insert(
            "anthropic-ratelimit-requests-reset",
            "2026-12-23T20:00:45Z".parse().unwrap(),
        );
        assert_eq!(stated_reset_seconds(&h3, "{}", now), Some(45));
        // (4) explicit time in message text with a named window.
        let msg = "{\"error\":{\"message\":\"5-hour usage limit reached; resets at 2026-12-23T20:01:00Z\"}}";
        assert_eq!(
            stated_reset_seconds(&HeaderMap::new(), msg, now),
            Some(60)
        );
        // (4) gated: a bare timestamp without a named window is not a
        // provider-stated reset (never invented).
        let bare = "{\"error\":{\"message\":\"failed at 2026-12-23T20:01:00Z\"}}";
        assert_eq!(stated_reset_seconds(&HeaderMap::new(), bare, now), None);
        // No signal anywhere -> None (240 s fallback lives in failover).
        assert_eq!(
            stated_reset_seconds(&HeaderMap::new(), "{\"error\":{\"message\":\"slow down\"}}", now),
            None
        );
    }
}
