//! Slice 5 (§5.9): sub-agent trial routing — 1 in 5 child-session
//! dispatches go to the configured candidate model for evaluation.
//! Test-first acceptance for the S-e/S-f/S-g slices: config shapes,
//! deterministic 1-in-5 counter, engine substitution via the adapter
//! brain step, and the `trial` marker.
use serde_json::{json, Value};
use duskrouter_server::adapter::{CoreAdapter, Purpose, RequestAnalysis};
use duskrouter_server::config_store::{build_runtime, validate_duskrouter};
use duskrouter_server::jev::{JevSource, Tier, TierContext, TierVerdict};
use duskrouter_server::pipeline::{build_decision_row, SettlementInput, trial_effective_rate};
use duskrouter_server::sessions::SessionMeta;
use duskrouter_server::store::Store;
use autorouter_core_impl::config::{parse_config_value, parse_ref_string, Config};
use autorouter_core_impl::machine::State;

const NOW: u64 = 1_800_000_000_000;

fn cfg_with_trial(trial: Value) -> Config {
    let mut v = json!({
        "version": "1",
        "mode": "enforce",
        "tiers": {
            "SIMPLE": [{"provider":"prov","model":"simple-0"}],
            "MEDIUM": [{"provider":"prov","model":"medium-0"},{"provider":"prov2","model":"medium-1"}],
            "COMPLEX": [{"provider":"prov","model":"complex-0"},{"provider":"prov3","model":"complex-1"}],
            "REASONING": [{"provider":"prov","model":"reasoning-0"}]
        },
        "struggleThreshold": 0.35,
        "escalationCap": 1,
        "ttlTable": {"defaultMs": 300000},
        "cooldownMs": 240000
    });
    v["trial"] = trial;
    parse_config_value(&v).expect("parse cfg")
}

fn ana_primary(ask: &str) -> RequestAnalysis {
    RequestAnalysis {
        purpose: Purpose::Primary,
        tier_ctx: TierContext { ask: ask.to_string(), prior: String::new(), assistant_tail: String::new(), prior_chars: 0 },
        evidence: String::new(),
        estimated_input_tokens: 10_000,
        tools: None,
        stream: false,
        max_tokens: None,
        checkpoint_hash: None,
        new_tool_results: vec![],
        force_fresh: false,
        tool_fail_count: 0,
        tool_fail_expected_count: 0,
        last_test_outcome: String::new(),
        ask_image_tokens: 0,
        task_type: String::new(),
    }
}

fn verdict_complex() -> TierVerdict {
    TierVerdict {
        tier: Some(Tier::Complex),
        choice: Some("COMPLEX".to_string()),
        probs: Some([0.05, 0.1, 0.8, 0.05]),
        noul: 0.0,
        from_server: true,
        source: JevSource::Server,
        latency_ms: 0,
        error: None,
    }
}

fn ctx_child() -> duskrouter_server::pipeline::SessionContext {
    duskrouter_server::pipeline::SessionContext {
        session_id: Some("child-1".to_string()),
        affinity: None,
        is_child: true,
        parent_session_id: Some("parent-1".to_string()),
        turn_index: None,
        router_key: "auto".to_string(),
        router_cfg: Default::default(),
        relay_headers: Vec::new(),
        aliases: duskrouter_server::session_alias::SessionAliases::default(),
    }
}

fn trial_json(candidate: &str) -> Value {
    json!({"enabled": true, "candidate": candidate, "every": 5})
}

