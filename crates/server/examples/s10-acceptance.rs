//! Task 29 live S10 acceptance (MANUAL ONLY — never CI, never `cargo test`).
//!
//! Sends the captured S10 tier questions to the live judge and
//! checks the plan's acceptance thresholds + fingerprint gate. This is the
//! live-determinism check the offline replay deliberately does NOT claim:
//! captured responses prove state/wire/parse parity, not live determinism.
//!
//! Run (key via environment only — never printed, never committed):
//!   $env:DUSKROUTER_S10_API_KEY = "<judge key>"
//!   cargo run -p duskrouter-server --example s10-acceptance
//!
//! Optional overrides (no key values in argv/output):
//!   DUSKROUTER_S10_BASE_URL   default http://192.168.2.11:8013
//!   DUSKROUTER_S10_KEY_ENV    name of env var holding the key
//!                               (default DUSKROUTER_S10_API_KEY)
//!   DUSKROUTER_S10_LIMIT      cap cases per set (default: all)
//!   DUSKROUTER_S10_DIRECT8013=1  also probe the :8013 shim directly
//!                               (report-only, per plan Task 29)
//!
//! Hard rules (plan Task 29): never call any test-routing shortcut;
//! never read back spend logs for verdicts. Verdicts come only from the
//! judge responses returned to this process.
//!
//! Fingerprint gate (verbatim plan rule): only when the model-id header
//! equals `c4e38957-94ac-4c34-a4e7-0a6f9b2a3397` are exact verdicts and the
//! gold100/synthetic thresholds asserted; on mismatch only schema/probe
//! checks are asserted and honest metrics are reported. Exit code is
//! non-zero only on fingerprint-matched threshold failure or transport/
//! schema failure — a mismatch run exits 0 with metrics printed.

use duskrouter_server::jev::{
    build_tier_state, conversation_parts, parse_tier_answer, Tier,
};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

const FINGERPRINT: &str = "c4e38957-94ac-4c34-a4e7-0a6f9b2a3397";
const MODEL: &str = "typesafe/torchcast-decision-4b-v1.3";
const DEFAULT_BASE: &str = "http://192.168.2.11:8013";

fn floored(tier: Tier, probs: [f64; 4], from_server: bool) -> Tier {
    if tier == Tier::Complex && from_server && probs[2].max(probs[3]) < 0.40 {
        Tier::Medium
    } else {
        tier
    }
}

/// Wilson 95% CI for a binomial proportion (named in plan Task 29).
fn wilson(k: usize, n: usize) -> (f64, f64, f64) {
    if n == 0 {
        return (0.0, 0.0, 0.0);
    }
    let z = 1.96f64;
    let p = k as f64 / n as f64;
    let denom = 1.0 + z * z / n as f64;
    let centre = (p + z * z / (2.0 * n as f64)) / denom;
    let half = z
        * ((p * (1.0 - p) + z * z / (4.0 * n as f64)) / n as f64).sqrt()
        / denom;
    (p, (centre - half).max(0.0), (centre + half).min(1.0))
}

fn fmt_frac(label: &str, k: usize, n: usize) -> String {
    let (p, lo, hi) = wilson(k, n);
    format!("{label} {k}/{n} {p:.4} Wilson95% [{lo:.4},{hi:.4}]")
}

#[derive(Default, Debug)]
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
                a.c_ok += usize::from(pred == "COMPLEX");
                a.c_to_s += usize::from(pred == "SIMPLE");
            }
            "SIMPLE" => {
                a.s_n += 1;
                a.s_ok += usize::from(pred == "SIMPLE");
            }
            "MEDIUM" => {
                a.m_n += 1;
                a.m_to_c += usize::from(pred == "COMPLEX");
            }
            _ => {}
        }
    }
    a
}

fn fixture(name: &str) -> Vec<Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../test-vectors/jev_s10")
        .join(name);
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes); // utf-8-sig (BOM) tolerant
    serde_json::from_slice(text).expect("fixture JSON")
}

