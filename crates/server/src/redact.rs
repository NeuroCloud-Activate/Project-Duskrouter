//! Plan Task 6: Redactor + JE `sanitizeText`/`truncateState` (UTF-16, ASCII classes).

use regex::Regex;
use std::sync::LazyLock;

const REDACTED: &str = "[REDACTED]";

/// UTF-16 code-unit budget for struggle state (`MAX_STATE_CHARS` in `jev.mjs`).
pub const MAX_STATE_UNITS: usize = 8000;

// Six replacements in exact §20.2 / jev.mjs:73-78 order. `(?-u:\b)` / `(?-u:\w)` pin
// JS non-unicode ASCII word boundaries so 'é' adjacent to a key stays untouched.
static SANITIZE_RULES: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
    [
        (r"(?is)<system-reminder>.*?</system-reminder>", ""),
        (
            r"(?s)-----BEGIN [^-]*PRIVATE KEY-----.*?(?:-----END [^-]*PRIVATE KEY-----|$)",
            REDACTED,
        ),
        (r"(?i)(?-u:\b)Bearer\s+\S+", REDACTED),
        (
            r"(?i)(?-u:\b)(password|passwd|secret|api[_-]?key|access[_-]?token|auth[_-]?token)(?-u:\b)\s*[:=]\s*\S+",
            "${1}=[REDACTED]",
        ),
        (
            r"(?-u:\b(?:sk-[A-Za-z0-9_-]{8,}|ghp_[A-Za-z0-9]{8,}|github_pat_[A-Za-z0-9_]{8,}|AKIA[0-9A-Z]{12,}|xox[baprs]-[A-Za-z0-9-]{8,}|AIza[0-9A-Za-z_-]{8,})\b)",
            REDACTED,
        ),
        (r"(?-u:[\w.+-]+@[\w-]+\.[\w.]+)", REDACTED),
    ]
    .into_iter()
    .map(|(pat, rep)| (Regex::new(pat).expect("valid sanitize regex"), rep))
    .collect()
});

static SCRUB_RULES: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
    // Spec §6.1 redactor set. Authorization value stops at quote/comma/brace so JSON stays valid.
    [
        (r#"(?i)(Authorization["']?\s*[:=]\s*["']?)[^"'\r\n,}]+"#, "${1}[REDACTED]"),
        (r"(?i)(?-u:\b)Bearer\s+\S+", REDACTED),
        (r"oc_sk_\w+", REDACTED),
        (r"sk-[A-Za-z0-9_-]{8,}", REDACTED),
        (r"nvapi-\S+", REDACTED),
        (r"AIza\w{10,}", REDACTED),
        // Harness session ids (raw `ses_*` and ses_-shaped aliases
        // alike) never survive an error scrub: stored/returned error
        // bodies must not carry a caller identity downstream.
        (r"(?-u:ses_[A-Za-z0-9_-]{6,})", "[session-id]"),
    ]
    .into_iter()
    .map(|(pat, rep)| (Regex::new(pat).expect("valid scrub regex"), rep))
    .collect()
});

/// Log/error secret redactor: strips known literal secrets plus credential patterns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Redactor {
    pub secrets: Vec<String>,
}

impl Redactor {
    pub fn new(secrets: Vec<String>) -> Self {
        Self { secrets }
    }

    pub fn scrub(&self, text: &str) -> String {
        let mut s = text.to_owned();
        for secret in &self.secrets {
            if !secret.is_empty() {
                s = s.replace(secret.as_str(), REDACTED);
            }
        }
        for (re, rep) in SCRUB_RULES.iter() {
            s = re.replace_all(&s, *rep).into_owned();
        }
        s
    }
}

/// JS `sanitizeText` parity: six ordered replacements with ASCII `\b`/`\w`.
pub fn sanitize_text(text: &str) -> String {
    let mut s = text.to_owned();
    for (re, rep) in SANITIZE_RULES.iter() {
        s = re.replace_all(&s, *rep).into_owned();
    }
    s
}