#[test]
fn trial_counter_is_deterministic_every_5() {
    let cfg = cfg_with_trial(trial_json("opencode-go/deepseek-v4.1-flash#max"));
    let adapter = CoreAdapter::default();
    for i in 1..=10u64 {
        let mut st = State::default();
        // Distinct ask per turn: the draw is per-turn (ask-hash scoped).
        let acts = adapter.step(&mut st, &cfg, &ctx_child(), &ana_primary(&format!("design a migration {i}")), &verdict_complex(), NOW + i);
        assert_eq!(acts.len(), 1, "step {i} must emit one action: {acts:?}");
        let is_trial = acts[0].ref_.as_ref().map(|r| r.model == "deepseek-v4.1-flash").unwrap_or(false);
        assert_eq!(is_trial, i % 5 == 0, "step {i} trial={is_trial}, expected every 5th");
        if is_trial {
            // The marker rides wherever the brain put the row: a
            // `record` action carries it; a `switch` action's row lives
            // on the (now-cleared) pending switch, so the cause is
            // attested by the substituted ref + the no-pin assertions.
            if acts[0].row.is_some() {
                assert_eq!(acts[0].row.as_ref().map(|r| r.cause.as_str()), Some("trial"));
            }
            assert!(st.pending_switch.is_none(), "trial must never leave a pending switch");
            assert!(st.last_ref.is_none(), "trial must never pin last_ref");
            assert!(st.pending_trial_ref.is_some(), "whole-turn trial pin installed");
        }
    }
}

#[test]
fn trial_does_not_fire_for_lead_or_when_disabled_or_unconfigured() {
    let cfg = cfg_with_trial(trial_json("opencode-go/deepseek-v4.1-flash#max"));
    let adapter = CoreAdapter::default();
    // Lead session: never a trial, even on the 5th counter push.
    let mut lead = duskrouter_server::pipeline::SessionContext {
        session_id: Some("lead-1".to_string()),
        affinity: None,
        is_child: false,
        parent_session_id: None,
        turn_index: None,
        router_key: "auto".to_string(),
        router_cfg: Default::default(),
        relay_headers: Vec::new(),
        aliases: duskrouter_server::session_alias::SessionAliases::default(),
    };
    for i in 1..=5u64 {
        let mut st = State::default();
        let acts = adapter.step(&mut st, &cfg, &lead, &ana_primary("design a migration"), &verdict_complex(), NOW + i);
        assert_ne!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "lead step {i} must never trial");
    }
    let _ = &mut lead;
    // Disabled trial never fires.
    let cfg_off = cfg_with_trial(json!({"enabled": false, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 5}));
    for i in 1..=5u64 {
        let mut st = State::default();
        let acts = adapter.step(&mut st, &cfg_off, &ctx_child(), &ana_primary("design a migration"), &verdict_complex(), NOW + 100 + i);
        assert_ne!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "disabled step {i} must not trial");
    }
    // Unconfigured (no trial key) never fires.
    let cfg_none = cfg_with_trial(json!(null));
    // cfg_with_trial inserts trial:null — treat as unconfigured.
    for i in 1..=5u64 {
        let mut st = State::default();
        let acts = adapter.step(&mut st, &cfg_none, &ctx_child(), &ana_primary("design a migration"), &verdict_complex(), NOW + 200 + i);
        assert_ne!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "unconfigured step {i}");
    }
}

#[test]
fn trial_config_validates_and_rejects_bad_candidate() {
    let good = json!({
        "duskrouter": {"connections": {"opencode-go": {"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go"}}},
        "auto": {
            "mode": "shadow",
            "trial": {"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 5},
            "tiers": {"SIMPLE": ["opencode-go/deepseek-v4.1-flash"], "MEDIUM": ["opencode-go/deepseek-v4.1-flash"], "COMPLEX": ["opencode-go/deepseek-v4.1-flash"], "REASONING": ["opencode-go/deepseek-v4.1-flash"]}
        }
    });
    let cfg = build_runtime(&good.to_string()).unwrap();
    assert!(validate_duskrouter(&cfg).is_ok(), "valid trial config must pass: {:?}", validate_duskrouter(&cfg).err());

    for bad in [
        json!({"enabled": true, "candidate": "not a ref", "every": 5}),
        json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 0}),
        json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 2.5}),
        json!({"enabled": "yes", "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 5}),
    ] {
        let mut doc = good.clone();
        doc["auto"]["trial"] = bad.clone();
        // Raw-shape gate in build_runtime (normalization would drop a
        // malformed candidate silently, so rejection happens pre-normalize).
        assert!(build_runtime(&doc.to_string()).is_err(), "bad trial must fail: {bad}");
    }
}

