//! Balanced profile (re-review round 2): soon-expiring allowance is
//! preferred, shown shares equal served shares for stale/missing
//! meters, PAYG only when no plan/free provider can serve.
use std::collections::HashMap;
use duskrouter_server::adapter::{CoreAdapter, Purpose, RequestAnalysis};
use duskrouter_server::jev::{JevSource, Tier, TierContext, TierVerdict};
use duskrouter_server::pipeline::SessionContext;
use serde_json::{json, Value};

const NOW: u64 = 1_800_000_000_000;
fn iso(ms: i64) -> String { chrono::DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Millis, true) }
fn fresh(age: u64) -> String { iso(NOW as i64 - age as i64) }
fn ana() -> RequestAnalysis {
    RequestAnalysis { purpose: Purpose::Primary, tier_ctx: TierContext { ask: "probe".into(), prior: String::new(), assistant_tail: String::new(), prior_chars: 0 }, evidence: String::new(), estimated_input_tokens: 10_000, tools: None, stream: false, max_tokens: None, checkpoint_hash: None, new_tool_results: vec![], force_fresh: false, tool_fail_count: 0, tool_fail_expected_count: 0, last_test_outcome: String::new(), task_type: String::new(), ask_image_tokens: 0 }
}
fn verdict() -> TierVerdict { TierVerdict { tier: Some(Tier::Medium), choice: Some("MEDIUM".into()), probs: Some([0.1, 0.8, 0.05, 0.05]), noul: 0.0, from_server: true, source: JevSource::Server, latency_ms: 0, error: None } }
fn ctx() -> SessionContext { let mut c = SessionContext::default(); c.session_id = Some("ses_bal".into()); c.router_key = "auto".into(); c }
fn cfg_same_model() -> autorouter_core_impl::config::Config {
    let v = json!({"version":"1","mode":"enforce","tiers":{"SIMPLE":["opencode-go-a1/m0"],"MEDIUM":["opencode-go-a1/m0","opencode-go-a2/m0","claude-bridge/m0","custom-gw/m0"],"COMPLEX":["opencode-go-a1/m0"],"REASONING":["opencode-go-a1/m0"]},"struggleThreshold":0.35,"escalationCap":1,"ttlTable":{"defaultMs":300000},"cooldownMs":240000});
    autorouter_core_impl::config::parse_config_value(&v).unwrap()
}
fn cfg_value() -> Value {
    json!({
        "auto": {
            "tiers": {"SIMPLE": ["opencode-go-a1/m0"], "MEDIUM": ["opencode-go-a1/m0", "opencode-go-a2/m0", "claude-bridge/m0", "custom-gw/m0"], "COMPLEX": ["opencode-go-a1/m0"], "REASONING": ["opencode-go-a1/m0"]},
            "shareGroups": {"MEDIUM": [["opencode-go-a1/m0", "opencode-go-a2/m0", "claude-bridge/m0", "custom-gw/m0"]]}
        },
        "duskrouter": {"connections": {
            "opencode-go-a1": {"type": "opencode-go", "plan": "go"},
            "opencode-go-a2": {"type": "opencode-go", "plan": "go"},
            "claude-bridge": {"type": "claude-bridge"},
            "custom-gw": {"type": "openai-compat", "plan": "api"}
        }}
    })
}
fn go_cfg() -> Value {
    json!({"duskrouter": {"connections": {"opencode-go-a1": {"type": "opencode-go"}, "opencode-go-a2": {"type": "opencode-go"}}}})
}
fn entry(remaining: Value, age: u64, status: &str) -> Value {
    json!({"fetchedAt": fresh(age), "status": status, "remaining": remaining})
}
fn doc3(a1: Value, a2: Value, claude: Option<Value>) -> Value {
    let mut usage = json!({"opencode-go-a1": a1, "opencode-go-a2": a2, "custom-gw": entry(json!({}), 10_000, "ok")});
    if let Some(c) = claude { usage["claude-bridge"] = c; }
    json!({
        "providers": {
            "opencode-go-a1": {"plan": "go", "type": "opencode-go"},
            "opencode-go-a2": {"plan": "go", "type": "opencode-go"},
            "claude-bridge": {"type": "claude-bridge"},
            "custom-gw": {"plan": "api"}
        },
        "usage": usage
    })
}
fn mk(doc: &Value) -> CoreAdapter {
    let ad = CoreAdapter::default();
    ad.set_allowance_snapshot(doc.clone());
    ad.sync_go_share(&go_cfg(), doc, None, "m0", NOW);
    ad
}
fn ev(ad: &CoreAdapter, cfg: &autorouter_core_impl::config::Config) -> Value {
    ad.build_step_events(&autorouter_core_impl::machine::State::default(), cfg, &ctx(), &ana(), &verdict(), NOW)[0].clone()
}
fn run(ad: &CoreAdapter, cfg: &autorouter_core_impl::config::Config, n: usize) -> HashMap<String, usize> {
    let mut out = HashMap::new();
    for _ in 0..n {
        let mut st = autorouter_core_impl::machine::State::default();
        let acts = ad.step(&mut st, cfg, &ctx(), &ana(), &verdict(), NOW);
        for a in &acts {
            if let Some(r) = &a.ref_ { *out.entry(format!("{}/{}", r.provider, r.model)).or_insert(0usize) += 1; break; }
        }
    }
    out
}
fn w(ev: &Value, k: &str) -> f64 { ev["shareWeights"][k].as_f64().expect(k) }
fn shown(doc: &Value) -> HashMap<String, u32> {
    let tiers = duskrouter_server::weight_view::tier_weights(&cfg_value(), doc, "auto", NOW as i64);
    let medium = tiers.iter().find(|t| t.tier == "MEDIUM").expect("MEDIUM shown");
    let g = &medium.groups[0];
    g.entries.iter().map(|e| (e.conn.clone(), e.percent)).collect()
}