/// Keep last 8000 UTF-16 code units without splitting a surrogate pair.
///
/// Matches JS `s.slice(s.length - 8000)` except when the cut falls on the low half of a
/// surrogate pair: that lone low surrogate is dropped so 7,999 units are returned (<=1
/// UTF-16 code-unit drift vs JS, which would emit an unpaired surrogate).
pub fn truncate_state(state: &str) -> String {
    let units: Vec<u16> = state.encode_utf16().collect();
    if units.len() <= MAX_STATE_UNITS {
        return state.to_owned();
    }
    let mut start = units.len() - MAX_STATE_UNITS;
    if (0xDC00..=0xDFFF).contains(&units[start]) {
        start += 1;
    }
    String::from_utf16_lossy(&units[start..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn sanitize_parity_tricky_inputs() {
        // (1) <system-reminder> strip runs first (case-insensitive, DOTALL, non-greedy).
        assert_eq!(
            sanitize_text("before<system-reminder>api_key=inside\nblock</system-reminder>after"),
            "beforeafter"
        );
        assert_eq!(
            sanitize_text("<SYSTEM-REMINDER>a</SYSTEM-REMINDER><system-reminder>b</system-reminder>x"),
            "x"
        );
        assert_eq!(
            sanitize_text("<system-reminder>one</system-reminder>mid<system-reminder>two</system-reminder>"),
            "mid"
        );

        // (2) PEM private keys, closed and unclosed, case-sensitive BEGIN.
        assert_eq!(
            sanitize_text("key:\n-----BEGIN RSA PRIVATE KEY-----\nMIIabc\n-----END RSA PRIVATE KEY-----\nok"),
            "key:\n[REDACTED]\nok"
        );
        assert_eq!(
            sanitize_text("-----BEGIN OPENSSH PRIVATE KEY-----\nunclosed body\nstill key"),
            "[REDACTED]"
        );
        assert_eq!(sanitize_text("-----BEGIN PRIVATE KEY-----"), "[REDACTED]");

        // (3) Bearer tokens, case-insensitive, ASCII \b.
        assert_eq!(sanitize_text("Authorization: Bearer abc.def-123"), "Authorization: [REDACTED]");
        assert_eq!(sanitize_text("bearer\ttok123"), "[REDACTED]");
        assert_eq!(sanitize_text("éBearer tok123"), "é[REDACTED]");

        // (4) key: value pairs -> $1=[REDACTED]; \s* spans newlines.
        assert_eq!(sanitize_text("api_key:\nsecret123"), "api_key=[REDACTED]");
        assert_eq!(sanitize_text("password = hunter2"), "password=[REDACTED]");
        assert_eq!(sanitize_text("PASSWD: xyz"), "PASSWD=[REDACTED]");
        assert_eq!(sanitize_text("api-key: abc"), "api-key=[REDACTED]");
        assert_eq!(sanitize_text("apikey=abc"), "apikey=[REDACTED]");
        assert_eq!(sanitize_text("access_token: t0k3n"), "access_token=[REDACTED]");
        assert_eq!(sanitize_text("auth-token=xyz"), "auth-token=[REDACTED]");
        assert_eq!(sanitize_text("secret: s3cr3t"), "secret=[REDACTED]");

        // (5) token formats -> [REDACTED].
        assert_eq!(sanitize_text("key sk-abcdefgh12345678 end"), "key [REDACTED] end");
        assert_eq!(sanitize_text("ghp_abcdefghijkl"), "[REDACTED]");
        assert_eq!(sanitize_text("github_pat_abcdefgh_123"), "[REDACTED]");
        assert_eq!(sanitize_text("AKIAIOSFODNN7EXAMPLE"), "[REDACTED]");
        assert_eq!(sanitize_text("xoxb-12345678-abcdef"), "[REDACTED]");
        assert_eq!(sanitize_text("AIzaSyA123456789_-abc"), "[REDACTED]");
        assert_eq!(sanitize_text("sk-short"), "sk-short");

        // (6) email -> [REDACTED].
        assert_eq!(
            sanitize_text("mail user.name+tag@example.co.uk now"),
            "mail [REDACTED] now"
        );

        // ASCII \b and \w parity with JS: 'é' is non-word in JS, so 'é' is left intact.
        assert_eq!(sanitize_text("éapi_key: hunter2"), "éapi_key=[REDACTED]");
        assert_eq!(sanitize_text("café secret: x"), "café secret=[REDACTED]");
        assert_eq!(sanitize_text("ésk-abcdefgh123"), "é[REDACTED]");
        assert_eq!(sanitize_text("éa@b.com"), "é[REDACTED]");
        assert_eq!(sanitize_text("café"), "café");
    }

    #[test]
    fn sanitize_runs_per_message_before_windowing() {
        let raw = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test-vectors/jev_s10/hook_vectors.json"
        ))
        .expect("read hook_vectors.json");
        let cases: Vec<Value> = serde_json::from_str(&raw).expect("parse hook_vectors.json");
        assert_eq!(cases.len(), 14);

        for case in &cases {
            let name = case["name"].as_str().unwrap_or("<unnamed>");
            let msgs = case["messages"].as_array().expect("messages array");
            for m in msgs {
                if let Some(text) = m["content"].as_str() {
                    assert_eq!(sanitize_text(text), text, "message identity in {name}");
                }
            }
            for field in ["ask", "prior", "assistant_tail", "state"] {
                let text = case["expected"][field].as_str().expect("string field");
                assert_eq!(sanitize_text(text), text, "expected.{field} identity in {name}");
            }
        }
    }

    #[test]
    fn redactor_plants_never_echo() {
        let sk = "sk-test-supersecret-1234567890";
        let oc = "oc_sk_plantedSuperSecret987654321";
        let custom = "custom-planted-value-987";
        let short_custom = "tiny-secret";
        let redactor = Redactor::new(vec![
            sk.to_owned(),
            oc.to_owned(),
            custom.to_owned(),
            short_custom.to_owned(),
            String::new(), // empty secrets must never be "replaced"
        ]);

        let err = format!(
            "401 Unauthorized: upstream echoed Authorization: Bearer {sk}\n\
             retry with key={oc} and {sk} plus {custom} or {short_custom}\n\
             also nvapi-ABCDEF123456 AIza1234567890abcd Bearer plainbearertoken"
        );
        let out = redactor.scrub(&err);
        for needle in [sk, oc, custom, short_custom, "plainbearertoken", "nvapi-ABCDEF123456", "AIza1234567890abcd"] {
            assert!(!out.contains(needle), "leaked {needle} in {out}");
        }
        assert!(out.contains("401 Unauthorized"));
        assert!(out.contains("[REDACTED]"));
        assert!(redactor.scrub("clean text stays clean") == "clean text stays clean");

        // JSON error bodies remain valid JSON after scrubbing.
        let json_body = format!(r#"{{"error":"bad key","Authorization":"Bearer {sk}"}}"#);
        let scrubbed = redactor.scrub(&json_body);
        let parsed: Value = serde_json::from_str(&scrubbed).expect("scrub keeps JSON valid");
        assert_eq!(parsed["error"], "bad key");
        assert!(!scrubbed.contains(sk));

        // Pattern-only redactor (no configured literal secrets) still catches sk-/oc_sk_.
        let default_redactor = Redactor::default();
        let out2 = default_redactor.scrub(&format!("{sk} {oc}"));
        assert!(!out2.contains(sk) && !out2.contains(oc));
    }

    #[test]
    fn error_scrub_removes_session_ids() {
        // Stored/returned error bodies must never carry a caller or
        // aliased session id downstream (raw or alias shape).
        let sid = format!("ses_{}", "abc123def456");
        let parent = format!("ses_{}", "parent789xyz0");
        let redactor = Redactor::default();
        let out = redactor.scrub(&format!(
            "429 for x-opencode-session: {sid} (parent {parent})"
        ));
        assert!(!out.contains(&sid), "raw id leaked: {out}");
        assert!(!out.contains(&parent), "parent id leaked: {out}");
        assert!(out.contains("[session-id]"), "marker missing: {out}");
        assert!(out.contains("429"), "status kept: {out}");
        // JSON error bodies stay parseable and clean.
        let json_body = format!(r#"{{"error":{{"message":"session {sid} rejected"}}}}"#);
        let scrubbed = Redactor::default().scrub(&json_body);
        assert!(!scrubbed.contains(&sid), "json id leaked: {scrubbed}");
        assert!(serde_json::from_str::<Value>(&scrubbed).is_ok(), "invalid JSON: {scrubbed}");
        // An id adjacent to non-word chars still scrubs; prose is untouched.
        assert_eq!(Redactor::default().scrub("clean prompt text"), "clean prompt text");
    }

    #[test]
    fn truncate_state_utf16_tail_and_surrogate_boundary() {
        // Short strings returned unchanged.
        assert_eq!(truncate_state("hello\nworld"), "hello\nworld");
        // Byte length > 8000 but UTF-16 length == 8000: unchanged (must not use byte .len()).
        let eight_thousand_e = "é".repeat(8000);
        assert_eq!(eight_thousand_e.len(), 16000);
        assert_eq!(truncate_state(&eight_thousand_e), eight_thousand_e);

        // Pure ASCII long string keeps last 8000 UTF-16 units.
        let ascii = format!("{}rest", "x".repeat(8000));
        let t = truncate_state(&ascii);
        assert_eq!(t.encode_utf16().count(), 8000);
        assert_eq!(t, ascii[4..]); // drops 4 leading 'x' chars

        // Cut lands on HIGH surrogate: whole pair kept, exactly 8000 UTF-16 units (0 drift).
        let high_cut = format!("{}🚀{}", "x".repeat(7999), "b".repeat(7998));
        assert_eq!(high_cut.encode_utf16().count(), 15999);
        let t_high = truncate_state(&high_cut);
        assert_eq!(t_high, format!("🚀{}", "b".repeat(7998)));
        assert_eq!(t_high.encode_utf16().count(), 8000);

        // Cut lands on LOW surrogate: lone low surrogate dropped (7999 units, <=1 drift vs JS).
        let low_cut = format!("{}🚀{}", "x".repeat(7999), "b".repeat(7999));
        assert_eq!(low_cut.encode_utf16().count(), 16000);
        let t_low = truncate_state(&low_cut);
        assert_eq!(t_low, "b".repeat(7999));
        assert_eq!(t_low.encode_utf16().count(), 7999);
        assert!(t_low.is_char_boundary(0));
    }
}