#[test]
fn trial_pins_no_persistent_state_and_reverts_next_turn() {
    // every=2 (minimum): fresh state per step; draws 2 and 4 trial
    // and must leave no persistent pin behind.
    let cfg = cfg_with_trial(json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 2}));
    let adapter = CoreAdapter::default();
    let mut st = State::default();
    let nil: Option<String> = None;
    for i in 1..=4u64 {
        let mut st_i = State::default();
        // Distinct ask per step (per-turn draw); same session carrier.
        let acts = adapter.step(&mut st_i, &cfg, &ctx_child(), &ana_primary(&format!("design a migration {i}")), &verdict_complex(), NOW + i);
        assert_eq!(acts.len(), 1, "step {i} must emit one action");
        if i % 2 == 0 {
            assert_eq!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "step {i} must trial");
            assert!(st_i.last_ref.is_none(), "step {i}: trial must never pin last_ref");
            assert!(st_i.pending_switch.as_ref().is_none_or(|p| !matches!(p.ref_.model.as_str(), "deepseek-v4.1-flash")), "step {i}: trial must never land in pending_switch");
            assert!(st_i.tier.is_none(), "step {i}: trial must never set tier");
        } else {
            assert_ne!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "step {i} must not trial");
        }
        let _ = &nil;
    }
    // Off: the next step follows the brain pick normally.
    let off = cfg_with_trial(json!({"enabled": false, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 2}));
    let acts = adapter.step(&mut st, &off, &ctx_child(), &ana_primary("what is x"), &verdict_complex(), NOW + 4);
    assert_ne!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "trial off: brain pick returns next turn");
}

#[test]
fn trial_counter_is_turn_scoped_not_request_scoped() {
    let cfg = cfg_with_trial(json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 2}));
    let adapter = CoreAdapter::default();
    let mut st = State::default();
    // Turn T (one ask): the counter advances ONCE for the whole turn.
    // Steps 1..3 share the ask hash, so only the first step draws; the
    // trial pin then carries the turn (never a per-request recount).
    for i in 1..=3u64 {
        let acts = adapter.step(&mut st, &cfg, &ctx_child(), &ana_primary("turn-scoped ask alpha"), &verdict_complex(), NOW + i);
        let is_trial = acts[0].ref_.as_ref().map(|r| r.model == "deepseek-v4.1-flash").unwrap_or(false);
        assert!(!is_trial, "turn {i}: first draw is count 1 of every=2, never a trial");
    }
    assert_eq!(adapter.trial_counter("auto"), 1, "one turn = one draw");
    // A second distinct ask draws again (count 2 → trial) and pins the turn.
    let acts = adapter.step(&mut st, &cfg, &ctx_child(), &ana_primary("turn-scoped ask beta"), &verdict_complex(), NOW + 10);
    assert_eq!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "second turn trials");
    // Mid-turn continuation (same ask) re-asserts the pin, no recount.
    let acts = adapter.step(&mut st, &cfg, &ctx_child(), &ana_primary("turn-scoped ask beta"), &verdict_complex(), NOW + 11);
    assert_eq!(acts[0].ref_.as_ref().unwrap().model, "deepseek-v4.1-flash", "whole-turn pin holds");
    assert_eq!(adapter.trial_counter("auto"), 2, "mid-turn steps never recount");
}

