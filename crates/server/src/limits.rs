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

use std::borrow::Cow;

use axum::http::HeaderMap;
use serde_json::Value;

/// Upper bound on any provider-stated reset (24 h): absurd prose or a
/// bogus structured field must never bench a model for weeks.
pub const MAX_STATED_RESET_SECS: u64 = 86_400;

/// Seconds until the provider-stated reset, per the §25 chain.
/// First match wins; `None` when no provider signal exists.
pub fn stated_reset_seconds(headers: &HeaderMap, body_text: &str, now_ms: u64) -> Option<u64> {
    stated_reset_seconds_uncapped(headers, body_text, now_ms)
        .map(|s| s.min(MAX_STATED_RESET_SECS))
}

fn stated_reset_seconds_uncapped(headers: &HeaderMap, body_text: &str, now_ms: u64) -> Option<u64> {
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
    // (4) Explicit reset time in the provider's message, never from
    // unrelated body fields (echoed prompts, request ids, docs links).
    message_reset_seconds(&error_message_text(body_text), now_ms)
}

fn error_message_text(body_text: &str) -> Cow<'_, str> {
    match serde_json::from_str::<Value>(body_text)
        .ok()
        .and_then(|v| {
            v.pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| v.get("message").and_then(Value::as_str))
                .map(str::to_string)
        }) {
        Some(msg) => Cow::Owned(msg.to_string()),
        None => Cow::Borrowed(body_text),
    }
}

/// Step (4) of the §25 chain: an explicit reset in the message text.
/// Two shapes, both explicit (never invented): a relative-duration
/// phrase ("resets in 1 hour 20 minutes", "try again in 2h", "retry
/// after 1800 seconds", "available in ...", "wait ...") or an RFC3339
/// timestamp gated on a named window (`hour`/`weekly`/`monthly`/...)
/// so a stray timestamp never cools.
fn message_reset_seconds(text: &str, now_ms: u64) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    if let Some(secs) = relative_reset_seconds(&lower) {
        return Some(secs);
    }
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

/// Relative-duration reset phrase ("resets in 1 hour 20 minutes",
/// "try again in 2h", "retry after 1800 seconds", ...). The phrase
/// itself is the explicit reset signal.
fn relative_reset_seconds(lower: &str) -> Option<u64> {
    for phrase in ["resets in", "try again in", "retry after", "available in", "wait"] {
        let Some(pos) = lower.find(phrase) else { continue };
        // Word boundary on both sides: "await"/"waiting" is not "wait".
        if lower[..pos]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            continue;
        }
        let after = &lower[pos + phrase.len()..];
        if after
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            continue;
        }
        let rest = after.trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, ':' | '=' | '~' | '>' | '-' | '(')
        });
        if let Some(secs) = parse_human_duration_secs(rest) {
            return Some(secs);
        }
    }
    None
}

/// Human duration ("1 hour 20 minutes", "2h", "1800 seconds", "45s").
fn parse_human_duration_secs(s: &str) -> Option<u64> {
    let mut rest = s.trim_start();
    let mut total = 0f64;
    let mut any = false;
    loop {
        rest = rest.trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, ',' | ';' | '+' | '&' | '(')
        });
        if rest.starts_with("and")
            && rest[3..].chars().next().is_none_or(|c| c.is_whitespace() || c.is_ascii_digit())
        {
            rest = rest[3..].trim_start();
        }
        let num_end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        if num_end == 0 {
            break;
        }
        let Ok(n) = rest[..num_end].parse::<f64>() else { break };
        if !n.is_finite() || n < 0.0 {
            break;
        }
        rest = rest[num_end..].trim_start();
        let unit_end = rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        let unit = &rest[..unit_end];
        let mult = match unit {
            "" | "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
            "d" | "day" | "days" => 86_400.0,
            "w" | "week" | "weeks" => 604_800.0,
            _ => break,
        };
        rest = &rest[unit_end..];
        total += n * mult;
        any = true;
        // A bare number is only accepted as the whole phrase ("wait 30").
        if unit.is_empty() && !rest.trim().is_empty() {
            any = false;
            break;
        }
    }
    if any && total > 0.0 {
        let secs = total.ceil();
        (secs.is_finite() && secs <= MAX_STATED_RESET_SECS as f64).then_some(secs as u64)
    } else {
        None
    }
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

    #[test]
    fn message_reset_relative_durations() {
        let now = 1_798_056_000_000u64;
        let h = HeaderMap::new();
        let cases: &[(&str, Option<u64>)] = &[
            (
                "5-hour limit reached; resets in 1 hour 20 minutes",
                Some(4_800),
            ),
            ("try again in 2h", Some(7_200)),
            ("retry after 1800 seconds", Some(1_800)),
            ("available in 15 minutes", Some(900)),
            ("please wait 45s", Some(45)),
            ("try again in 2h30m", Some(9_000)),
            ("resets in 1h 20m", Some(4_800)),
            // No duration after the phrase, or no phrase at all: never invented.
            ("resets in the next window", None),
            ("waiting for capacity", None),
            ("slow down", None),
        ];
        for (msg, expect) in cases {
            let body = serde_json::json!({"error": {"message": msg}}).to_string();
            assert_eq!(
                stated_reset_seconds(&h, &body, now),
                *expect,
                "message: {msg}"
            );
        }
    }

    #[test]
    fn stated_reset_is_bounded_and_ignores_unrelated_body_prose() {
        let now = 1_798_056_000_000u64;
        let h = HeaderMap::new();
        let cases: &[(&str, Option<u64>)] = &[
            ("{\"error\":{\"message\":\"please wait 100000000000 days\"}}", None),
            ("{\"error\":{\"message\":\"5-hour limit; resets in 30 days\"}}", None),
            ("{\"error\":{\"message\":\"await 45s\"}}", None),
            ("{\"error\":{\"message\":\"waiting for capacity, resets in 90s\"}}", Some(90)),
            (
                "{\"error\":{\"message\":\"try again in 90s\"},\"echo\":\"wait 100000000000 days\"}",
                Some(90),
            ),
            ("{\"resets_in_seconds\": 999999999999}", Some(MAX_STATED_RESET_SECS)),
        ];
        for (body, expect) in cases {
            assert_eq!(stated_reset_seconds(&h, body, now), *expect, "body: {body}");
        }
    }
}
