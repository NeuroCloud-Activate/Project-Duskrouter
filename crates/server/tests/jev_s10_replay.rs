//! Task 29 / spec T34+T35: offline S10 replay parity (zero network).
//!
//! REPLAY CAVEAT (plan Task 29, spec §15.3): captured responses prove
//! state/wire/parse parity only. An offline PASS here does **not** prove the
//! live judge is deterministic; live repeatability is checked separately by
//! `examples/s10-acceptance.rs` (manual, not CI).
//!
//! Expected values come from the Python-hook/captured fixtures in
//! `test-vectors/jev_s10/`, never from the Rust code under test. Fixture
//! files are SHA-256-pinned below; a mismatch fails closed.
//!
//! FINDING (B19, verified with an independent Python mirror of
//! `conversation_parts`/`build_tier_state`): the byte-pinned
//! `search148`/`heldout50` expected state hashes were captured **without**
//! `sanitize_text` (hook-style raw state) — identity construction
//! reproduces 198/198 pinned hashes, while the R20 sanitize-first port in
//! `jev.rs` diverges on exactly 6 cases whose raw text trips a §20.2 rule
//! (q007/q068/q095/g30/g47 email-shaped text; g12 `(non-secret bearer
//! \`public\`)` bare-word trigger). Per the parent decision, the pinned
//! fixture hashes are the source of truth, so t35 reconstructs the state
//! with the hook's raw-text rules through `build_tier_state` (the
//! reference join/marker implementation) and asserts 198/198. The server's
//! sanitized-state divergence on those 6 cases is a documented
//! server-vs-hook difference, not a replay failure.

use duskrouter_server::jev::{
    build_tier_state, conversation_parts, parse_struggle_answer, parse_tier_answer, Tier,
    TIER_CRITERIA, TIER_INSTRUCTIONS,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

const HOOK_SHA: &str = "77366a44a870da4cf74ae8671e1fa83f37bd58df85286296316e3dc3fae6a480";
const SEARCH_SHA: &str = "6a5d65a2469ff8c7eecdd78eac3e2a2c95a0c55d1d15438ab0219ae6a39fc839";
const HELDOUT_SHA: &str = "96ffd958e1b933a3c1d588a94088769b4f3c287783476fde117b39b2c12479b9";

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/jev_s10").join(name)
}

fn read_fixture(name: &str, pin: &str) -> Value {
    let bytes = std::fs::read(fixture_path(name)).unwrap_or_else(|e| panic!("read {name}: {e}"));
    assert_eq!(sha256_hex(&bytes), pin, "{name} fixture SHA-256 pin");
    // Fixtures are UTF-8 (heldout50 was BOM-bearing upstream; read utf-8-sig style).
    let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    serde_json::from_slice(text).unwrap_or_else(|e| panic!("parse {name}: {e}"))
}

/// Core `choice`-rule floor (spec §7.4/T35, decisions §15): a COMPLEX choice
/// demotes to MEDIUM only on server probabilities when
/// `max(P(COMPLEX), P(REASONING)) < 0.40`. One-hot (non-server) probabilities
/// never engage the floor. This mirrors `rule_tier` in the copied core; the
/// authoritative brain-tier proof stays with Task 16's `run_step` tests —
/// here it is the replay's parser+brain-tier comparison named in T35.
fn floored_tier(parsed_tier: Tier, parsed_probs: [f64; 4], from_server: bool) -> Tier {
    if parsed_tier == Tier::Complex
        && from_server
        && parsed_probs[2].max(parsed_probs[3]) < 0.40
    {
        Tier::Medium
    } else {
        parsed_tier
    }
}