#[test]
fn judge_failure_holds_pinned_model_and_cache() {
    // A failed judge outcome (Heuristic/Disabled, never judged) must
    // keep the last pinned model: the adapter's unjudged-pin gate
    // returns no step, so no heuristic re-pick and no pin restamp/move.
    let cfg_off = cfg_with_trial(json!({"enabled": false, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 2}));
    let cfg = cfg_with_trial(json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 5}));
    let adapter = CoreAdapter::default();
    let mut st = State::default();
    // Establish a pin via a server-judged step + commit (trials off).
    let acts = adapter.step(&mut st, &cfg_off, &ctx_child(), &ana_primary("judge hold design"), &verdict_complex(), NOW);
    assert_eq!(acts.len(), 1);
    let pick = acts[0].ref_.clone().unwrap();
    let _ = adapter.on_commit(&mut st, &cfg_off, &ctx_child(), &pick, NOW + 1);
    let pin = st.last_ref.clone().expect("pin committed");
    assert_ne!(pin.model, "deepseek-v4.1-flash");
    // Judge fails next turn: unjudged verdict, same ask shape.
    let failed = TierVerdict {
        tier: Some(Tier::Simple),
        choice: Some("SIMPLE".to_string()),
        probs: None,
        noul: 0.0,
        from_server: false,
        source: JevSource::Heuristic,
        latency_ms: 0,
        error: Some("jev timeout".to_string()),
    };
    let acts = adapter.step(&mut st, &cfg, &ctx_child(), &ana_primary("judge hold design next"), &failed, NOW + 2);
    assert!(acts.is_empty(), "judge failure holds the pin: no re-pick step");
    assert_eq!(st.last_ref.as_ref(), Some(&pin), "pin unchanged across judge failure");
}

#[test]
fn trial_marker_reaches_decision_row() {
    let mut input = SettlementInput::default();
    input.router_key = "auto".to_string();
    input.served = Some(autorouter_core_impl::ModelRef { provider: "opencode-go".into(), model: "deepseek-v4.1-flash".into(), variant: Some("max".into()), cost_per_1k: None });
    input.cause = Some("trial".to_string());
    input.status = "ok".to_string();
    input.now_ms = NOW;
    input.request_id = "req-trial-1".to_string();
    input.trial_propensity = Some(0.2);
    let row = build_decision_row(&input, &Default::default());
    assert_eq!(row.cause.as_deref(), Some("trial"));
    let attempts: Value = serde_json::from_str(&row.attempts_json).unwrap();
    assert_eq!(attempts["trial"], true);
    assert_eq!(row.assignment.as_deref(), Some("trial"), "whole-turn trial assignment must label the row");
    assert_eq!(row.propensity, Some(0.2), "trial propensity is the effective trial rate, never 1.0");
}

#[test]
fn trial_effective_rate_denominator_and_defaults() {
    assert_eq!(trial_effective_rate(true, 5, 0), Some(0.2), "every=5");
    assert_eq!(trial_effective_rate(true, 1, 0), Some(1.0), "every=1");
    assert_eq!(trial_effective_rate(true, 5, 1), Some(0.2), "every=5 ignores lead traffic");
    assert_eq!(trial_effective_rate(true, 0, 0), Some(0.2), "every=0 defaults to 5");
    assert_eq!(trial_effective_rate(false, 5, 0), None, "disabled: no trial in denominator");
    assert_eq!(trial_effective_rate(true, 5, 5), None, "all lead traffic: no trial-eligible pool");
    assert_eq!(trial_effective_rate(true, 5, 4), Some(0.2), "every=5, lead=4 of 5: stride rate over the eligible pool");
}

#[test]
fn trial_legacy_task_split_key_normalizes_and_gates() {
    let legacy = json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "task_split": 4});
    let cfg = cfg_with_trial(legacy.clone());
    assert_eq!(cfg.default_router.trial_every, 4, "legacy task_split must normalize to every");
    let adapter = CoreAdapter::default();
    let mut st = State::default();
    let acts = adapter.step(&mut st, &cfg, &ctx_child(), &ana_primary("design a migration"), &verdict_complex(), NOW + 99);
    let _ = acts;
    let good = json!({
        "duskrouter": {"connections": {"opencode-go": {"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go"}}},
        "auto": {"mode": "shadow", "trial": {"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "task_split": 4}, "tiers": {"SIMPLE": ["opencode-go/deepseek-v4.1-flash"], "MEDIUM": ["opencode-go/deepseek-v4.1-flash"], "COMPLEX": ["opencode-go/deepseek-v4.1-flash"], "REASONING": ["opencode-go/deepseek-v4.1-flash"]}}
    });
    assert!(build_runtime(&good.to_string()).is_ok(), "legacy key passes the raw gate");
    for bad in [
        json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 5, "task_split": 4}),
        json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "task_split": 0}),
        json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "task_split": 2.5}),
        json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "taskSplit": 4}),
    ] {
        let mut doc = good.clone();
        doc["auto"]["trial"] = bad.clone();
        assert!(build_runtime(&doc.to_string()).is_err(), "bad trial must fail: {bad}");
    }
}