#[test]
fn soon_expiring_claude_preferred_but_nearly_spent_go_capped() {
    // S1b: Claude weekly 0.50 resets in 1h vs A2 0.50 resets in 6d/30d.
    // A1 monthly nearly spent (0.02) must stay near zero even if its
    // window is also soon.
    let cfg = cfg_same_model();
    let h = 3_600_000i64;
    let d = 86_400_000i64;
    let mut doc = doc3(
        entry(json!({"weekly": 0.90, "monthly": 0.02}), 10_000, "ok"),
        entry(json!({"weekly": 0.50, "monthly": 0.50}), 10_000, "ok"),
        Some(entry(json!({"weekly": 0.50}), 10_000, "ok")),
    );
    doc["usage"]["claude-bridge"]["windows"] = json!({"weekly": {"remaining": 0.5, "resetsAtMs": NOW as i64 + h, "resetsAt": iso(NOW as i64 + h)}});
    doc["usage"]["opencode-go-a2"]["windows"] = json!({"weekly": {"remaining": 0.5, "resetsAtMs": NOW as i64 + 6 * d}, "monthly": {"remaining": 0.5, "resetsAtMs": NOW as i64 + 30 * d}});
    doc["usage"]["opencode-go-a1"]["windows"] = json!({"weekly": {"remaining": 0.9, "resetsAtMs": NOW as i64 + 6 * d}, "monthly": {"remaining": 0.02, "resetsAtMs": NOW as i64 + h}});
    let ad = mk(&doc);
    let e = ev(&ad, &cfg);
    let (a1, a2, cl) = (w(&e, "opencode-go-a1/m0").abs(), w(&e, "opencode-go-a2/m0").abs(), w(&e, "claude-bridge/m0").abs());
    assert!(cl > a2 * 1.5, "soon-expiring Claude must outweigh A2: cl={cl} a2={a2} weights={}", e["shareWeights"]);
    assert!(a1 < 0.1, "nearly-spent A1 stays capped by tightest window: a1={a1}");
    assert!(a2 > a1 * 3.0, "A2 healthy >> A1 spent: {a2} vs {a1}");
    let served = run(&ad, &cfg, 40);
    let get = |k: &str| served.get(k).copied().unwrap_or(0) as i64;
    assert!(get("claude-bridge/m0") >= get("opencode-go-a2/m0") + 5, "Claude serves most: {served:?}");
    assert!(get("opencode-go-a1/m0") <= 2, "A1 nearly nothing: {served:?}");
    assert_eq!(get("custom-gw/m0"), 0, "PAYG nothing while plans serve: {served:?}");
    let sh = shown(&doc);
    assert!(sh["claude-bridge"] > sh["opencode-go-a2"], "shown Claude > A2: {sh:?}");
    assert_eq!(sh["custom-gw"], 0, "shown PAYG 0: {sh:?}");
}

#[test]
fn unknown_reset_means_no_boost() {
    // Same remaining fractions, remaining-only shape (no resets
    // anywhere): magnitudes must be plain tightest values.
    let cfg = cfg_same_model();
    let doc = doc3(
        entry(json!({"weekly": 0.90, "monthly": 0.02}), 10_000, "ok"),
        entry(json!({"weekly": 0.50, "monthly": 0.50}), 10_000, "ok"),
        Some(entry(json!({"weekly": 0.50}), 10_000, "ok")),
    );
    let ad = mk(&doc);
    let e = ev(&ad, &cfg);
    assert!((w(&e, "claude-bridge/m0").abs() - 0.5).abs() < 1e-9, "claude plain: {}", e["shareWeights"]);
    assert!((w(&e, "opencode-go-a2/m0").abs() - 0.5).abs() < 1e-9, "a2 plain: {}", e["shareWeights"]);
    assert!((w(&e, "opencode-go-a1/m0").abs() - 0.02).abs() < 1e-9, "a1 tightest monthly: {}", e["shareWeights"]);
}