fn key_from_env() -> Option<String> {
    let names: Vec<String> = std::env::var("DUSKROUTER_S10_KEY_ENV")
        .ok()
        .map(|n| vec![n])
        .unwrap_or_else(|| {
            vec![
                "DUSKROUTER_S10_API_KEY".to_string(),
            ]
        });
    for n in names {
        if let Ok(v) = std::env::var(&n) {
            let v = v.trim().to_string();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

struct JudgeReply {
    parsed: Option<(Tier, [f64; 4], bool, Option<String>)>,
    fingerprint: Option<String>,
    http_ok: bool,
    schema_ok: bool,
    /// Diagnostic classification of any failure (timeout / connect / http
    /// status / body), kept so a transport failure is never a bare counter.
    detail: String,
    elapsed_ms: u64,
}

async fn ask_judge(http: &reqwest::Client, base: &str, key: &str, state: &str) -> JudgeReply {
    // S10 tier question verbatim from jev.rs (build via the same builder the
    // server uses, so the live prompt cannot drift from the port).
    let body = duskrouter_server::jev::tier_wire_body_ordered(MODEL, state);
    let url = format!("{}/v1/systemone", base.trim_end_matches('/'));
    let started = std::time::Instant::now();
    let resp = http
        .post(&url)
        .bearer_auth(key)
        .json(&body)
        .send()
        .await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            // Classify the dropped error instead of swallowing it: timeout vs
            // connect vs other is the whole question when a case fails.
            let kind = duskrouter_server::jev::classify_send_error(&e);
            return JudgeReply {
                parsed: None,
                fingerprint: None,
                http_ok: false,
                schema_ok: false,
                detail: format!("{kind} after {elapsed_ms}ms: {e}"),
                elapsed_ms,
            };
        }
    };
    let status = resp.status();
    let http_ok = status.is_success();
    let fingerprint = resp
        .headers()
        .get("x-model-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if !http_ok {
        return JudgeReply {
            parsed: None,
            fingerprint,
            http_ok: false,
            schema_ok: false,
            detail: format!("http {} after {elapsed_ms}ms", status.as_u16()),
            elapsed_ms,
        };
    }
    let payload: Value = resp.json().await.unwrap_or(Value::Null);
    let tier_ans = payload.get("answers").and_then(|a| a.get("tier")).cloned();
    let schema_ok = tier_ans.is_some();
    let parsed = tier_ans.as_ref().and_then(parse_tier_answer).map(|p| {
        (p.tier, p.probs, p.from_server, p.choice.clone())
    });
    let detail = if schema_ok {
        format!("ok in {elapsed_ms}ms")
    } else {
        format!("200 but no answers.tier after {elapsed_ms}ms")
    };
    JudgeReply { parsed, fingerprint, http_ok, schema_ok, detail, elapsed_ms }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    eprintln!("S10 live acceptance — MANUAL ONLY, not CI.");
    eprintln!("Replay caveat: captured fixtures prove state/wire/parse parity, not live determinism.");
    eprintln!("Live conversation shape below is harness-synthesised from captured fixtures (say-so per plan).");

    let Some(key) = key_from_env() else {
        eprintln!(
            "BLOCKED: no judge key in environment. Set DUSKROUTER_S10_API_KEY \
             (or DUSKROUTER_S10_KEY_ENV to the variable name) and re-run. \
             Example (PowerShell): $env:DUSKROUTER_S10_API_KEY='<key>'; \
             cargo run -p duskrouter-server --example s10-acceptance"
        );
        return ExitCode::from(2);
    };
    let base = std::env::var("DUSKROUTER_S10_BASE_URL")
        .unwrap_or_else(|_| DEFAULT_BASE.to_string());
    let limit: Option<usize> = std::env::var("DUSKROUTER_S10_LIMIT")
        .ok()
        .and_then(|v| v.parse().ok());
    // The 2s per-request timeout mirrors production jev.rs
    // DEFAULT_JEV_TIMEOUT_MS, so a live judge that exceeds it must fail
    // loudly here exactly as it silently falls back for real users.
    let http = reqwest::Client::builder()
        .timeout(Duration::from_millis(duskrouter_server::jev::DEFAULT_JEV_TIMEOUT_MS))
        .build()
        .expect("http client");

    let search = fixture("search148.json");
    let heldout = fixture("heldout50.json");
    let mut fingerprint_seen: HashMap<String, usize> = HashMap::new();
    let mut schema_failures = 0usize;
    let mut transport_failures = 0usize;

    // (set label, cases, sink)
    let mut gold100: Vec<(String, String)> = Vec::new();
    let mut synthetic: Vec<(String, String)> = Vec::new();
    let mut gold50: Vec<(String, String)> = Vec::new();
    let mut misses: Vec<String> = Vec::new();

    for (set_name, cases) in [("search148", &search), ("heldout50", &heldout)] {
        let take = limit.map(|l| l.min(cases.len())).unwrap_or(cases.len());
        for case in &cases[..take] {
            let id = case["id"].as_str().unwrap_or("?");
            let gold = case["gold"].as_str().unwrap_or("").to_string();
            let msgs: Vec<Value> = case["messages"].as_array().cloned().unwrap_or_default();
            let ctx = conversation_parts(&msgs);
            let state = build_tier_state(&ctx);
            let reply = ask_judge(&http, &base, &key, &state).await;
            if let Some(fp) = &reply.fingerprint {
                *fingerprint_seen.entry(fp.clone()).or_default() += 1;
            }
            if !reply.http_ok {
                transport_failures += 1;
                misses.push(format!("{id}: transport/http failure ({})", reply.detail));
                continue;
            }
            if !reply.schema_ok || reply.parsed.is_none() {
                schema_failures += 1;
                misses.push(format!(
                    "{id}: schema failure (no parseable answers.tier; {})",
                    reply.detail
                ));
                continue;
            }
            let (tier, probs, from_server, _choice) = reply.parsed.unwrap();
            let pred = floored(tier, probs, from_server).as_str().to_string();
            if pred != gold {
                misses.push(format!("{id}: gold {gold} pred {pred}"));
            }
            match (set_name, case["source"].as_str().unwrap_or("")) {
                ("search148", "gold100") => gold100.push((gold, pred)),
                ("search148", "synthetic48") => synthetic.push((gold, pred)),
                ("heldout50", _) => gold50.push((gold, pred)),
                _ => {}
            }
        }
        eprintln!("{set_name}: {} cases sent", take);
    }

    // :8013 shim-direct is report-only (plan): one probe, never gated.
    if std::env::var("DUSKROUTER_S10_DIRECT8013").is_ok_and(|v| v == "1") {
        let probe_state = match search.first() {
            Some(c) => {
                let m: Vec<Value> = c["messages"].as_array().cloned().unwrap_or_default();
                build_tier_state(&conversation_parts(&m))
            }
            None => "Classify this message:\nprobe".to_string(),
        };
        let r = ask_judge(&http, "http://192.168.2.11:8013", &key, &probe_state).await;
        eprintln!(
            ":8013 direct probe (report-only): http_ok={} schema_ok={} parsed={:?} ({})",
            r.http_ok,
            r.schema_ok,
            r.parsed.as_ref().map(|p| p.0.as_str()),
            r.detail
        );
    }

    let g = aggregate(&gold100);
    let syn = aggregate(&synthetic);
    let h = aggregate(&gold50);
    println!("--- live metrics (harness-synthesised conversation shape) ---");
    println!("{}", fmt_frac("gold100 COMPLEX recall", g.c_ok, g.c_n));
    println!("gold100 C->SIMPLE {}", g.c_to_s);
    println!("{}", fmt_frac("gold100 SIMPLE recall", g.s_ok, g.s_n));
    println!("{}", fmt_frac("gold100 MEDIUM->COMPLEX", g.m_to_c, g.m_n));
    println!("gold100 predC {}", g.pred_c);
    println!("{}", fmt_frac("synthetic exact-gold (acceptable proxy; fixtures carry no acceptable[])", syn.exact, syn.n));
    println!("{}", fmt_frac("synthetic COMPLEX recall", syn.c_ok, syn.c_n));
    println!("{}", fmt_frac("synthetic SIMPLE recall", syn.s_ok, syn.s_n));
    println!("heldout gold50 (report-only, small-n): {}", fmt_frac("COMPLEX recall", h.c_ok, h.c_n));
    println!("transport failures: {transport_failures}; schema failures: {schema_failures}");
    for m in &misses {
        println!("  miss {m}");
    }
    for known in ["q015", "q066"] {
        let hit = misses.iter().any(|m| m.starts_with(&format!("{known}:")));
        println!("known-miss {known}: {}", if hit { "reproduced live" } else { "not reproduced in this run" });
    }
    println!("fingerprints seen: {fingerprint_seen:?}");

    // Fingerprint gate (verbatim plan): exact assertions ONLY on match.
    let matched = fingerprint_seen.contains_key(FINGERPRINT);
    if !matched {
        println!(
            "FINGERPRINT MISMATCH (expected {FINGERPRINT}): schema/probe checks only; \
             exact thresholds NOT asserted. Honest metrics above."
        );
        // Schema/probe failure still fails the run even off-gate.
        return if schema_failures > 0 || transport_failures > 0 {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        };
    }
    println!("FINGERPRINT MATCH {FINGERPRINT}: asserting exact plan thresholds.");
    let mut ok = true;
    let mut check = |label: &str, pass: bool, detail: String| {
        println!("{}: {label} ({detail})", if pass { "PASS" } else { "FAIL" });
        ok &= pass;
    };
    check("gold100 COMPLEX >=25/27", g.c_ok >= 25 && g.c_n == 27, format!("{}/{}", g.c_ok, g.c_n));
    check("gold100 C->SIMPLE <=2", g.c_to_s <= 2, format!("{}", g.c_to_s));
    check("gold100 SIMPLE 7/7", g.s_ok == 7 && g.s_n == 7, format!("{}/{}", g.s_ok, g.s_n));
    check("synthetic acceptable >=43/48 (exact-gold proxy)", syn.exact >= 43, format!("{}/{}", syn.exact, syn.n));
    check("synthetic COMPLEX 21/21", syn.c_ok == 21 && syn.c_n == 21, format!("{}/{}", syn.c_ok, syn.c_n));
    check("synthetic SIMPLE 16/16", syn.s_ok == 16 && syn.s_n == 16, format!("{}/{}", syn.s_ok, syn.s_n));
    if schema_failures > 0 || transport_failures > 0 {
        ok = false;
        println!("FAIL: transport/schema failures present");
    }
    if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