#[test]
fn whole_turn_trial_rollup_carries_assignment_and_propensity() {
    let mut meta = SessionMeta::default();
    meta.turn_index = 7;
    meta.pending_first_provider = Some("opencode-go".to_string());
    meta.pending_first_model = Some("deepseek-v4.1-flash".to_string());
    meta.pending_first_tier = Some("MEDIUM".to_string());
    meta.pending_first_router = Some("auto".to_string());
    meta.pending_is_child = true;
    meta.pending_task_type = Some("test".to_string());
    meta.pending_attempts = 2;
    meta.pending_cost_usd = Some(0.10);
    meta.pending_last_status = Some("ok".to_string());
    meta.pending_assignment = Some("trial".to_string());
    meta.pending_propensity = Some(0.2);
    let row = meta.pending_rollup("ses-trial", NOW as i64).expect("rollup");
    assert_eq!(row.assignment.as_deref(), Some("trial"));
    assert_eq!(row.propensity, Some(0.2));
    assert_eq!(row.list_cost_usd, Some(0.10));
}

#[test]
fn trial_cost_stays_out_of_candidate_cost_per_clean() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(dir.path()).unwrap();
    let mk = |session: &str, turn: i64, cand: &str, cost: f64, clean: bool, assignment: Option<&str>, propensity: Option<f64>| duskrouter_server::store::TaskRollupRow {
        session_id: session.to_string(), turn_index: turn, role: Some("sub".to_string()), tier: Some("MEDIUM".to_string()), task_type: Some("test".to_string()),
        candidate: Some(cand.to_string()), provider: Some("prov".to_string()), model: Some(cand.to_string()), variant: None,
        router_key: Some("auto".to_string()), is_child: Some(1), clean: Some(i64::from(clean)), basis: "objective".to_string(),
        closed_ms: NOW as i64, list_cost_usd: Some(cost), quota_tokens: Some(1000), attempts: 1,
        propensity, assignment: assignment.map(str::to_string), ..Default::default()
    };
    // Candidate: 1 clean router task at $0.10 (control noise the trial must not inflate).
    store.record_task_rollup(mk("s1", 1, "opencode-go/deepseek-v4.1-flash", 0.10, true, Some("router"), Some(1.0))).unwrap();
    // Trial task at $1.00 — if it leaked into cost-per-clean, cpc jumps to $0.55.
    store.record_task_rollup(mk("s2", 1, "opencode-go/deepseek-v4.1-flash", 1.00, true, Some("trial"), Some(0.2))).unwrap();
    let rows = store.rollup_suggestions(NOW as i64).unwrap();
    let cand = rows.iter().find(|r| r.candidate.as_deref() == Some("opencode-go/deepseek-v4.1-flash")).expect("candidate row");
    assert!((cand.decayed_cost_per_clean - 0.10).abs() < 1e-9, "trial cost leaked into CPC: {}", cand.decayed_cost_per_clean);
    assert_eq!(cand.n_trial, 1);
    assert!((cand.trial_premium_usd - 1.00).abs() < 1e-9, "trial premium{}", cand.trial_premium_usd);
    assert!((cand.trial_effective_n - 1.0).abs() < 1e-9, "trial eff n{}", cand.trial_effective_n);
    assert!((cand.trial_cost_per_clean - 1.00).abs() < 1e-9, "trial cpc{}", cand.trial_cost_per_clean);
    assert_eq!(parse_ref_string("opencode-go/deepseek-v4.1-flash#max").map(|r| r.model).as_deref(), Some("deepseek-v4.1-flash"));
    store.shutdown().unwrap();
}