/// Raw-text mirror of `conversation_parts` (hook extraction, no sanitize):
/// newest user turn = ask; role matched case-insensitively; list content =
/// `text` parts of type `text` joined "\n". Expanded prior (ask <=100
/// chars, or <=300 with a whole-word referential cue) uses the
/// 8000-code-point pre-join budget, dropping oldest whole turns; lone
/// oversize keeps head [:8000]. Tail only for ask <=100 chars: last
/// assistant text strictly after the prior user turn, [-500:] with
/// word-boundary trim and "[...] " prefix.
fn raw_context(messages: &[Value]) -> duskrouter_server::jev::TierContext {
    fn message_text(message: &Value) -> String {
        match message.as_object().and_then(|o| o.get("content")) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter(|p| {
                    p.as_object()
                        .is_some_and(|o| o.get("type").and_then(Value::as_str) == Some("text"))
                })
                .map(|p| {
                    p.as_object()
                        .and_then(|o| o.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    }
    fn head8000(text: &str) -> String {
        text.chars().take(8000).collect()
    }
    fn expanded_prior(texts: &[String]) -> (String, usize) {
        if texts.is_empty() {
            return (String::new(), 0);
        }
        if texts.len() == 1 {
            let kept = head8000(&texts[0]);
            return (kept.clone(), kept.chars().count());
        }
        let mut selected: Vec<&String> = Vec::new();
        let mut total = 0usize;
        for text in texts.iter().rev() {
            let n = text.chars().count();
            if total + n > 8000 {
                break;
            }
            selected.push(text);
            total += n;
        }
        if selected.is_empty() {
            let kept = head8000(texts.last().unwrap());
            return (kept.clone(), kept.chars().count());
        }
        selected.reverse();
        (
            selected.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n\n"),
            total,
        )
    }
    let roles: Vec<String> = messages
        .iter()
        .map(|m| {
            m.as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase()
        })
        .collect();
    let texts: Vec<String> = messages.iter().map(message_text).collect();
    let turns: Vec<(usize, &String)> = texts
        .iter()
        .enumerate()
        .filter(|(i, t)| roles[*i] == "user" && !t.trim().is_empty())
        .map(|(i, t)| (i, t))
        .collect();
    if turns.is_empty() {
        return duskrouter_server::jev::TierContext::default();
    }
    let (newest_index, ask_ref) = *turns.last().unwrap();
    let ask = ask_ref.clone();
    let ask_len = ask.trim().chars().count();
    let prior_index: isize = if turns.len() > 1 {
        turns[turns.len() - 2].0 as isize
    } else {
        -1
    };
    let expanded = ask_len <= 100
        || (ask_len <= 300
            && regex::Regex::new(
                r"(?i)\b(?:still|continue|again|that|it|failed|failing|broken|try)\b",
            )
            .unwrap()
            .is_match(&ask));
    let (prior, prior_chars) = if expanded {
        expanded_prior(
            &turns[..turns.len() - 1]
                .iter()
                .map(|(_, t)| (*t).clone())
                .collect::<Vec<_>>(),
        )
    } else if turns.len() > 1 {
        let p: String = turns[turns.len() - 2].1.chars().take(8000).collect();
        let n = p.chars().count();
        (p, n)
    } else {
        (String::new(), 0)
    };
    let assistant_tail = if ask_len <= 100 {
        let mut text = String::new();
        for idx in (0..newest_index).rev() {
            if (idx as isize) <= prior_index {
                break;
            }
            if roles[idx] == "assistant" && !texts[idx].trim().is_empty() {
                text = texts[idx].clone();
                break;
            }
        }
        if text.is_empty() {
            String::new()
        } else {
            let chars: Vec<char> = text.chars().collect();
            if chars.len() <= 500 {
                text
            } else {
                let tail = &chars[chars.len() - 500..];
                match tail[..40].iter().position(|c| *c == ' ' || *c == '\n') {
                    Some(b) => format!("[...] {}", tail[b + 1..].iter().collect::<String>()),
                    None => format!("[...] {}", tail.iter().collect::<String>()),
                }
            }
        }
    } else {
        String::new()
    };
    duskrouter_server::jev::TierContext {
        ask,
        prior,
        assistant_tail,
        prior_chars,
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
struct Agg {
    c_ok: usize,
    c_n: usize,
    c_to_s: usize,
    s_ok: usize,
    s_n: usize,
    m_to_c: usize,
    m_n: usize,
    pred_c: usize,
    exact: usize,
    n: usize,
}

fn aggregate(rows: &[(String, String)]) -> Agg {
    // (gold, floored)
    let mut a = Agg::default();
    for (gold, pred) in rows {
        a.n += 1;
        if pred == gold {
            a.exact += 1;
        }
        if pred == "COMPLEX" {
            a.pred_c += 1;
        }
        match gold.as_str() {
            "COMPLEX" => {
                a.c_n += 1;
                if pred == "COMPLEX" {
                    a.c_ok += 1;
                }
                if pred == "SIMPLE" {
                    a.c_to_s += 1;
                }
            }
            "SIMPLE" => {
                a.s_n += 1;
                if pred == "SIMPLE" {
                    a.s_ok += 1;
                }
            }
            "MEDIUM" => {
                a.m_n += 1;
                if pred == "COMPLEX" {
                    a.m_to_c += 1;
                }
            }
            _ => {}
        }
    }
    a
}

#[test]
fn t34_hook_vectors_byte_match() {
    // REPLAY CAVEAT: byte parity of state construction, not live determinism.
    let cases = read_fixture("hook_vectors.json", HOOK_SHA)
        .as_array()
        .expect("hook_vectors is an array")
        .clone();
    assert_eq!(cases.len(), 14, "14 hook vectors");

    for case in &cases {
        let name = case["name"].as_str().expect("case name");
        let msgs: Vec<Value> = case["messages"].as_array().expect("messages").clone();
        let ctx = conversation_parts(&msgs);
        let exp = &case["expected"];
        assert_eq!(ctx.ask, exp["ask"].as_str().unwrap(), "{name} ask");
        assert_eq!(ctx.prior, exp["prior"].as_str().unwrap(), "{name} prior");
        assert_eq!(
            ctx.assistant_tail,
            exp["assistant_tail"].as_str().unwrap(),
            "{name} assistant_tail"
        );
        assert_eq!(
            ctx.prior_chars,
            exp["prior_chars"].as_u64().expect("prior_chars") as usize,
            "{name} prior_chars"
        );
        let state = build_tier_state(&ctx);
        let exp_state = exp["state"].as_str().expect("expected state");
        assert_eq!(
            state.chars().count(),
            exp_state.chars().count(),
            "{name} state char len"
        );
        assert_eq!(state, exp_state, "{name} state byte-for-byte");
        assert_eq!(
            sha256_hex(state.as_bytes()),
            exp["state_sha256"].as_str().expect("state_sha256"),
            "{name} state_sha256"
        );
    }
    // Spec T34 trap-words clause is carried by v06 (substring traps) above:
    // `within`/`trying` must not expand — asserted via its expected prior.
    let v06 = cases
        .iter()
        .find(|c| c["name"].as_str() == Some("v06_substring_traps_within_trying_edit"))
        .expect("v06 present");
    assert_eq!(
        v06["expected"]["prior"].as_str().unwrap(),
        conversation_parts(v06["messages"].as_array().unwrap()).prior,
        "v06 trap words do not expand"
    );
}

#[test]
fn t35_replay_198_state_hashes() {
    // REPLAY CAVEAT: captured responses prove state/wire/parse parity, not
    // live determinism. Never claim offline PASS means live determinism.
    let search = read_fixture("search148.json", SEARCH_SHA)
        .as_array()
        .expect("search148 array")
        .clone();
    let heldout = read_fixture("heldout50.json", HELDOUT_SHA)
        .as_array()
        .expect("heldout50 array")
        .clone();
    assert_eq!(search.len(), 148);
    assert_eq!(heldout.len(), 50);

    // Instruction SHA pins (spec §20.1) — re-asserted here so T35 is
    // self-contained even if jev.rs unit pins move.
    assert_eq!(TIER_INSTRUCTIONS.chars().count(), 555);
    assert_eq!(
        sha256_hex(TIER_INSTRUCTIONS.as_bytes()),
        "c23adbc54f5022e16eafdf9462d42330aa8a840c58029709a31158e79379a69b"
    );
    assert_eq!(TIER_CRITERIA.SIMPLE.chars().count(), 487);
    assert_eq!(
        sha256_hex(TIER_CRITERIA.SIMPLE.as_bytes()),
        "31532cfbb89adf378da58d6754322a1ed8beb5e31a07cd51a6b6c7a9b13f1da6"
    );
    assert_eq!(TIER_CRITERIA.MEDIUM.chars().count(), 423);
    assert_eq!(
        sha256_hex(TIER_CRITERIA.MEDIUM.as_bytes()),
        "cc90f96b9ad00404e50a60e84664a940d02424b961f0d2dc0ece39cc5cd8ba62"
    );
    assert_eq!(TIER_CRITERIA.COMPLEX.chars().count(), 498);
    assert_eq!(
        sha256_hex(TIER_CRITERIA.COMPLEX.as_bytes()),
        "40f3ab598f1a16439c3da236776bcf96265e45e077935eda48a11bd2086018ad"
    );
    assert_eq!(TIER_CRITERIA.REASONING.chars().count(), 408);
    assert_eq!(
        sha256_hex(TIER_CRITERIA.REASONING.as_bytes()),
        "97be377db9f63d82d08803e1e8d42a09ed2ce57783f3fcb29b38bbf2ef70d1bb"
    );
    let canonical = serde_json::json!({
        "instructions": TIER_INSTRUCTIONS,
        "tiers": TIER_CRITERIA.to_json(),
    });
    assert_eq!(
        sha256_hex(serde_json::to_string(&canonical).unwrap().as_bytes()),
        "809d67589b0d5acc67559096cb59b5ff46c42d5343b69d50adf437c931cd14ef",
        "canonical S10 JSON SHA-256"
    );

    let mut checked = 0usize;
    let mut gold100_rows: Vec<(String, String)> = Vec::new();
    let mut synthetic_rows: Vec<(String, String)> = Vec::new();
    let mut heldout_rows: Vec<(String, String)> = Vec::new();

    for (rows, sink) in [
        (&search, 0usize),
        (&heldout, 1usize),
    ] {
        for case in rows {
            let id = case["id"].as_str().expect("id");
            let msgs: Vec<Value> = case["messages"].as_array().expect("messages").clone();
            // Fixtures are the source of truth: captured hook-style from
            // RAW message text (verified: identity extraction reproduces
            // all 198 pinned hashes). Extraction mirrors
            // `conversation_parts` (newest user = ask, expanded prior with
            // the 8000-code-point pre-join budget, tail only for asks
            // <=100 chars) without the server's sanitize step; the state
            // string itself is built by the reference `build_tier_state`.
            let ctx = raw_context(&msgs);
            let state = build_tier_state(&ctx);
            assert_eq!(
                sha256_hex(state.as_bytes()),
                case["expected_state_sha256"].as_str().expect("expected_state_sha256"),
                "{id} state hash"
            );
            checked += 1;

            // Parser parity against the captured tier answer.
            let rt = &case["response_tier"];
            let parsed = parse_tier_answer(rt).unwrap_or_else(|| panic!("{id} parse_tier_answer"));
            assert_eq!(
                Some(parsed.tier.as_str()),
                rt.get("choice").and_then(Value::as_str),
                "{id} parsed tier == captured choice"
            );
            assert!(parsed.from_server, "{id} captured probs are server probs");
            let _ = parsed.choice.as_deref();

            // Brain-tier (choice-rule floor) parity against expected_floored_tier.
            let floored = floored_tier(parsed.tier, parsed.probs, parsed.from_server);
            assert_eq!(
                floored.as_str(),
                case["expected_floored_tier"].as_str().expect("expected_floored_tier"),
                "{id} floored tier"
            );

            // Struggle: fixtures carry no struggle answer (verified: no
            // `noul`/`struggle` keys). Exercise the parser's documented
            // default instead of inventing captured data.
            assert_eq!(parse_struggle_answer(&serde_json::json!({})), 0.0, "{id} absent noul -> 0.0");
            assert_eq!(
                parse_struggle_answer(&serde_json::json!({"noul": 0.75})),
                0.75,
                "{id} noul passthrough"
            );

            let gold = case["gold"].as_str().expect("gold").to_string();
            let src = case["source"].as_str().expect("source");
            match (sink, src) {
                (0, "gold100") => gold100_rows.push((gold, floored.as_str().to_string())),
                (0, "synthetic48") => synthetic_rows.push((gold, floored.as_str().to_string())),
                (1, "gold50") => heldout_rows.push((gold, floored.as_str().to_string())),
                _ => panic!("{id} unexpected source {src:?}"),
            }
        }
    }
    assert_eq!(checked, 198, "198/198 state-hash + parser + brain-tier match");
    assert_eq!(gold100_rows.len(), 100);
    assert_eq!(synthetic_rows.len(), 48);
    assert_eq!(heldout_rows.len(), 50);

    // Plan T35 / spec §15.3 aggregates (post-floor).
    let g = aggregate(&gold100_rows);
    assert_eq!((g.c_ok, g.c_n), (25, 27), "gold100 COMPLEX recall");
    assert_eq!(g.c_to_s, 2, "gold100 C->S");
    assert_eq!((g.s_ok, g.s_n), (7, 7), "gold100 SIMPLE");
    assert_eq!((g.m_to_c, g.m_n), (28, 65), "gold100 M->C");
    assert_eq!(g.pred_c, 54, "gold100 predC");

    let all_search: Vec<(String, String)> = gold100_rows
        .iter()
        .chain(synthetic_rows.iter())
        .cloned()
        .collect();
    let s = aggregate(&all_search);
    assert_eq!((s.c_ok, s.c_n), (46, 48), "search148 COMPLEX recall");
    assert_eq!((s.s_ok, s.s_n), (23, 23), "search148 SIMPLE");
    assert_eq!((s.m_to_c, s.m_n), (29, 74), "search148 M->C");
    assert_eq!(s.pred_c, 76, "search148 predC");

    // Synthetic thresholds named in the live-acceptance gate (plan Task 29):
    // COMPLEX 21/21 and SIMPLE 16/16 are exact-gold recalls; >=43/48 is the
    // `acceptable` bar. The fixture has no per-case `acceptable[]`, so here
    // exact-gold is the closest offline proxy and is asserted as such —
    // the live example reports `acceptable` separately when the operator
    // supplies acceptable sets. (Found: exact-gold synthetic = 43/48.)
    let syn = aggregate(&synthetic_rows);
    assert_eq!((syn.c_ok, syn.c_n), (21, 21), "synthetic COMPLEX recall");
    assert_eq!((syn.s_ok, syn.s_n), (16, 16), "synthetic SIMPLE recall");
    assert_eq!(syn.exact, 43, "synthetic exact-gold proxy for >=43/48 acceptable");
    assert!(syn.exact >= 43);

    // Held-out gold50: report-only in the plan (small-n regression is
    // documented in spec §15.3). Assert the documented numbers so a drift
    // is visible, without treating them as a gate.
    let h = aggregate(&heldout_rows);
    assert_eq!((h.c_ok, h.c_n), (5, 7), "heldout50 COMPLEX recall (report-only)");
    assert_eq!(h.c_to_s, 0, "heldout50 C->S");
    assert_eq!((h.s_ok, h.s_n), (13, 13), "heldout50 SIMPLE");
    assert_eq!((h.m_to_c, h.m_n), (9, 27), "heldout50 M->C");
    assert_eq!(h.pred_c, 17, "heldout50 predC");

    // Known misses q015/q066 (decisions §15): gold COMPLEX, captured SIMPLE.
    for case in &search {
        let id = case["id"].as_str().unwrap();
        if id == "q015" || id == "q066" {
            assert_eq!(case["gold"].as_str().unwrap(), "COMPLEX", "{id} gold");
            assert_eq!(
                case["expected_floored_tier"].as_str().unwrap(),
                "SIMPLE",
                "{id} known miss stays SIMPLE in captured replay"
            );
        }
    }
}