#[test]
fn stale_member_shown_equals_served() {
    // S2: A2 stale (300s > 240s), A1/Claude fresh 0.50. Serving gives
    // A2 the measured-average magnitude (equal thirds); shown must
    // match, not 0%.
    let cfg = cfg_same_model();
    let doc = doc3(
        entry(json!({"weekly": 0.5, "monthly": 0.5}), 10_000, "ok"),
        entry(json!({"weekly": 0.5, "monthly": 0.5}), 300_000, "ok"),
        Some(entry(json!({"weekly": 0.5}), 10_000, "ok")),
    );
    let ad = mk(&doc);
    let e = ev(&ad, &cfg);
    for k in ["opencode-go-a1/m0", "opencode-go-a2/m0", "claude-bridge/m0"] {
        assert!((w(&e, k).abs() - 0.5).abs() < 1e-9, "{k} magnitude 0.5 (unknown = measured average): {}", e["shareWeights"]);
    }
    let served = run(&ad, &cfg, 30);
    for k in ["opencode-go-a1/m0", "opencode-go-a2/m0", "claude-bridge/m0"] {
        assert!(served.get(k).copied().unwrap_or(0) >= 5, "{k} serves its third: {served:?}");
    }
    assert_eq!(served.get("custom-gw/m0").copied().unwrap_or(0), 0, "PAYG 0: {served:?}");
    let sh = shown(&doc);
    for k in ["opencode-go-a1", "opencode-go-a2", "claude-bridge"] {
        assert!((33..=34).contains(&sh[k]), "{k} shown ~33%: {sh:?}");
    }
    assert_eq!(sh["custom-gw"], 0, "shown PAYG 0: {sh:?}");
}

#[test]
fn no_meters_shown_equals_served_equal_thirds() {
    // S3: no usage windows at all. All three subs serve equally;
    // shown must be equal thirds, not all 0%.
    let cfg = cfg_same_model();
    let mut doc = doc3(
        entry(json!({}), 10_000, "ok"),
        entry(json!({}), 10_000, "ok"),
        Some(entry(json!({}), 10_000, "ok")),
    );
    doc["usage"]["custom-gw"] = entry(json!({}), 10_000, "ok");
    let ad = mk(&doc);
    let e = ev(&ad, &cfg);
    for k in ["opencode-go-a1/m0", "opencode-go-a2/m0", "claude-bridge/m0"] {
        assert!((w(&e, k).abs() - 1.0).abs() < 1e-9, "{k} unknown magnitude 1.0 fallback: {}", e["shareWeights"]);
    }
    let served = run(&ad, &cfg, 30);
    for k in ["opencode-go-a1/m0", "opencode-go-a2/m0", "claude-bridge/m0"] {
        assert!(served.get(k).copied().unwrap_or(0) >= 5, "{k} serves: {served:?}");
    }
    assert_eq!(served.get("custom-gw/m0").copied().unwrap_or(0), 0, "PAYG 0 while subs active: {served:?}");
    let sh = shown(&doc);
    for k in ["opencode-go-a1", "opencode-go-a2", "claude-bridge"] {
        assert!((33..=34).contains(&sh[k]), "{k} shown ~33%: {sh:?}");
    }
    assert_eq!(sh["custom-gw"], 0, "shown PAYG 0: {sh:?}");
}

#[test]
fn absent_payg_entry_shown_zero_while_subs_active() {
    // PAYG with no usage entry at all: adapter synthesizes +1.0
    // sibling weight, but the subscription partition serves subs
    // only. Shown PAYG must be 0, subs split the group.
    let cfg = cfg_same_model();
    let mut doc = doc3(
        entry(json!({"weekly": 0.5, "monthly": 0.5}), 10_000, "ok"),
        entry(json!({"weekly": 0.5, "monthly": 0.5}), 10_000, "ok"),
        Some(entry(json!({"weekly": 0.5}), 10_000, "ok")),
    );
    doc["usage"].as_object_mut().unwrap().remove("custom-gw");
    let ad = mk(&doc);
    let served = run(&ad, &cfg, 30);
    assert_eq!(served.get("custom-gw/m0").copied().unwrap_or(0), 0, "PAYG unserved: {served:?}");
    let sh = shown(&doc);
    assert_eq!(sh["custom-gw"], 0, "shown PAYG 0 while subs active: {sh:?}");
    let sub_sum: u32 = sh["opencode-go-a1"] + sh["opencode-go-a2"] + sh["claude-bridge"];
    assert_eq!(sub_sum, 100, "subs split shown group: {sh:?}");
}

#[test]
fn payg_serves_only_when_all_subs_exhausted() {
    // S4: subs fresh-exhausted (tightest 0) -> PAYG serves all.
    let cfg = cfg_same_model();
    let doc = doc3(
        entry(json!({"weekly": 0.0, "monthly": 0.0}), 10_000, "ok"),
        entry(json!({"weekly": 0.0, "monthly": 0.0}), 10_000, "ok"),
        Some(entry(json!({"weekly": 0.0}), 10_000, "ok")),
    );
    let ad = mk(&doc);
    let served = run(&ad, &cfg, 10);
    assert_eq!(served.get("custom-gw/m0").copied().unwrap_or(0), 10, "PAYG all: {served:?}");
    let sh = shown(&doc);
    assert_eq!(sh["custom-gw"], 100, "shown PAYG 100 when subs exhausted: {sh:?}");
    assert_eq!(sh["opencode-go-a1"], 0);
    assert_eq!(sh["claude-bridge"], 0);
}