#[test]
fn trial_lead_rows_never_count_toward_denominator() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(dir.path()).unwrap();
    let mk = |session: &str, turn: i64, role: &str, is_child: i64, assignment: &str| duskrouter_server::store::TaskRollupRow {
        session_id: session.to_string(), turn_index: turn, role: Some(role.to_string()), tier: Some("MEDIUM".to_string()), task_type: Some("test".to_string()),
        candidate: Some("opencode-go/deepseek-v4.1-flash".to_string()), provider: Some("opencode-go".to_string()), model: Some("deepseek-v4.1-flash".to_string()), variant: None,
        router_key: Some("auto".to_string()), is_child: Some(is_child), clean: Some(1), basis: "objective".to_string(),
        closed_ms: NOW as i64, list_cost_usd: Some(0.10), quota_tokens: Some(1000), attempts: 1,
        propensity: Some(1.0), assignment: Some(assignment.to_string()), ..Default::default()
    };
    store.record_task_rollup(mk("lead1", 1, "lead", 0, "router")).unwrap();
    store.record_task_rollup(mk("lead2", 1, "lead", 0, "router")).unwrap();
    store.record_task_rollup(mk("sub1", 1, "sub", 1, "trial")).unwrap();
    store.record_task_rollup(mk("sub2", 1, "sub", 1, "router")).unwrap();
    let rows = store.rollup_suggestions(NOW as i64).unwrap();
    // Aggregates group by role, so the sub stratum is its own row.
    let sub = rows.iter().find(|r| r.role.as_deref() == Some("sub") && r.candidate.as_deref() == Some("opencode-go/deepseek-v4.1-flash")).expect("sub row");
    assert_eq!(sub.n_trial, 1, "trial rows counted inside the sub stratum only");
    let lead = rows.iter().find(|r| r.role.as_deref() == Some("lead")).expect("lead row");
    assert_eq!(lead.n_trial, 0, "lead traffic never enters the trial denominator");
    store.shutdown().unwrap();
}

// ---- review fixes (§5.9 hardening) ----------------------------------------

fn trial_doc(candidate: &str, connections: Value) -> Value {
    json!({
        "duskrouter": {"connections": connections},
        "auto": {
            "mode": "shadow",
            "trial": {"enabled": true, "candidate": candidate, "every": 5},
            "tiers": {"SIMPLE": ["opencode-go/deepseek-v4.1-flash"], "MEDIUM": ["opencode-go/deepseek-v4.1-flash"], "COMPLEX": ["opencode-go/deepseek-v4.1-flash"], "REASONING": ["opencode-go/deepseek-v4.1-flash"]}
        }
    })
}

#[test]
fn trial_candidate_unknown_connection_rejected() {
    // Item 1: candidate provider must be a configured connection
    // (mirrors the tier check; builtin ids do not exempt the candidate).
    let bad = trial_doc(
        "unknown-prov/deepseek-v4.1-flash",
        json!({"opencode-go": {"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go"}}),
    );
    let cfg = build_runtime(&bad.to_string()).expect("shape parses");
    let err = validate_duskrouter(&cfg).expect_err("unknown candidate connection must fail");
    assert!(err.contains("trial"), "error names the trial field: {err}");
    assert!(err.contains("unknown-prov"), "error names the provider: {err}");

    let builtin = trial_doc(
        "opencode-go/deepseek-v4.1-flash#max",
        json!({"other": {"type": "openai-compat", "baseUrl": "https://example.com/v1"}}),
    );
    let cfg2 = build_runtime(&builtin.to_string()).expect("shape parses");
    let err2 = validate_duskrouter(&cfg2).expect_err("builtin id without a connection must fail for the candidate");
    assert!(err2.contains("trial"), "builtin candidate error names trial: {err2}");

    let good = trial_doc(
        "opencode-go/deepseek-v4.1-flash#max",
        json!({"opencode-go": {"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go"}}),
    );
    let cfg3 = build_runtime(&good.to_string()).expect("shape parses");
    assert!(validate_duskrouter(&cfg3).is_ok(), "configured candidate passes: {:?}", validate_duskrouter(&cfg3).err());
}

#[test]
fn trial_bare_grouped_candidate_accepted() {
    // GUI grouped-only picker saves bare grouped keys verbatim into
    // trial.candidate (e.g. "deepseek-v4.1-flash"). Like tier entries,
    // bare grouped refs are valid: core parse_ref_string yields an
    // empty provider, and build_runtime must accept them.
    let connections = json!({"opencode-go": {"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go"}});
    let runtime = build_runtime(&trial_doc("deepseek-v4.1-flash", connections.clone()).to_string())
        .expect("bare grouped trial candidate must pass build_runtime");
    let parsed = duskrouter_server::pipeline::parse_auto_config(&runtime.merged);
    let cand = parsed.default_router.trial_candidate.expect("trial candidate parsed");
    assert_eq!(cand.model, "deepseek-v4.1-flash");
    assert!(cand.provider.is_empty(), "bare grouped ref carries empty provider, got {:?}", cand.provider);
    assert!(
        validate_duskrouter(&runtime).is_ok(),
        "bare grouped auto trial candidate must pass validate_duskrouter: {:?}",
        validate_duskrouter(&runtime).err()
    );

    let named = json!({
        "duskrouter": {"connections": connections},
        "auto": {
            "mode": "shadow",
            "routers": {
                "lead-agent-router": {"trial": {"enabled": true, "candidate": "deepseek-v4.1-flash", "every": 5}}
            },
            "tiers": {"SIMPLE": ["opencode-go/deepseek-v4.1-flash"], "MEDIUM": ["opencode-go/deepseek-v4.1-flash"], "COMPLEX": ["opencode-go/deepseek-v4.1-flash"], "REASONING": ["opencode-go/deepseek-v4.1-flash"]}
        }
    });
    let runtime2 = build_runtime(&named.to_string())
        .expect("bare grouped per-router trial candidate must pass build_runtime");
    let parsed2 = duskrouter_server::pipeline::parse_auto_config(&runtime2.merged);
    let cand2 = parsed2.routers.get("lead-agent-router").expect("named router").trial_candidate.clone().expect("named trial candidate parsed");
    assert_eq!(cand2.model, "deepseek-v4.1-flash");
    assert!(cand2.provider.is_empty(), "bare grouped ref carries empty provider, got {:?}", cand2.provider);
    assert!(
        validate_duskrouter(&runtime2).is_ok(),
        "bare grouped per-router trial candidate must pass validate_duskrouter: {:?}",
        validate_duskrouter(&runtime2).err()
    );
}

#[test]
fn trial_every_minimum_two_everywhere() {
    // Item 6: `every` minimum is 2 (raw shape + core normalize); default 5.
    for bad_every in [1u64, 0] {
        let mut doc = trial_doc(
            "opencode-go/deepseek-v4.1-flash#max",
            json!({"opencode-go": {"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go"}}),
        );
        doc["auto"]["trial"]["every"] = json!(bad_every);
        assert!(build_runtime(&doc.to_string()).is_err(), "every={bad_every} must fail the raw-shape gate");
    }
    let mut legacy1 = trial_doc(
        "opencode-go/deepseek-v4.1-flash#max",
        json!({"opencode-go": {"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go"}}),
    );
    legacy1["auto"]["trial"] = json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "task_split": 1});
    assert!(build_runtime(&legacy1.to_string()).is_err(), "legacy task_split=1 must fail too");

    // Core normalize: every<2 falls back to the default 5.
    let cfg = cfg_with_trial(json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 1}));
    assert_eq!(cfg.default_router.trial_every, 5, "core: every=1 normalizes to default 5");
    let legacy_cfg = cfg_with_trial(json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "task_split": 1}));
    assert_eq!(legacy_cfg.default_router.trial_every, 5, "core: task_split=1 normalizes to default 5");
    let ok2 = cfg_with_trial(json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 2}));
    assert_eq!(ok2.default_router.trial_every, 2, "every=2 stays 2");
}

#[test]
fn trial_named_routers_do_not_inherit_auto_trial() {
    // Item 7: named routers must not inherit Auto's trial_* fields.
    let v = json!({
        "version": "1",
        "mode": "enforce",
        "trial": {"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 3},
        "tiers": {
            "SIMPLE": [{"provider":"prov","model":"simple-0"}],
            "MEDIUM": [{"provider":"prov","model":"medium-0"}],
            "COMPLEX": [{"provider":"prov","model":"complex-0"}],
            "REASONING": [{"provider":"prov","model":"reasoning-0"}]
        },
        "routers": {
            "bare": {"name": "Bare"},
            "own": {"name": "Own", "trial": {"enabled": true, "candidate": "opencode-go/hy4-flash", "every": 4}}
        }
    });
    let cfg = parse_config_value(&v).expect("parse");
    assert!(cfg.default_router.trial_enabled);
    assert_eq!(cfg.default_router.trial_every, 3);
    let bare = cfg.routers.get("bare").expect("bare router");
    assert!(!bare.trial_enabled, "bare named router must not inherit trial_enabled");
    assert!(bare.trial_candidate.is_none(), "bare named router must not inherit the candidate");
    assert_eq!(bare.trial_every, 5, "bare named router keeps the default stride");
    let own = cfg.routers.get("own").expect("own router");
    assert!(own.trial_enabled, "explicit named trial enables");
    assert_eq!(own.trial_every, 4, "explicit named trial keeps its stride");
    assert_eq!(own.trial_candidate.as_ref().map(|c| c.model.as_str()), Some("hy4-flash"));

    // Round-trip: normalize must not emit a trial block for the bare router.
    let normalized = autorouter_core_impl::config::normalize_config_json(&cfg);
    assert!(normalized["routers"]["bare"].get("trial").is_none(), "normalize must omit bare trial: {}", normalized["routers"]["bare"]);
    assert_eq!(normalized["routers"]["own"]["trial"]["every"], 4, "normalize keeps the explicit trial");
    assert_eq!(normalized["trial"]["every"], 3, "normalize keeps the Auto trial");
}

#[test]
fn judge_failure_with_cold_pin_steps_to_pinned_verdict() {
    // Item 9: the judge-failure hold applies only while the pin is
    // warm (provider cache TTL). A cold pin steps with the pinned
    // verdict so the brain can repick. Warm-hold behavior stays in
    // `judge_failure_holds_pinned_model_and_cache` above.
    let cfg = cfg_with_trial(json!({"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 5}));
    let adapter = CoreAdapter::default();
    let mut st = State::default();
    let acts = adapter.step(&mut st, &cfg, &ctx_child(), &ana_primary("cold pin design"), &verdict_complex(), NOW);
    assert_eq!(acts.len(), 1);
    let pick = acts[0].ref_.clone().unwrap();
    let _ = adapter.on_commit(&mut st, &cfg, &ctx_child(), &pick, NOW + 1);
    let _pin = st.last_ref.clone().expect("pin committed");
    assert!(st.switched_at.is_some(), "commit stamps switched_at");
    let switched_at = st.switched_at.unwrap();
    // Cold: well past the 300 s provider TTL (ttlTable defaultMs=300000).
    let cold_now = switched_at + 301_000;
    let failed = TierVerdict {
        tier: Some(Tier::Simple),
        choice: Some("SIMPLE".to_string()),
        probs: None,
        noul: 0.0,
        from_server: false,
        source: JevSource::Heuristic,
        latency_ms: 0,
        error: Some("jev timeout".to_string()),
    };
    let acts_cold = adapter.step(&mut st, &cfg, &ctx_child(), &ana_primary("cold pin design next"), &failed, cold_now);
    assert!(!acts_cold.is_empty(), "cold pin must step with the pinned verdict so the brain can repick: {acts_cold:?}");
}


