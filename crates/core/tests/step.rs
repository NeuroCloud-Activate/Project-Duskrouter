use autorouter_core_impl::{parse_config, step};
use serde_json::{json, Value};

fn mr(provider: &str, model: &str, variant: Option<&str>) -> Value {
    match variant {
        Some(v) => json!({"provider": provider, "model": model, "variant": v}),
        None => json!({"provider": provider, "model": model}),
    }
}

fn auto() -> Value {
    mr("autorouter", "Auto", None)
}

fn raw_config(mode: &str) -> String {
    json!({
        "version": "1",
        "mode": mode,
        "endpoint": {"url": "http://127.0.0.1:8013/v1/systemone", "model": "jev"},
        "tiers": {
            "SIMPLE": [{"provider":"prov","model":"simple-0","variant":"low","costPer1k":0.5},
                       {"provider":"prov","model":"simple-0","variant":"high","costPer1k":0.8}],
            "MEDIUM": [{"provider":"prov","model":"medium-0","variant":"low","costPer1k":1.0},
                       {"provider":"prov","model":"medium-0","variant":"high","costPer1k":1.5},
                       {"provider":"prov2","model":"medium-pricey","costPer1k":3.0}],
            "COMPLEX": [{"provider":"prov","model":"complex-0","costPer1k":4.0}],
            "REASONING": [{"provider":"prov","model":"reasoning-0","variant":"high","costPer1k":8.0}]
        },
        "struggleThreshold": 0.35,
        "escalationCap": 1,
        "ttlTable": {"defaultMs": 300000}
    })
    .to_string()
}

fn cfg(mode: &str) -> String {
    parse_config(raw_config(mode)).expect("parse_config")
}

fn run(state: &Value, event: Value, config: &str) -> Value {
    let out = step(&state.to_string(), &event.to_string(), config).expect("step");
    serde_json::from_str(&out).expect("step output json")
}

fn acts(out: &Value) -> &Vec<Value> {
    out["actions"].as_array().expect("actions array")
}

fn jev(probs: Value) -> Value {
    json!({"tierProbs": probs, "struggleNoul": 0.0})
}

fn jev_medium() -> Value {
    jev(json!({"simple":0.1,"medium":0.8,"complex":0.05,"reasoning":0.05}))
}

fn prompt(now: u64, current: Value, text: &str, jev: Value) -> Value {
    json!({"type":"prompt","now":now,"sessionID":"s1","text":text,
           "contextTokens":100000,"current":current,"jev":jev})
}

fn selected(now: u64, r: Value, origin: &str) -> Value {
    json!({"type":"model_selected","now":now,"sessionID":"s1","ref":r,"origin":origin})
}

/// Route to MEDIUM rung 0 and confirm it. Returns (state after confirm).
fn routed_medium(config: &str) -> Value {
    let out = run(&json!({}), prompt(1_000_000, auto(), "do the work", jev_medium()), config);
    assert_eq!(acts(&out).len(), 1, "prompt out={out}");
    assert_eq!(out["actions"][0]["type"], "switch", "out={out}");
    let st = out["state"].clone();
    let out = run(&st, selected(1_000_100, mr("prov", "medium-0", Some("low")), "ours"), config);
    assert_eq!(out["actions"][0]["type"], "record", "out={out}");
    out["state"].clone()
}

#[test]
fn parse_config_normalizes_refs_and_case_insensitive_keys() {
    let raw = json!({
        "mode": "SHADOW",
        "struggleThreshold": 2.0,
        "escalationCap": 2.9,
        "ttlTable": {"defaultMs": 1234},
        "tiers": {
            "simple": ["prov/simple-0#low",
                       {"providerID":"p2","modelID":"m2","costPer1k":2.5},
                       {"provider":"p3","model":"m3","variant":"high"}],
            "Medium": ["prov/medium-0"]
        }
    })
    .to_string();
    let out = parse_config(raw).expect("parse_config");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["mode"], "shadow", "v={v}");
    assert_eq!(v["struggleThreshold"], json!(1.0), "v={v}"); // clamped
    assert_eq!(v["escalationCap"], json!(2), "v={v}"); // floored
    assert_eq!(v["ttlTable"]["defaultMs"], json!(1234.0), "v={v}");
    let simple = v["tiers"]["SIMPLE"].as_array().unwrap();
    assert_eq!(simple.len(), 3, "v={v}");
    assert_eq!(simple[0], json!({"provider":"prov","model":"simple-0","variant":"low"}));
    assert_eq!(simple[1]["costPer1k"], json!(2.5));
    assert_eq!(simple[2]["provider"], "p3");
    assert_eq!(v["tiers"]["MEDIUM"][0]["model"], "medium-0");
    assert_eq!(v["endpoint"]["url"], json!(""));
}

#[test]
fn parse_config_rejects_garbage_and_non_objects() {
    assert!(parse_config("not json".to_string()).is_err());
    assert!(parse_config("[1,2]".to_string()).is_err());
    assert!(parse_config("42".to_string()).is_err());
    assert!(parse_config("\"x\"".to_string()).is_err());
}

#[test]
fn parse_config_lenient_defaults_for_empty_object() {
    let out = parse_config("{}".to_string()).expect("parse_config");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["mode"], "shadow");
    assert_eq!(v["version"], "1");
    assert_eq!(v["struggleThreshold"], json!(0.35));
    assert_eq!(v["escalationCap"], json!(1));
    assert_eq!(v["ttlTable"]["defaultMs"], json!(300000.0));
    assert_eq!(v["tiers"]["SIMPLE"], json!([]));
    assert_eq!(v["tiers"]["REASONING"], json!([]));
}

#[test]
fn parse_config_string_ref_edges_match_js_semantics() {
    let raw = json!({"tiers": {"SIMPLE": [
        "noslash", "/modelonly", "prov/", "prov/model#", "prov/model#v1#v2", "  prov/ok#low  "
    ]}})
    .to_string();
    let out = parse_config(raw).expect("parse_config");
    let v: Value = serde_json::from_str(&out).unwrap();
    let simple = v["tiers"]["SIMPLE"].as_array().unwrap();
    // Invalid refs dropped; "prov/model#" keeps model with no variant;
    // variant is after the LAST '#', so model is "model#v1". A bare
    // noslash name is a grouped ref (empty provider, review CRIT-3).
    assert_eq!(simple.len(), 4, "v={v}");
    assert_eq!(simple[0], json!({"provider":"","model":"noslash"}));
    assert_eq!(simple[1], json!({"provider":"prov","model":"model"}));
    assert_eq!(simple[2], json!({"provider":"prov","model":"model#v1","variant":"v2"}));
    assert_eq!(simple[3], json!({"provider":"prov","model":"ok","variant":"low"}));
}

#[test]
fn prompt_switch_then_confirm_records_without_early_pin_update() {
    let config = cfg("enforce");
    let out = run(&json!({}), prompt(1_000_000, auto(), "do the work", jev_medium()), &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "switch");
    assert_eq!(out["actions"][0]["ref"]["model"], "medium-0");
    // Pin/switchedAt commit only on confirmation.
    assert!(out["state"]["lastRef"].is_null(), "out={out}");
    assert!(out["state"]["switchedAt"].is_null(), "out={out}");
    assert!(!out["state"]["pendingSwitch"].is_null(), "out={out}");

    let st = out["state"].clone();
    let out = run(&st, selected(1_000_100, mr("prov", "medium-0", Some("low")), "ours"), &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "record");
    assert_eq!(out["actions"][0]["row"]["est_cost"], json!(100.0));
    assert_eq!(out["actions"][0]["row"]["baseline_cost"], json!(800.0));
    assert_eq!(out["actions"][0]["row"]["cache_action"], "switch");
    assert_eq!(out["state"]["lastRef"]["model"], "medium-0");
    assert_eq!(out["state"]["pendingRef"]["model"], "medium-0");
    assert_eq!(out["state"]["switchedAt"], json!(1_000_100));
    assert_eq!(out["state"]["tier"], "MEDIUM");
    // onAuto = Auto routing armed (session now physically on the picked model).
    assert_eq!(out["state"]["onAuto"], json!(true));
}

#[test]
fn stay_reconfirm_does_not_refresh_switched_at() {
    let config = cfg("enforce");
    let st = routed_medium(&config);
    // Session stays on the picked model after the turn (no restore-to-Auto),
    // so the next prompt arrives with current == lastRef and re-routes.
    // Same decision model = pin: recorded immediately, switchedAt unmoved.
    let out = run(
        &st,
        prompt(1_500_000, mr("prov", "medium-0", Some("low")), "more work", jev_medium()),
        &config,
    );
    assert_eq!(out["actions"][0]["type"], "record", "out={out}");
    assert_eq!(out["actions"][0]["row"]["cache_action"], "stay", "out={out}");
    assert_eq!(out["state"]["switchedAt"], json!(1_000_100), "out={out}");
    assert_eq!(out["state"]["pendingRef"]["model"], "medium-0", "out={out}");
}

#[test]
fn prompt_on_non_auto_model_does_nothing() {
    let config = cfg("enforce");
    let out = run(
        &json!({}),
        prompt(1_000_000, mr("other", "manual-0", None), "hi", jev_medium()),
        &config,
    );
    assert_eq!(acts(&out).len(), 0, "out={out}");
    assert_eq!(out["state"]["gen"], json!(1), "out={out}");
    assert_eq!(out["state"]["onAuto"], json!(false));
}

#[test]
fn shadow_prompt_records_but_never_touches_real_pin() {
    let config = cfg("shadow");
    let out = run(&json!({}), prompt(1_000_000, auto(), "do the work", jev_medium()), &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "record");
    assert_eq!(out["actions"][0]["row"]["shadow"], json!(true));
    assert!(out["state"]["lastRef"].is_null(), "out={out}");
    assert!(out["state"]["pendingRef"].is_null(), "out={out}");
    assert!(out["state"]["switchedAt"].is_null(), "out={out}");
}

#[test]
fn tool_result_escalates_once_and_bumps_only_on_confirm() {
    let config = cfg("enforce");
    let mut st = routed_medium(&config);
    let tool = |now: u64, failed: bool| {
        json!({"type":"tool_result","now":now,"sessionID":"s1","tool":"shell.read",
               "callSignature":"sig-1","failed":failed})
    };
    for now in [1_001_000u64, 1_002_000] {
        let out = run(&st, tool(now, false), &config);
        assert_eq!(acts(&out).len(), 0, "out={out}");
        st = out["state"].clone();
    }
    // Third identical call: repeat_count 3 -> one-tier escalation switch.
    let out = run(&st, tool(1_003_000, false), &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["ref"]["model"], "complex-0");
    assert_eq!(out["state"]["bumps"], json!(0), "not bumped yet: {out}");
    let st = out["state"].clone();
    let out = run(&st, selected(1_003_100, mr("prov", "complex-0", None), "ours"), &config);
    assert_eq!(out["actions"][0]["type"], "record");
    assert_eq!(out["actions"][0]["row"]["via"], "tool.execute.after");
    assert_eq!(out["state"]["bumps"], json!(1), "out={out}");
    assert_eq!(out["state"]["tier"], "COMPLEX");
    assert_eq!(out["state"]["switchedAt"], json!(1_003_100));
    // Cap reached (1): further triggers emit no switch.
    let out = run(&out["state"].clone(), tool(1_004_000, true), &config);
    assert_eq!(acts(&out).len(), 0, "out={out}");
}

#[test]
fn graded_same_tool_same_error_kind_escalates_on_third_varied_retry() {
    // Varied args, same tool + same coarse error kind: exact-sig
    // repeat stays 1, graded repeat reaches 3 and escalates.
    let config = cfg("enforce");
    let mut st = routed_medium(&config);
    let tool = |now: u64, cmd: &str| {
        json!({"type":"tool_result","now":now,"sessionID":"s1","tool":"shell",
               "input":{"command":cmd},"failed":true,"errorKind":"exit_nonzero"})
    };
    let out = run(&st, tool(1_001_000, "cargo test a"), &config);
    st = out["state"].clone();
    assert_eq!(st["mechanical"]["gradedRepeatCount"], json!(1), "out={out}");
    assert_eq!(st["mechanical"]["repeatCount"], json!(1), "out={out}");
    let out = run(&st, tool(1_002_000, "cargo test b"), &config);
    st = out["state"].clone();
    assert_eq!(acts(&out).len(), 0, "out={out}");
    let out = run(&st, tool(1_003_000, "cargo test c"), &config);
    st = out["state"].clone();
    assert_eq!(st["mechanical"]["gradedRepeatCount"], json!(3), "out={out}");
    assert_eq!(acts(&out).len(), 1, "graded thr escalates: {out}");
    assert_eq!(out["actions"][0]["ref"]["model"], "complex-0", "out={out}");
}

#[test]
fn different_error_kinds_do_not_grade_together() {
    let config = cfg("enforce");
    let mut st = routed_medium(&config);
    let tool = |now: u64, cmd: &str, kind: &str| {
        json!({"type":"tool_result","now":now,"sessionID":"s1","tool":"shell",
               "input":{"command":cmd},"failed":true,"errorKind":kind})
    };
    st = run(&st, tool(1_001_000, "a", "exit_nonzero"), &config)["state"].clone();
    st = run(&st, tool(1_002_000, "b", "timeout"), &config)["state"].clone();
    let out = run(&st, tool(1_003_000, "c", "exit_nonzero"), &config);
    // Graded count peaks at 2: kinds never merged. (The pre-existing
    // fail>=3 leg does fire on the third failure overall — that is
    // today's behaviour, pinned here so it is not misread as grading.)
    assert_eq!(out["state"]["mechanical"]["gradedRepeatCount"], json!(2), "out={out}");
    assert_eq!(out["state"]["gradedCounts"], json!({"shell\nexit_nonzero": 2, "shell\ntimeout": 1}), "out={out}");
}

#[test]
fn expected_failures_do_not_count_toward_struggle() {
    // Test-first "red" runs: failed:true + expectedFailure:true must
    // not increment failCount, graded repeats, or edit-fail loop,
    // and must never escalate even when repeated.
    let config = cfg("enforce");
    let mut st = routed_medium(&config);
    for (now, cmd) in [(1_001_000u64, "cargo test red_a"), (1_002_000, "cargo test red_b"), (1_003_000, "cargo test red_c")] {
        let ev = json!({"type":"tool_result","now":now,"sessionID":"s1","tool":"shell.edit",
                       "input":{"command":cmd},"failed":true,
                       "expectedFailure":true,"errorKind":"exit_nonzero"});
        let out = run(&st, ev, &config);
        assert_eq!(acts(&out).len(), 0, "expected fail must not escalate: {out}");
        st = out["state"].clone();
    }
    assert_eq!(st["mechanical"]["failCount"], json!(0), "st={st}");
    assert_eq!(st["mechanical"]["gradedRepeatCount"], json!(0), "st={st}");
    assert_eq!(st["mechanical"]["editFailLoop"], json!(false), "st={st}");
    // Expected hits must not move any struggle counter, exact-sig included.
    assert_eq!(st["mechanical"]["repeatCount"], json!(0), "expected must not count: st={st}");
    assert_eq!(st["mechanical"]["failCount"], json!(0), "expected contributes nothing: st={st}");
    // Same expected call repeated exactly: repeat_count may rise, but
    // expected failures must still never escalate.
    let mut st2 = routed_medium(&config);
    for now in [2_001_000u64, 2_002_000, 2_003_000] {
        let ev = json!({"type":"tool_result","now":now,"sessionID":"s1","tool":"shell",
                       "callSignature":"red-sig","failed":true,
                       "expectedFailure":true,"errorKind":"exit_nonzero"});
        let out = run(&st2, ev, &config);
        // The generic exact-repeat leg reading repeat_count>=3 would
        // escalate here; expected failures are exempted in tool_event
        // by clearing the struggle input when the latest hit is expected.
        assert_eq!(acts(&out).len(), 0, "expected exact repeat must not escalate: {out}");
        st2 = out["state"].clone();
    }
    // Review §2 poison probe: 3 expected hits leave repeat_count 0;
    // the next REAL hit on the same signature counts 1 and must not
    // escalate at once.
    assert_eq!(st2["mechanical"]["repeatCount"], json!(0), "expected poisoned repeat: st2={st2}");
    let real = json!({"type":"tool_result","now":2_004_000,"sessionID":"s1","tool":"shell",
        "callSignature":"red-sig","failed":true,"errorKind":"exit_nonzero"});
    let out = run(&st2, real, &config);
    assert_eq!(acts(&out).len(), 0, "1 real after expected must not escalate: {out}");
    assert_eq!(out["state"]["mechanical"]["repeatCount"], json!(1), "{out}");
    assert_eq!(out["state"]["mechanical"]["failCount"], json!(1), "{out}");
}

#[test]
fn bare_failures_without_kind_do_not_merge_into_graded() {
    // Review §4: a bare `failed:true` (no kind derivable) must not
    // accrue a graded kind that duplicates fail_count; fail>=3
    // on its own still escalates on the third.
    let config = cfg("enforce");
    let mut st = routed_medium(&config);
    for now in [1_001_000u64, 1_002_000] {
        let out = run(&st, json!({"type":"tool_result","now":now,"sessionID":"s1","tool":"shell",
            "input":{"command":format!("cmd-{now}")},"failed":true}), &config);
        assert_eq!(acts(&out).len(), 0, "out={out}");
        st = out["state"].clone();
    }
    assert_eq!(st["mechanical"]["failCount"], json!(2), "st={st}");
    assert_eq!(st["mechanical"]["gradedRepeatCount"], json!(0), "bare must not grade: st={st}");
    let out = run(&st, json!({"type":"tool_result","now":1_003_000,"sessionID":"s1","tool":"shell",
        "input":{"command":"cmd-3"},"failed":true}), &config);
    assert_eq!(acts(&out).len(), 1, "fail>=3 escalates: {out}");
    assert_eq!(out["state"]["mechanical"]["gradedRepeatCount"], json!(0), "{out}");
}

#[test]
fn generic_kind_field_does_not_merge_bare_failures_into_graded() {
    // Re-review N1: generic "kind":"failed" (non-kind fields like commit
    // kind) must not re-create the synthetic-kind merge. Only real
    // errorKind/errorClass count; bare failures grade 0.
    let config = cfg("enforce");
    let mut st = routed_medium(&config);
    for now in [1_001_000u64, 1_002_000] {
        let out = run(&st, json!({"type":"tool_result","now":now,"sessionID":"s1","tool":"shell",
            "input":{"command":format!("cmd-{now}")},"failed":true,"kind":"failed"}), &config);
        assert_eq!(acts(&out).len(), 0, "out={out}");
        st = out["state"].clone();
    }
    assert_eq!(st["mechanical"]["failCount"], json!(2), "st={st}");
    assert_eq!(st["mechanical"]["gradedRepeatCount"], json!(0), "generic kind must not grade: st={st}");
}

#[test]
fn bumps_clear_when_ttl_cold_even_after_not_clean() {
    // Review §3 lockout: not-clean settle keeps bumps, but a prompt
    // past the TTL window (switched_at older than ttl) clears them
    // so a later unrelated task can escalate again.
    let config = cfg("enforce");
    let mut st = routed_medium(&config);
    st["bumps"] = json!(1);
    st["lastTurnClean"] = json!(false);
    // switchedAt stamped at 1_000_100 by routing; prompt after the
    // 300s TTL must clear bumps.
    let out = run(&st, prompt(1_400_000, mr("prov", "medium-0", Some("low")), "unrelated", jev_medium()), &config);
    assert_eq!(out["state"]["bumps"], json!(0), "TTL-cold prompt must clear bumps: {out}");
    // Warm (inside TTL) not-clean prompt keeps bumps (existing rule).
    let mut st2 = routed_medium(&config);
    st2["bumps"] = json!(1);
    st2["lastTurnClean"] = json!(false);
    let out2 = run(&st2, prompt(1_005_000, mr("prov", "medium-0", Some("low")), "again", jev_medium()), &config);
    assert_eq!(out2["state"]["bumps"], json!(1), "warm not-clean keeps bumps: {out2}");
}

#[test]
fn bumps_survive_prompt_after_not_clean_settle_and_reset_after_clean() {
    // A bumped turn that did NOT close clean must not reset bumps at
    // the next prompt (cap keeps one-step-per-turn); a clean settle
    // (incl. the server's clean:true) resets it.
    let config = cfg("enforce");
    // routed_medium -> bump via 3 identical tools -> confirm (COMPLEX).
    let mut st = routed_medium(&config);
    let tool = |now: u64| {
        json!({"type":"tool_result","now":now,"sessionID":"s1","tool":"shell.read",
               "callSignature":"sig-1","failed":false})
    };
    st = run(&st, tool(1_001_000), &config)["state"].clone();
    st = run(&st, tool(1_002_000), &config)["state"].clone();
    let out = run(&st, tool(1_003_000), &config);
    st = run(&out["state"].clone(), selected(1_003_100, mr("prov", "complex-0", None), "ours"), &config)["state"].clone();
    assert_eq!(st["bumps"], json!(1), "st={st}");
    // Not-clean close.
    let out = run(&st, json!({"type":"turn_settled","now":1_004_000,"sessionID":"s1","outcome":"failed"}), &config);
    st = out["state"].clone();
    assert_eq!(st["bumps"], json!(1), "not-clean settle must not reset bumps: {out}");
    assert_eq!(st["lastTurnClean"], json!(false), "{out}");
    // Next prompt: bumps still 1 (no fresh bump this turn).
    let out = run(&st, prompt(1_005_000, mr("prov", "complex-0", None), "again", jev_medium()), &config);
    assert_eq!(out["state"]["bumps"], json!(1), "prompt after not-clean must not reset: {out}");
    // Clean close resets.
    let out = run(&out["state"].clone(), json!({"type":"execution_succeeded","now":1_006_000,"sessionID":"s1","clean":true}), &config);
    assert_eq!(out["state"]["bumps"], json!(0), "clean:true settle resets bumps: {out}");
    assert_eq!(out["state"]["lastTurnClean"], json!(true), "{out}");
}

#[test]
fn bumps_reset_on_clean_ok_settle_without_clean_flag() {
    let config = cfg("enforce");
    let mut st = routed_medium(&config);
    st["bumps"] = json!(1);
    let out = run(&st, json!({"type":"execution_succeeded","now":1_010_000,"sessionID":"s1"}), &config);
    assert_eq!(out["state"]["bumps"], json!(0), "ok settle resets: {out}");
    assert_eq!(out["state"]["lastTurnClean"], json!(true), "{out}");
    // And a following prompt keeps the reset.
    let st = out["state"].clone();
    let out = run(&st, prompt(1_011_000, mr("prov", "medium-0", Some("low")), "again", jev_medium()), &config);
    assert_eq!(out["state"]["bumps"], json!(0), "{out}");
}

#[test]
fn model_error_cools_down_and_recovers_to_next_rung() {
    let config = cfg("enforce");
    let st = routed_medium(&config);
    let err = json!({"type":"model_error","now":1_001_000,"sessionID":"s1",
                     "ref":mr("prov","medium-0",Some("low")),"kind":"failed"});
    let out = run(&st, err, &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "switch");
    assert_eq!(out["actions"][0]["ref"]["variant"], "high"); // next rung, low cooled
    assert!(!out["state"]["cooldowns"].as_object().unwrap().is_empty(), "out={out}");
    let st = out["state"].clone();
    let out = run(&st, selected(1_001_100, mr("prov", "medium-0", Some("high")), "ours"), &config);
    assert_eq!(out["actions"][0]["row"]["via"], "failed", "out={out}");
    assert_eq!(out["state"]["lastRef"]["variant"], "high");
}

#[test]
fn prompt_after_settle_reroutes_and_cooldown_expires() {
    let config = cfg("enforce");
    let mut st = routed_medium(&config);
    let err = json!({"type":"model_error","now":1_001_000,"sessionID":"s1",
                     "ref":mr("prov","medium-0",Some("low")),"kind":"failed"});
    let out = run(&st, err, &config);
    st = run(&out["state"].clone(), selected(1_001_100, mr("prov", "medium-0", Some("high")), "ours"), &config)["state"].clone();
    // Turn settles: NO switch back to Auto; session stays on high.
    let out = run(&st, json!({"type":"turn_settled","now":1_002_000,"sessionID":"s1","outcome":"succeeded"}), &config);
    assert_eq!(acts(&out).len(), 0, "settled must not switch: {out}");
    st = out["state"].clone();
    // Long after cooldown (240s) and TTL (300s): expired cooldown pruned,
    // cold pin above desired de-escalates to SIMPLE.
    let simple = jev(json!({"simple":0.8,"medium":0.1,"complex":0.05,"reasoning":0.05}));
    let out = run(&st, prompt(1_500_000, mr("prov", "medium-0", Some("high")), "again", simple), &config);
    assert_eq!(out["actions"][0]["ref"]["model"], "simple-0", "out={out}");
    assert!(out["state"]["cooldowns"].as_object().unwrap().is_empty(), "expired pruned: {out}");
}

#[test]
fn user_model_selected_turns_auto_off_and_cancels_pending() {
    let config = cfg("enforce");
    let out = run(&json!({}), prompt(1_000_000, auto(), "work", jev_medium()), &config);
    let st = out["state"].clone();
    let out = run(&st, selected(1_000_050, mr("other", "manual-0", None), "user"), &config);
    assert_eq!(acts(&out).len(), 0, "out={out}");
    assert!(out["state"]["pendingSwitch"].is_null(), "out={out}");
    assert_eq!(out["state"]["onAuto"], json!(false));
    assert!(out["state"]["lastRef"].is_null(), "failed/cancelled switch not pinned: {out}");
}

#[test]
fn turn_settled_emits_no_switch_and_closes_counters() {
    let config = cfg("enforce");
    let st = routed_medium(&config);
    let out = run(&st, json!({"type":"turn_settled","now":1_010_000,"sessionID":"s1","outcome":"interrupted"}), &config);
    assert_eq!(acts(&out).len(), 0, "no restore-to-Auto: {out}");
    assert!(out["state"]["pendingRef"].is_null(), "turn closed: {out}");
    assert_eq!(out["state"]["onAuto"], json!(true), "Auto stays armed: {out}");
    assert_eq!(out["state"]["lastRef"]["model"], "medium-0", "session stays on it: {out}");
    assert_eq!(out["state"]["mechanical"]["failCount"], json!(0));
}

#[test]
fn turn_settled_failure_records_health_row() {
    let config = cfg("enforce");
    let st = routed_medium(&config);
    let out = run(&st, json!({"type":"turn_settled","now":1_010_000,"sessionID":"s1","outcome":"failed"}), &config);
    // TurnFailed record first, then the recover walk switch (next rung).
    assert_eq!(acts(&out).len(), 2, "out={out}");
    assert_eq!(out["actions"][0]["type"], "record");
    assert_eq!(out["actions"][0]["row"]["via"], "turn_settled");
    assert_eq!(out["actions"][0]["row"]["cause"], "TurnFailed");
    assert_eq!(out["actions"][1]["type"], "switch", "out={out}");
    assert_eq!(out["actions"][1]["ref"]["variant"], "high", "out={out}");
    assert!(out["state"]["pendingRef"].is_null(), "out={out}");
}

#[test]
fn rehydrate_never_redecides() {
    let config = cfg("enforce");
    let st = routed_medium(&config);
    let out = run(&st, json!({"type":"rehydrate","now":1_020_000,"sessionID":"s1","current":mr("prov","medium-0",Some("low"))}), &config);
    assert_eq!(acts(&out).len(), 0, "wake-up with no new ask must not act: {out}");
    assert_eq!(out["state"]["onAuto"], json!(true));
    assert_eq!(out["state"]["lastRef"]["model"], "medium-0");
}

#[test]
fn failed_switch_is_not_recorded_and_falls_back() {
    let config = cfg("enforce");
    let out = run(&json!({}), prompt(1_000_000, auto(), "work", jev_medium()), &config);
    let st = out["state"].clone();
    let err = json!({"type":"model_error","now":1_000_050,"sessionID":"s1",
                     "ref":mr("prov","medium-0",Some("low")),"kind":"switch_failed"});
    let out = run(&st, err, &config);
    assert!(acts(&out).iter().all(|a| a["type"] != "record"), "out={out}");
    assert_eq!(out["actions"][0]["ref"]["variant"], "high", "out={out}");
    assert!(out["state"]["lastRef"].is_null(), "out={out}");
}

#[test]
fn prompt_with_everything_cooled_down_emits_no_switch() {
    let config = cfg("enforce");
    let mut cooldowns = serde_json::Map::new();
    for r in [
        mr("prov", "simple-0", Some("low")), mr("prov", "simple-0", Some("high")),
        mr("prov", "medium-0", Some("low")), mr("prov", "medium-0", Some("high")),
        mr("prov2", "medium-pricey", None), mr("prov", "complex-0", None),
        mr("prov", "reasoning-0", Some("high")),
    ] {
        cooldowns.insert(r.to_string(), json!(2_000_000));
    }
    let st = json!({"cooldowns": cooldowns});
    let out = run(&st, prompt(1_000_000, auto(), "work", jev_medium()), &config);
    assert_eq!(acts(&out).len(), 0, "nothing available: {out}");
    assert!(out["state"]["pendingSwitch"].is_null(), "out={out}");
}

#[test]
fn prompt_without_jev_uses_keyword_heuristic() {
    let config = cfg("enforce");
    let out = run(&json!({}), prompt(1_000_000, auto(), "please summarize this text", Value::Null), &config);
    assert_eq!(out["actions"][0]["ref"]["model"], "simple-0", "out={out}");
}

#[test]
fn prompt_keyword_override_beats_jev_probs() {
    let config = cfg("enforce");
    let simple = jev(json!({"simple":0.9,"medium":0.05,"complex":0.03,"reasoning":0.02}));
    let out = run(&json!({}), prompt(1_000_000, auto(), "escalate to reasoning please", simple), &config);
    assert_eq!(out["actions"][0]["ref"]["model"], "reasoning-0", "out={out}");
}

// --- Live 2.6.6 shapes (isolated server, shapes.log) ---

#[test]
fn parse_config_tolerates_utf8_bom() {
    let out = parse_config("\u{FEFF}{\"mode\":\"shadow\"}".to_string()).expect("bom config");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["mode"], "shadow", "v={v}");
    // step() also tolerates a BOM-prefixed config string.
    let config = format!("\u{FEFF}{}", cfg("enforce"));
    let out = run(&json!({}), prompt(1_000_000, auto(), "work", jev_medium()), &config);
    assert_eq!(out["actions"][0]["type"], "switch", "out={out}");
}

#[test]
fn live_prompt_shape_reads_nested_prompt_text() {
    let config = cfg("enforce");
    // Raw 2.6.6 prompt-hook shape (TS enriches type/now/current/jev).
    let ev = json!({"type":"prompt","now":1_000_000,"sessionID":"s1","messageID":"m1",
        "prompt":{"text":"escalate to reasoning please","files":null,"agents":[],"skills":[]},
        "metadata":null,"delivery":"prompt","current":auto(),
        "jev":jev(json!({"simple":0.9,"medium":0.05,"complex":0.03,"reasoning":0.02}))});
    let out = run(&json!({}), ev, &config);
    assert_eq!(out["actions"][0]["ref"]["model"], "reasoning-0", "out={out}");
    assert_eq!(out["state"]["pendingSwitch"]["row"]["messageID"], "m1", "out={out}");
    // Nested text also feeds the no-JEV heuristic.
    let ev = json!({"type":"prompt","now":1_000_000,"sessionID":"s1",
        "prompt":{"text":"please summarize this"},"current":auto(),"jev":null});
    let out = run(&json!({}), ev, &config);
    assert_eq!(out["actions"][0]["ref"]["model"], "simple-0", "out={out}");
}

#[test]
fn live_tool_after_failure_uses_exit_code_not_is_error() {
    let config = cfg("enforce");
    let mut st = routed_medium(&config);
    // Completed built-in shell call that failed: status completed, exitCode 3.
    let tool = |now: u64, exit: i64| {
        json!({"type":"tool_result","now":now,"sessionID":"s1","messageID":"m9","tool":"shell",
               "agent":"lead","id":"call-1","input":{"command":"exit 3"},
               "status":"completed",
               "result":{"output":{"exitCode":exit,"truncated":false,"wallTimeSeconds":0.1,"output":"x"},
                         "content":[{"type":"text","text":"x"}],
                         "metadata":{"status":"completed","truncated":false,"exit":exit}}})
    };
    let out = run(&st, tool(1_001_000, 3), &config);
    st = out["state"].clone();
    assert_eq!(st["mechanical"]["failCount"], json!(1), "exitCode 3 counts: {out}");
    let out = run(&st, tool(1_002_000, 3), &config);
    st = out["state"].clone();
    // Third identical failing call escalates one tier.
    let out = run(&st, tool(1_003_000, 3), &config);
    assert_eq!(out["actions"][0]["ref"]["model"], "complex-0", "out={out}");
    // metadata.status=error with exit 0 also counts as failure.
    let mut st2 = routed_medium(&config);
    let ev = json!({"type":"tool_result","now":1_001_000,"sessionID":"s1","tool":"shell",
        "input":{"command":"false"},"status":"completed",
        "result":{"output":{"exitCode":0},"metadata":{"status":"error","exit":0}}});
    let out = run(&st2, ev, &config);
    st2 = out["state"].clone();
    assert_eq!(st2["mechanical"]["failCount"], json!(1), "metadata.status error counts: {out}");
    // Clean completed call (exit 0, metadata completed) is not a failure.
    let ev = json!({"type":"tool_result","now":1_002_000,"sessionID":"s1","tool":"shell",
        "input":{"command":"true"},"status":"completed",
        "result":{"output":{"exitCode":0},"metadata":{"status":"completed","exit":0}}});
    let out = run(&st2, ev, &config);
    assert_eq!(out["state"]["mechanical"]["failCount"], json!(1), "clean call ignored: {out}");
}

#[test]
fn live_model_selected_envelope_default_variant_matches_no_variant() {
    let config = cfg("enforce");
    // Route to COMPLEX (complex-0 has no variant in config).
    let complex = jev(json!({"simple":0.05,"medium":0.05,"complex":0.8,"reasoning":0.1}));
    let out = run(&json!({}), prompt(1_000_000, auto(), "hard work", complex), &config);
    assert_eq!(out["actions"][0]["ref"]["model"], "complex-0", "out={out}");
    let st = out["state"].clone();
    // Raw envelope: data.model has {id,providerID} (no variant), previous has "default".
    let ev = json!({"id":"e1","created":1_000_100,"type":"session.model.selected",
        "data":{"sessionID":"s1",
                "model":{"id":"complex-0","providerID":"prov"},
                "previous":{"id":"Auto","providerID":"autorouter","variant":"default"}}});
    let out = run(&st, ev, &config);
    assert_eq!(out["actions"][0]["type"], "record", "confirmed: {out}");
    assert_eq!(out["state"]["lastRef"]["model"], "complex-0");
    assert_eq!(out["state"]["switchedAt"], json!(1_000_100));
}

#[test]
fn live_model_selected_default_variant_does_not_match_named_variant() {
    let config = cfg("enforce");
    // Pending ref is medium-0/low; a selection reporting variant "default"
    // is NOT ours (default == absent only), so it reads as a manual pick.
    let out = run(&json!({}), prompt(1_000_000, auto(), "work", jev_medium()), &config);
    let st = out["state"].clone();
    let ev = json!({"id":"e2","created":1_000_050,"type":"session.model.selected",
        "data":{"sessionID":"s1",
                "model":{"id":"medium-0","providerID":"prov","variant":"default"},
                "previous":{"id":"Auto","providerID":"autorouter","variant":"default"}}});
    let out = run(&st, ev, &config);
    assert_eq!(acts(&out).len(), 0, "out={out}");
    assert_eq!(out["state"]["onAuto"], json!(false), "out={out}");
    assert!(out["state"]["pendingSwitch"].is_null(), "out={out}");
}

#[test]
fn live_execution_envelopes_settle_and_wake_without_switching() {
    let config = cfg("enforce");
    let st = routed_medium(&config);
    // execution.started is a wake-up: never re-decides, never switches.
    let ev = json!({"id":"e3","created":1_005_000,"type":"session.execution.started",
        "data":{"sessionID":"s1"}});
    let out = run(&st, ev, &config);
    assert_eq!(acts(&out).len(), 0, "out={out}");
    assert_eq!(out["state"]["pendingRef"]["model"], "medium-0", "turn still open: {out}");
    // execution.succeeded settles the turn with no switch (no restore-to-Auto).
    let ev = json!({"id":"e4","created":1_006_000,"type":"session.execution.succeeded",
        "data":{"sessionID":"s1"}});
    let out = run(&st, ev, &config);
    assert_eq!(acts(&out).len(), 0, "out={out}");
    assert!(out["state"]["pendingRef"].is_null(), "settled: {out}");
    assert_eq!(out["state"]["lastRef"]["model"], "medium-0");
    // execution.failed records the TurnFailed health row.
    let st = routed_medium(&config);
    let ev = json!({"id":"e5","created":1_006_000,"type":"session.execution.failed",
        "data":{"sessionID":"s1"}});
    let out = run(&st, ev, &config);
    assert_eq!(out["actions"][0]["type"], "record", "out={out}");
    assert_eq!(out["actions"][0]["row"]["cause"], "TurnFailed", "out={out}");
}

#[test]
fn parse_config_unknown_mode_is_shadow_and_enforce_must_be_explicit() {
    let out = parse_config(r#"{"mode":"bogus"}"#.to_string()).expect("parse_config");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["mode"], "shadow", "v={v}");
    let out = parse_config(r#"{"mode":"enforce"}"#.to_string()).expect("parse_config");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["mode"], "enforce", "v={v}");
}

#[test]
fn model_error_default_variant_cools_no_variant_member_to_next_rung() {
    // Host reports the session model with variant "default" for a
    // no-variant tier member; that failure must cool m0 (not miss it).
    let config = parse_config(
        json!({
            "mode": "enforce",
            "tiers": {
                "SIMPLE": ["prov/s0"],
                "MEDIUM": ["prov/m0#default", "prov/m1"],
                "COMPLEX": ["prov/c0"]
            },
            "ttlTable": {"defaultMs": 300000}
        })
        .to_string(),
    )
    .expect("parse_config");
    let v: Value = serde_json::from_str(&config).unwrap();
    assert_eq!(
        v["tiers"]["MEDIUM"][0],
        json!({"provider": "prov", "model": "m0"}),
        "config={v}"
    );
    let out = run(&json!({}), prompt(1_000_000, auto(), "work", jev_medium()), &config);
    assert_eq!(out["actions"][0]["type"], "switch", "out={out}");
    assert_eq!(out["actions"][0]["ref"]["model"], "m0", "out={out}");
    assert!(out["actions"][0]["ref"]["variant"].is_null(), "out={out}");
    let st = out["state"].clone();
    // Confirm as the host reports it: variant "default".
    let out = run(
        &st,
        selected(1_000_100, mr("prov", "m0", Some("default")), "ours"),
        &config,
    );
    assert_eq!(out["actions"][0]["type"], "record", "out={out}");
    let st = out["state"].clone();
    let err = json!({"type":"model_error","now":1_001_000,"sessionID":"s1",
                     "ref":mr("prov","m0",Some("default")),"kind":"failed"});
    let out = run(&st, err, &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "switch", "out={out}");
    assert_eq!(out["actions"][0]["ref"]["model"], "m1", "next rung: out={out}");
    let cooldowns = out["state"]["cooldowns"].as_object().unwrap();
    assert_eq!(cooldowns.len(), 1, "out={out}");
    let key = cooldowns.keys().next().unwrap();
    assert!(key.contains(r#""model":"m0""#), "key={key}");
    assert!(!key.contains("default"), "key must be canonical: {key}");
    // Confirm m1, then the next prompt must not return to cooled m0.
    let st = out["state"].clone();
    let out = run(
        &st,
        selected(1_001_100, mr("prov", "m1", Some("default")), "ours"),
        &config,
    );
    assert_eq!(out["actions"][0]["type"], "record", "out={out}");
    let st = out["state"].clone();
    let out = run(
        &st,
        prompt(1_002_000, mr("prov", "m1", Some("default")), "more", jev_medium()),
        &config,
    );
    assert_eq!(out["actions"][0]["type"], "record", "out={out}");
    assert_eq!(out["actions"][0]["row"]["model"]["model"], "m1", "out={out}");
    let keys: Vec<&String> = out["state"]["cooldowns"].as_object().unwrap().keys().collect();
    assert!(
        keys.iter().any(|k| k.contains(r#""model":"m0""#) && !k.contains("default")),
        "m0 still banned: out={out}"
    );
}

#[test]
fn shadow_prompt_records_but_mutates_no_routing_state() {
    let enforce = cfg("enforce");
    let mut st = routed_medium(&enforce);
    st["bumps"] = json!(1);
    st["mechanical"] = json!({"repeatCount": 2, "failCount": 1, "editFailLoop": false, "gradedRepeatCount": 0});
    st["callCounts"] = json!({"sig": 3});
    st["editFails"] = json!(1);
    st["lastNoul"] = json!(0.7);
    st["lastContextTokens"] = json!(12345);
    st["pendingSwitch"] = json!({"kind": "route", "ref": mr("prov", "complex-0", None),
                                  "tier": "COMPLEX", "row": null});
    let before = st.clone();
    let config = cfg("shadow");
    let out = run(&st, prompt(1_100_000, auto(), "do the work", jev_medium()), &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "record", "out={out}");
    assert_eq!(out["actions"][0]["row"]["shadow"], json!(true), "out={out}");
    for field in [
        "pendingRef", "pendingSwitch", "lastRef", "switchedAt", "tier", "bumps",
        "mechanical", "callCounts", "editFails", "lastNoul", "lastContextTokens",
        "onAuto", "cooldowns",
    ] {
        assert_eq!(out["state"][field], before[field], "field {field} mutated: out={out}");
    }
}

#[test]
fn shadow_model_error_inserts_no_cooldown_and_clears_nothing() {
    let enforce = cfg("enforce");
    let mut st = routed_medium(&enforce);
    st["pendingSwitch"] = json!({"kind": "route", "ref": mr("prov", "medium-0", Some("low")),
                                  "tier": "MEDIUM", "row": null});
    let before = st.clone();
    let config = cfg("shadow");
    let err = json!({"type":"model_error","now":1_001_000,"sessionID":"s1",
                     "ref":mr("prov","medium-0",Some("low")),"kind":"failed"});
    let out = run(&st, err, &config);
    assert_eq!(acts(&out).len(), 0, "out={out}");
    assert_eq!(out["state"]["cooldowns"], before["cooldowns"], "out={out}");
    assert_eq!(out["state"]["pendingSwitch"], before["pendingSwitch"], "out={out}");
    assert_eq!(out["state"]["pendingRef"], before["pendingRef"], "out={out}");
    assert_eq!(out["state"]["lastRef"], before["lastRef"], "out={out}");
}

#[test]
fn bogus_model_execution_failed_cools_and_recovers_to_next_rung() {
    let config = cfg("enforce");
    // Prompt (JEV SIMPLE) -> switch to simple-0/low -> confirm.
    let simple = jev(json!({"simple":0.8,"medium":0.1,"complex":0.05,"reasoning":0.05}));
    let out = run(&json!({}), prompt(1_000_000, auto(), "hi", simple.clone()), &config);
    assert_eq!(out["actions"][0]["type"], "switch", "out={out}");
    assert_eq!(out["actions"][0]["ref"]["model"], "simple-0", "out={out}");
    assert_eq!(out["actions"][0]["ref"]["variant"], "low", "out={out}");
    let st = run(&out["state"].clone(), selected(1_000_100, mr("prov", "simple-0", Some("low")), "ours"), &config)["state"].clone();
    assert_eq!(st["pendingRef"]["variant"], "low", "st={st}");
    // Live execution.failed envelope: TurnFailed record, then recover switch.
    let ev = json!({"id":"e9","created":1_001_000,"type":"session.execution.failed",
        "data":{"sessionID":"s1"}});
    let out = run(&st, ev, &config);
    assert_eq!(acts(&out).len(), 2, "record+recover switch: out={out}");
    assert_eq!(out["actions"][0]["type"], "record", "out={out}");
    assert_eq!(out["actions"][0]["row"]["cause"], "TurnFailed", "out={out}");
    assert_eq!(out["actions"][1]["type"], "switch", "out={out}");
    assert_eq!(out["actions"][1]["ref"]["model"], "simple-0", "out={out}");
    assert_eq!(out["actions"][1]["ref"]["variant"], "high", "next rung: out={out}");
    assert_eq!(out["state"]["pendingSwitch"]["kind"], "recover", "out={out}");
    assert!(out["state"]["pendingRef"].is_null(), "out={out}");
    let cooldowns = out["state"]["cooldowns"].as_object().unwrap();
    assert!(
        cooldowns.keys().any(|k| k.contains(r#""model":"simple-0""#) && k.contains(r#""variant":"low""#)),
        "failed ref cooled: out={out}"
    );
    // Confirm the recover switch, then the next prompt must not re-pick low.
    let st = run(&out["state"].clone(), selected(1_001_100, mr("prov", "simple-0", Some("high")), "ours"), &config)["state"].clone();
    let out = run(&st, prompt(1_002_000, mr("prov", "simple-0", Some("high")), "again", simple), &config);
    assert_eq!(out["actions"][0]["row"]["model"]["variant"], "high", "must not re-pick cooled low: out={out}");
}

#[test]
fn execution_succeeded_and_interrupted_do_not_cool_or_switch() {
    let config = cfg("enforce");
    for ty in ["execution_succeeded", "execution_interrupted"] {
        let st = routed_medium(&config);
        let out = run(&st, json!({"type":ty,"now":1_010_000,"sessionID":"s1"}), &config);
        assert_eq!(acts(&out).len(), 0, "{ty}: out={out}");
        assert!(out["state"]["cooldowns"].as_object().unwrap().is_empty(), "{ty}: out={out}");
    }
    // Flat turn_settled interrupted likewise.
    let st = routed_medium(&config);
    let out = run(&st, json!({"type":"turn_settled","now":1_010_000,"sessionID":"s1","outcome":"interrupted"}), &config);
    assert_eq!(acts(&out).len(), 0, "out={out}");
    assert!(out["state"]["cooldowns"].as_object().unwrap().is_empty(), "out={out}");
}

#[test]
fn shadow_execution_failed_no_switch_no_cooldown() {
    let enforce = cfg("enforce");
    let st = routed_medium(&enforce);
    let config = cfg("shadow");
    let out = run(&st, json!({"type":"execution_failed","now":1_010_000,"sessionID":"s1"}), &config);
    assert!(acts(&out).iter().all(|a| a["type"] != "switch"), "shadow never switches: out={out}");
    // Today's shadow behavior kept: the TurnFailed record row stays.
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["row"]["cause"], "TurnFailed", "out={out}");
    assert!(out["state"]["cooldowns"].as_object().unwrap().is_empty(), "no cooldown: out={out}");
    assert!(out["state"]["pendingSwitch"].is_null(), "out={out}");
}

#[test]
fn execution_failed_without_pending_ref_no_switch_no_cooldown() {
    let config = cfg("enforce");
    let out = run(&json!({}), json!({"type":"execution_failed","now":1_010_000,"sessionID":"s1"}), &config);
    assert_eq!(acts(&out).len(), 0, "out={out}");
    assert!(out["state"]["cooldowns"].as_object().unwrap().is_empty(), "out={out}");
    assert!(out["state"]["pendingSwitch"].is_null(), "out={out}");
}

// ---------- named routers + tier rules (0.5.0) ----------

fn cfg_with(extra: &Value) -> String {
    let mut v: Value = serde_json::from_str(&raw_config("enforce")).unwrap();
    for (k, val) in extra.as_object().unwrap() {
        v[k] = val.clone();
    }
    parse_config(v.to_string()).expect("parse_config")
}

fn prompt_switch_ref(out: &Value) -> Value {
    assert_eq!(acts(out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "switch", "out={out}");
    out["actions"][0]["ref"].clone()
}

fn ref3(v: &Value) -> Value {
    json!({"provider": v["provider"], "model": v["model"], "variant": v["variant"]})
}

fn confirm_row(state: &Value, config: &str, r: &Value) -> Value {
    let out = run(state, selected(1_000_100, r.clone(), "ours"), config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "record", "out={out}");
    out["actions"][0]["row"].clone()
}

#[test]
fn parse_config_defaults_name_rule_and_empty_routers() {
    let out = parse_config("{}".to_string()).expect("parse_config");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["name"], json!("Auto Router"), "v={v}");
    assert_eq!(v["rule"], json!("choice"), "v={v}");
    assert_eq!(v["complexFloor"], json!(0.4), "v={v}");
    assert_eq!(v["cumThreshold"], json!(0.8), "v={v}");
    assert_eq!(v["routers"], json!({}), "v={v}");
}

#[test]
fn parse_config_named_router_inherits_and_overrides() {
    let config = cfg_with(&json!({
        "name": "My Auto",
        "rule": "cumulative",
        "cumThreshold": 0.7,
        "routers": {
            "Deep Work": {
                "mode": "shadow",
                "complexFloor": 0.9,
                "tiers": {"COMPLEX": [{"provider":"dprov","model":"deep-0"}]}
            }
        }
    }));
    let v: Value = serde_json::from_str(&config).unwrap();
    assert_eq!(v["name"], json!("My Auto"), "v={v}");
    assert_eq!(v["rule"], json!("cumulative"), "v={v}");
    assert_eq!(v["complexFloor"], json!(0.4), "v={v}");
    let deep = &v["routers"]["Deep Work"];
    assert_eq!(deep["id"], json!("deep-work"), "v={v}");
    assert_eq!(deep["name"], json!("Deep Work"), "v={v}");
    assert_eq!(deep["mode"], json!("shadow"), "v={v}");
    assert_eq!(deep["rule"], json!("cumulative"), "v={v}"); // inherited
    assert_eq!(deep["complexFloor"], json!(0.9), "v={v}");
    assert_eq!(deep["cumThreshold"], json!(0.7), "v={v}"); // inherited
    assert_eq!(deep["tiers"]["COMPLEX"][0]["model"], json!("deep-0"), "v={v}");
    assert_eq!(deep["tiers"]["SIMPLE"][0]["model"], json!("simple-0"), "v={v}"); // inherited ladder
}

#[test]
fn choice_rule_floor_demotes_complex_to_medium() {
    let config = cfg_with(&json!({"rule": "choice", "complexFloor": 0.4}));
    let j = json!({"tierProbs": {"simple":0.15,"medium":0.5,"complex":0.3,"reasoning":0.05},
                   "tierChoice": "COMPLEX", "struggleNoul": 0.0});
    let out = run(&json!({}), prompt(1_000_000, auto(), "do the work", j), &config);
    let r = prompt_switch_ref(&out);
    assert_eq!(ref3(&r), ref3(&mr("prov", "medium-0", Some("low"))), "out={out}");
    let row = confirm_row(&out["state"], &config, &r);
    assert_eq!(row["tier"], json!("MEDIUM"), "row={row}");
    assert_eq!(row["router"], json!("auto"), "row={row}");
}

#[test]
fn choice_verbatim_wins_over_probability_argmax() {
    let config = cfg_with(&json!({"rule": "choice"}));
    let j = json!({"tierProbs": {"simple":0.05,"medium":0.05,"complex":0.85,"reasoning":0.05},
                   "tierChoice": "SIMPLE", "struggleNoul": 0.0});
    let out = run(&json!({}), prompt(1_000_000, auto(), "do the work", j), &config);
    assert_eq!(ref3(&prompt_switch_ref(&out)), ref3(&mr("prov", "simple-0", Some("low"))), "out={out}");
}

#[test]
fn choice_floor_fail_open_when_complex_prob_missing() {
    let config = cfg_with(&json!({"rule": "choice", "complexFloor": 0.4}));
    let j = json!({"tierProbs": {"simple":0.1,"medium":0.2,"reasoning":0.1},
                   "tierChoice": "COMPLEX", "struggleNoul": 0.0});
    let out = run(&json!({}), prompt(1_000_000, auto(), "do the work", j), &config);
    assert_eq!(ref3(&prompt_switch_ref(&out)), ref3(&mr("prov", "complex-0", None)), "out={out}");
}

#[test]
fn choice_floor_passes_with_reasoning_support() {
    let config = cfg_with(&json!({"rule": "choice", "complexFloor": 0.4}));
    let j = json!({"tierProbs": {"simple":0.05,"medium":0.2,"complex":0.3,"reasoning":0.45},
                   "tierChoice": "COMPLEX", "struggleNoul": 0.0});
    let out = run(&json!({}), prompt(1_000_000, auto(), "do the work", j), &config);
    assert_eq!(ref3(&prompt_switch_ref(&out)), ref3(&mr("prov", "complex-0", None)), "out={out}");
}

#[test]
fn synthesized_probs_do_not_apply_complex_floor() {
    // tierProbsFromServer=false: the floor must be skipped even though the
    // (synthetic) probabilities sit below it.
    let config = cfg_with(&json!({"rule": "choice", "complexFloor": 0.4}));
    let j = json!({"tierProbs": {"simple":0.0,"medium":0.9,"complex":0.1,"reasoning":0.0},
                   "tierChoice": "COMPLEX", "tierProbsFromServer": false, "struggleNoul": 0.0});
    let out = run(&json!({}), prompt(1_000_000, auto(), "do the work", j), &config);
    assert_eq!(ref3(&prompt_switch_ref(&out)), ref3(&mr("prov", "complex-0", None)), "out={out}");
}

#[test]
fn heuristic_one_hot_does_not_apply_complex_floor() {
    // No JEV at all: Rust synthesizes one-hot(COMPLEX) from the heuristic;
    // the choice-rule floor must not demote it.
    let config = cfg_with(&json!({"rule": "choice", "complexFloor": 0.4}));
    let ev = json!({"type":"prompt","now":1_000_000,"sessionID":"s1",
                    "text":"implement the function and fix the bug",
                    "contextTokens":100000,"current":auto()});
    let out = run(&json!({}), ev, &config);
    assert_eq!(ref3(&prompt_switch_ref(&out)), ref3(&mr("prov", "complex-0", None)), "out={out}");
}

#[test]
fn enforce_cold_prompt_picks_judged_tier_not_pin() {
    // Cold session (no pin yet): enforce returns a switch, shadow a record.
    // A follow-up prompt in enforce must use the NEW judge verdict (COMPLEX),
    // not the stale pin, and must not demote a cold pin below desired.
    let config = cfg("enforce");
    // First prompt: judge says MEDIUM -> pending switch to medium.
    let out1 = run(&json!({}), prompt(1_000_000, auto(), "do the work", jev_medium()), &config);
    assert_eq!(out1["actions"][0]["type"], "switch", "out1={out1}");
    assert_eq!(ref3(&prompt_switch_ref(&out1)), ref3(&mr("prov", "medium-0", Some("low"))), "out1={out1}");
    // Confirm MEDIUM pin.
    let out2 = run(&out1["state"], selected(1_000_100, mr("prov", "medium-0", Some("low")), "ours"), &config);
    assert_eq!(out2["actions"][0]["type"], "record", "out2={out2}");
    // Second prompt (cold: past TTL): judge now says COMPLEX. Enforce must
    // switch to COMPLEX, not hold the MEDIUM pin.
    let j_complex = jev(json!({"simple":0.05,"medium":0.1,"complex":0.8,"reasoning":0.05}));
    let cur_medium = mr("prov", "medium-0", Some("low"));
    let out3 = run(&out2["state"], prompt(1_600_000, cur_medium, "diagnose the intermittent failure", j_complex), &config);
    assert_eq!(ref3(&prompt_switch_ref(&out3)), ref3(&mr("prov", "complex-0", None)), "out3={out3}");
    // Warm pin below desired also moves up (no ttl guard needed).
    let j_reason = jev(json!({"simple":0.05,"medium":0.05,"complex":0.1,"reasoning":0.8}));
    let out4 = run(&out2["state"], prompt(1_000_200, mr("prov", "medium-0", Some("low")), "design the architecture", j_reason), &config);
    assert_eq!(ref3(&prompt_switch_ref(&out4)), ref3(&mr("prov", "reasoning-0", Some("high"))), "out4={out4}");
    // Shadow parity: same COMPLEX verdict records COMPLEX.
    let cfg_shadow = cfg("shadow");
    let out5 = run(&json!({}), prompt(1_000_000, auto(), "diagnose the intermittent failure", jev(json!({"simple":0.05,"medium":0.1,"complex":0.8,"reasoning":0.05}))), &cfg_shadow);
    assert_eq!(out5["actions"][0]["row"]["tier"], "COMPLEX", "out5={out5}");
}

#[test]
fn cumulative_rule_picks_lowest_crossing_tier_ignoring_choice() {
    let config = cfg_with(&json!({"rule": "cumulative", "cumThreshold": 0.8}));
    let j = json!({"tierProbs": {"simple":0.5,"medium":0.3,"complex":0.2,"reasoning":0.0},
                   "tierChoice": "COMPLEX", "struggleNoul": 0.0});
    let out = run(&json!({}), prompt(1_000_000, auto(), "do the work", j), &config);
    assert_eq!(ref3(&prompt_switch_ref(&out)), ref3(&mr("prov", "medium-0", Some("low"))), "out={out}");
}

#[test]
fn argmax_rule_ignores_choice_and_floor() {
    let config = cfg_with(&json!({"rule": "argmax"}));
    let j = json!({"tierProbs": {"simple":0.1,"medium":0.2,"complex":0.6,"reasoning":0.1},
                   "tierChoice": "SIMPLE", "struggleNoul": 0.0});
    let out = run(&json!({}), prompt(1_000_000, auto(), "do the work", j), &config);
    assert_eq!(ref3(&prompt_switch_ref(&out)), ref3(&mr("prov", "complex-0", None)), "out={out}");
}

#[test]
fn named_router_uses_own_tiers_mode_and_row_label() {
    let config = cfg_with(&json!({
        "routers": {
            "deep": {"mode": "shadow", "tiers": {
                "SIMPLE": [{"provider":"dprov","model":"d-simple"}],
                "MEDIUM": [{"provider":"dprov","model":"d-medium"}],
                "COMPLEX": [{"provider":"dprov","model":"d-complex"}],
                "REASONING": [{"provider":"dprov","model":"d-reason"}]
            }},
            "fast": {"tiers": {
                "SIMPLE": [{"provider":"fprov","model":"f-simple"}],
                "MEDIUM": [{"provider":"fprov","model":"f-medium"}],
                "COMPLEX": [{"provider":"fprov","model":"f-complex"}],
                "REASONING": [{"provider":"fprov","model":"f-reason"}]
            }}
        }
    }));
    // Shadow named router: record only, with its own tier ladder + label.
    let out = run(&json!({}), prompt(1_000_000, mr("autorouter", "deep", None), "do the work", jev_medium()), &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "record", "out={out}");
    let row = &out["actions"][0]["row"];
    assert_eq!(row["router"], json!("deep"), "row={row}");
    assert_eq!(row["shadow"], json!(true), "row={row}");
    assert_eq!(row["model"], mr("dprov", "d-medium", None), "row={row}");
    assert_eq!(out["state"]["router"], json!("deep"), "out={out}");

    // Enforce named router routes on its own ladder.
    let out = run(&json!({}), prompt(1_000_000, mr("autorouter", "fast", None), "do the work",
        jev(json!({"simple":0.9,"medium":0.05,"complex":0.03,"reasoning":0.02}))), &config);
    let r = prompt_switch_ref(&out);
    assert_eq!(r, mr("fprov", "f-simple", None), "out={out}");
    let row = confirm_row(&out["state"], &config, &r);
    assert_eq!(row["router"], json!("fast"), "row={row}");
    assert_eq!(row["shadow"], json!(false), "row={row}");
}

#[test]
fn router_label_persists_for_followup_prompt_on_picked_model() {
    let config = cfg_with(&json!({
        "routers": {"fast": {"tiers": {
            "SIMPLE": [{"provider":"fprov","model":"f-simple"}],
            "MEDIUM": [{"provider":"fprov","model":"f-medium"}],
            "COMPLEX": [{"provider":"fprov","model":"f-complex"}],
            "REASONING": [{"provider":"fprov","model":"f-reason"}]
        }}}
    }));
    let out = run(&json!({}), prompt(1_000_000, mr("autorouter", "fast", None), "do the work",
        jev(json!({"simple":0.9,"medium":0.05,"complex":0.03,"reasoning":0.02}))), &config);
    let r = prompt_switch_ref(&out);
    let confirmed = run(&out["state"], selected(1_000_100, r.clone(), "ours"), &config);
    // Follow-up: session sits on the picked real model, no router field -
    // the persisted state label must keep the row on the "fast" router.
    let ev = prompt(1_000_200, r, "more work please",
        jev(json!({"simple":0.9,"medium":0.05,"complex":0.03,"reasoning":0.02})));
    let out = run(&confirmed["state"], ev, &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["row"]["router"], json!("fast"), "out={out}");
}

#[test]
fn live_metadata_updated_envelope_is_a_noop() {
    let config = cfg("enforce");
    let st = routed_medium(&config);
    let ev = json!({"id":"e6","created":1_007_000,"type":"session.metadata.updated",
        "data":{"sessionID":"s1","metadata":{"autorouter":{"gen":1}}}});
    let out = run(&st, ev, &config);
    assert_eq!(acts(&out).len(), 0, "out={out}");
    assert_eq!(out["state"]["gen"], st["gen"], "state untouched: {out}");
    assert_eq!(out["state"]["pendingRef"]["model"], "medium-0", "out={out}");
}

// --- Task 3: shareGroups parse/emit (plan 2026-12-22, spec §4) ---

fn sg_parse(v: Value) -> Value {
    let out = parse_config(v.to_string()).expect("parse_config");
    serde_json::from_str(&out).expect("normalized json")
}

#[test]
fn share_groups_parses_and_aligns_to_tier() {
    let v = sg_parse(json!({
        "tiers": {"MEDIUM": ["opencode-go-a2/muse-ember-1.1#max", "opencode-go/muse-ember-1.1#max"]},
        "shareGroups": {"MEDIUM": [["opencode-go-a2/muse-ember-1.1#max", "opencode-go/muse-ember-1.1#max"]]}
    }));
    assert_eq!(
        v["shareGroups"],
        json!({"MEDIUM": [["opencode-go-a2/muse-ember-1.1#max", "opencode-go/muse-ember-1.1#max"]]})
    );
}

#[test]
fn share_groups_tier_key_is_case_insensitive() {
    let v = sg_parse(json!({
        "tiers": {"MEDIUM": ["prov/a", "prov/b"]},
        "shareGroups": {"medium": [["prov/a", "prov/b"]]}
    }));
    assert_eq!(v["shareGroups"], json!({"MEDIUM": [["prov/a", "prov/b"]]}));
}

#[test]
fn share_groups_absent_member_dropped_and_small_group_dissolves() {
    let v = sg_parse(json!({
        "tiers": {"MEDIUM": ["prov/a", "prov/b", "prov/c"]},
        "shareGroups": {"MEDIUM": [["prov/a", "prov/absent", "prov/b"], ["prov/c", "prov/absent2"]]}
    }));
    assert_eq!(v["shareGroups"], json!({"MEDIUM": [["prov/a", "prov/b"]]}));
}

#[test]
fn share_groups_dedupes_members_first_group_wins_first_row_only() {
    // Duplicate member ref keeps first; row claimed by two groups -> first wins.
    let v = sg_parse(json!({
        "tiers": {"MEDIUM": ["prov/a", "prov/b", "prov/c"]},
        "shareGroups": {"MEDIUM": [["prov/a", "prov/a", "prov/b"], ["prov/b", "prov/c"]]}
    }));
    assert_eq!(v["shareGroups"], json!({"MEDIUM": [["prov/a", "prov/b"]]}));
    // Duplicate rows with same ref: only first row is a member (one "prov/a").
    let v = sg_parse(json!({
        "tiers": {"MEDIUM": ["prov/a", "prov/a", "prov/b"]},
        "shareGroups": {"MEDIUM": [["prov/a", "prov/b"]]}
    }));
    assert_eq!(v["shareGroups"], json!({"MEDIUM": [["prov/a", "prov/b"]]}));
}

#[test]
fn share_groups_wrong_types_dropped_never_fatal() {
    let tiers = json!({"MEDIUM": ["prov/a", "prov/b"]});
    for sg in [
        json!("nope"),
        json!({"MEDIUM": "nope"}),
        json!({"MEDIUM": ["prov/a"]}),
        json!({"MEDIUM": [[42, "prov/a"], ["prov/b"]]}),
        json!({"UNKNOWN": [["prov/a", "prov/b"]]}),
    ] {
        let v = sg_parse(json!({"mode": "enforce", "tiers": tiers.clone(), "shareGroups": sg}));
        assert_eq!(v["shareGroups"], json!({}), "sg dropped: {v}");
        assert_eq!(v["mode"], json!("enforce"), "other fields intact: {v}");
        assert_eq!(v["tiers"]["MEDIUM"].as_array().unwrap().len(), 2, "v={v}");
    }
}

#[test]
fn share_groups_named_router_inherits_with_tiers() {
    let v = sg_parse(json!({
        "tiers": {"MEDIUM": ["prov/a", "prov/b"]},
        "shareGroups": {"MEDIUM": [["prov/a", "prov/b"]]},
        "routers": {
            "blank": {},
            "reset": {"tiers": {"MEDIUM": ["prov/a", "prov/b"]}},
            "own": {
                "tiers": {"MEDIUM": ["prov/x", "prov/y"]},
                "shareGroups": {"MEDIUM": [["prov/x", "prov/y"]]}
            }
        }
    }));
    // Blank tiers inherit default tiers AND groups.
    assert_eq!(v["routers"]["blank"]["shareGroups"], json!({"MEDIUM": [["prov/a", "prov/b"]]}));
    assert_eq!(v["routers"]["blank"]["tiers"]["MEDIUM"].as_array().unwrap().len(), 2);
    // Declaring tiers without shareGroups resets groups to empty.
    assert_eq!(v["routers"]["reset"]["shareGroups"], json!({}));
    // Declaring both keeps own groups, validated against own final tiers.
    assert_eq!(v["routers"]["own"]["shareGroups"], json!({"MEDIUM": [["prov/x", "prov/y"]]}));
}

#[test]
fn share_groups_round_trip_preserves_key_exactly() {
    let x = json!({
        "tiers": {"MEDIUM": ["opencode-go-a2/muse-ember-1.1#max", "opencode-go/muse-ember-1.1#max"]},
        "shareGroups": {"MEDIUM": [["opencode-go-a2/muse-ember-1.1#max", "opencode-go/muse-ember-1.1#max"]]},
        "routers": {"own": {
            "tiers": {"MEDIUM": ["prov/x", "prov/y"]},
            "shareGroups": {"MEDIUM": [["prov/x", "prov/y"]]}
        }}
    });
    let v1 = sg_parse(x);
    let v2 = sg_parse(v1.clone());
    assert_eq!(v1, v2, "normalize(parse(x)) stable");
    assert_eq!(
        v1["shareGroups"],
        json!({"MEDIUM": [["opencode-go-a2/muse-ember-1.1#max", "opencode-go/muse-ember-1.1#max"]]})
    );
}

#[test]
fn share_groups_absent_key_loads_empty_everywhere() {
    let v = sg_parse(json!({"tiers": {"MEDIUM": ["prov/a"]}}));
    assert_eq!(v["shareGroups"], json!({}));
    let v = sg_parse(json!({}));
    assert_eq!(v["shareGroups"], json!({}));
}

// --- Task 5: last_used_at, build_input share fill, weighted re-pick (plan spec §8-§10) ---

fn share_cfg(mode: &str, outside_first: bool) -> String {
    let group_rows = vec![
        json!({"provider":"pa","model":"m0","variant":"low","costPer1k":1.0}),
        json!({"provider":"pb","model":"m0","variant":"max","costPer1k":1.0}),
    ];
    let outside = json!({"provider":"pc","model":"outside","costPer1k":1.0});
    let medium = if outside_first {
        let mut v = vec![outside];
        v.extend(group_rows);
        Value::Array(v)
    } else {
        let mut v = group_rows;
        v.push(outside);
        Value::Array(v)
    };
    let raw = json!({
        "version": "1",
        "mode": mode,
        "cooldownMs": 600000,
        "tiers": {
            "SIMPLE": [{"provider":"ps","model":"s0","costPer1k":0.5}],
            "MEDIUM": medium,
            "COMPLEX": [{"provider":"px","model":"c0","costPer1k":4.0}],
            "REASONING": [{"provider":"pr","model":"r0","variant":"high","costPer1k":8.0}]
        },
        "struggleThreshold": 0.35,
        "escalationCap": 1,
        "ttlTable": {"defaultMs": 300000}
    })
    .to_string();
    parse_config(raw).expect("parse_config")
}

fn with_share(mut ev: Value, weights: Value) -> Value {
    let o = ev.as_object_mut().expect("event object");
    o.insert(
        "shareTierGroups".into(),
        json!([[], [["pa/m0#low", "pb/m0#max"]], [], []]),
    );
    o.insert("shareWeights".into(), weights);
    o.insert("shareFreeRefs".into(), json!([]));
    o.insert("shareCounters".into(), json!({"1.0": 0}));
    o.insert("shareServed".into(), json!({}));
    ev
}

fn share_state(provider: &str, last_used_at: Option<u64>) -> Value {
    let variant = if provider == "pa" { "low" } else { "max" };
    json!({
        "onAuto": true,
        "lastRef": mr(provider, "m0", Some(variant)),
        "pendingRef": mr(provider, "m0", Some(variant)),
        "tier": "MEDIUM",
        "switchedAt": 1_000_000,
        "lastUsedAt": last_used_at,
        "gen": 1
    })
}

#[test]
fn task5_a_last_used_at_updates_on_prompt_tool_settled_only_with_current_ref() {
    let config = cfg("enforce");
    let st = routed_medium(&config);
    assert_eq!(st["lastUsedAt"], Value::Null, "st={st}");
    // Prompt with a real current ref sets it.
    let out = run(
        &st,
        prompt(1_100_000, mr("prov", "medium-0", Some("low")), "more", jev_medium()),
        &config,
    );
    assert_eq!(out["state"]["lastUsedAt"], json!(1_100_000), "out={out}");
    // Tool event (pendingRef is the current model) sets it.
    let st = out["state"].clone();
    let out = run(
        &st,
        json!({"type":"tool_result","now":1_200_000,"sessionID":"s1","tool":"shell.read","callSignature":"s","failed":false}),
        &config,
    );
    assert_eq!(out["state"]["lastUsedAt"], json!(1_200_000), "out={out}");
    // Settled event (pendingRef still current there) sets it.
    let st = out["state"].clone();
    let out = run(
        &st,
        json!({"type":"turn_settled","now":1_300_000,"sessionID":"s1","outcome":"succeeded"}),
        &config,
    );
    assert_eq!(out["state"]["lastUsedAt"], json!(1_300_000), "out={out}");
    assert!(out["state"]["pendingRef"].is_null(), "out={out}");
    // Settled again with no current ref: unchanged.
    let st = out["state"].clone();
    let out = run(
        &st,
        json!({"type":"turn_settled","now":1_400_000,"sessionID":"s1","outcome":"succeeded"}),
        &config,
    );
    assert_eq!(out["state"]["lastUsedAt"], json!(1_300_000), "out={out}");
    // Tool event with no current ref (pendingRef gone): unchanged.
    let st = out["state"].clone();
    let out = run(
        &st,
        json!({"type":"tool_result","now":1_500_000,"sessionID":"s1","tool":"shell.read","callSignature":"s","failed":false}),
        &config,
    );
    assert_eq!(out["state"]["lastUsedAt"], json!(1_300_000), "out={out}");
    // Prompt whose current is the Auto picker (no real current ref): unchanged.
    let st = out["state"].clone();
    let out = run(&st, prompt(1_600_000, auto(), "again", jev_medium()), &config);
    assert_eq!(out["state"]["lastUsedAt"], json!(1_300_000), "out={out}");
}

#[test]
fn task5_b_warm_grouped_pin_sticks_despite_higher_sibling_weight() {
    let config = share_cfg("enforce", false);
    let now = 10_000_000u64;
    // Exactly at the cache TTL boundary (default 300_000 ms): still warm.
    let st = share_state("pa", Some(now - 300_000));
    let ev = with_share(
        prompt(now, mr("pa", "m0", Some("low")), "work", jev_medium()),
        json!({"pa": 0.2, "pb": 0.8}),
    );
    let out = run(&st, ev, &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "record", "out={out}");
    assert_eq!(out["actions"][0]["row"]["cache_action"], "stay", "out={out}");
    assert_eq!(out["actions"][0]["row"]["model"]["provider"], "pa", "out={out}");
    assert_eq!(out["state"]["lastUsedAt"], json!(now), "out={out}");
}

#[test]
fn task5_c_cold_grouped_pin_weighted_pick_moves_it() {
    let config = share_cfg("enforce", false);
    let now = 10_000_000u64;
    // One ms past the TTL boundary: cold, pin withheld, weighted pick (pb 0.8) wins.
    let st = share_state("pa", Some(now - 300_001));
    let ev = with_share(
        prompt(now, mr("pa", "m0", Some("low")), "work", jev_medium()),
        json!({"pa": 0.2, "pb": 0.8}),
    );
    let out = run(&st, ev, &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "switch", "out={out}");
    assert_eq!(out["actions"][0]["ref"]["provider"], "pb", "out={out}");
    assert_eq!(out["actions"][0]["ref"]["variant"], "max", "out={out}");
    assert_eq!(out["state"]["lastUsedAt"], json!(now), "out={out}");
}

#[test]
fn task5_d_warm_exhausted_grouped_pin_not_returned() {
    // Eligibility before affinity (spec §9.1): decide() treats the
    // weight-0 grouped pin as unavailable, so even a warm pin is not returned.
    let config = share_cfg("enforce", false);
    let now = 10_000_000u64;
    let st = share_state("pa", Some(now - 1_000));
    let ev = with_share(
        prompt(now, mr("pa", "m0", Some("low")), "work", jev_medium()),
        json!({"pa": 0.0, "pb": 0.8}),
    );
    let out = run(&st, ev, &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "switch", "out={out}");
    assert_eq!(out["actions"][0]["ref"]["provider"], "pb", "out={out}");
    // Exhaustion is pick-time only: never written to State.cooldowns (§10).
    assert_eq!(out["state"]["cooldowns"], json!({}), "out={out}");
}

#[test]
fn task5_e_recovery_repicks_weighted_in_group_before_outside() {
    let config = share_cfg("enforce", true); // MEDIUM: [pc/outside, pa, pb]
    let now = 10_000_000u64;
    let st = share_state("pa", Some(now - 1_000));
    let weights = || json!({"pa": 0.2, "pb": 0.8});
    // pa (weighted pick) fails: recovery re-picks weighted among remaining
    // group members (pb), not the first-available outside row (pc).
    let err = with_share(
        json!({"type":"model_error","now":now,"sessionID":"s1","ref":mr("pa","m0",Some("low")),"kind":"failed"}),
        weights(),
    );
    let out = run(&st, err, &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "switch", "out={out}");
    assert_eq!(out["actions"][0]["ref"]["provider"], "pb", "out={out}");
    assert!(!out["state"]["cooldowns"].as_object().unwrap().is_empty(), "out={out}");
    // Confirm pb, then pb fails too: pa still error-cooled, no group member
    // remains eligible, so recovery leaves the group (pc/outside).
    let st = out["state"].clone();
    let out = run(&st, selected(now + 100, mr("pb", "m0", Some("max")), "ours"), &config);
    assert_eq!(out["actions"][0]["type"], "record", "out={out}");
    let st = out["state"].clone();
    let err2 = with_share(
        json!({"type":"model_error","now":now + 1_000,"sessionID":"s1","ref":mr("pb","m0",Some("max")),"kind":"failed"}),
        weights(),
    );
    let out = run(&st, err2, &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "switch", "out={out}");
    assert_eq!(out["actions"][0]["ref"]["provider"], "pc", "out={out}");
    assert_eq!(out["actions"][0]["ref"]["model"], "outside", "out={out}");
}

#[test]
fn task5_f_shadow_preview_equal_weights_and_consumes_no_counter() {
    // Spec §11: shadow ignores the allowance snapshot; every provider in
    // the share groups previews at equal weight 1.0 (so the snapshot's
    // pa=0.0/pb=0.8 is disregarded and the tie goes to the earliest, pa).
    let config = share_cfg("shadow", false);
    let now = 10_000_000u64;
    let weights = || json!({"pa": 0.0, "pb": 0.8});
    let ev = with_share(prompt(now, auto(), "work", jev_medium()), weights());
    let out = run(&json!({}), ev, &config);
    assert_eq!(acts(&out).len(), 1, "out={out}");
    assert_eq!(out["actions"][0]["type"], "record", "out={out}");
    assert_eq!(out["actions"][0]["row"]["shadow"], json!(true), "out={out}");
    assert_eq!(out["actions"][0]["row"]["model"]["provider"], "pa", "out={out}");
    assert!(out["state"]["lastRef"].is_null(), "out={out}");
    assert!(out["state"]["pendingSwitch"].is_null(), "out={out}");
    // Same caller-fed counters again: preview does not consume them in Rust,
    // so the next preview with the same counters is identical.
    let st = out["state"].clone();
    let ev2 = with_share(prompt(now + 1_000, auto(), "again", jev_medium()), weights());
    let out2 = run(&st, ev2, &config);
    assert_eq!(acts(&out2).len(), 1, "out2={out2}");
    assert_eq!(out2["actions"][0]["type"], "record", "out2={out2}");
    assert_eq!(out2["actions"][0]["row"]["model"]["provider"], "pa", "out2={out2}");
    assert!(out2["state"]["lastRef"].is_null(), "out2={out2}");
}

#[test]
fn task5_g_old_state_without_last_used_at_still_loads() {
    let config = cfg("enforce");
    let mut st = routed_medium(&config);
    st.as_object_mut().unwrap().remove("lastUsedAt");
    let out = run(&st, prompt(1_100_000, auto(), "again", jev_medium()), &config);
    assert_eq!(out["state"]["lastUsedAt"], Value::Null, "out={out}");
    assert_eq!(out["state"]["lastRef"]["model"], json!("medium-0"), "out={out}");
}

// --- Usage-weighted move (weighting3): a warm pin that is not the ladder
// head moves at the next PROMPT turn when its plan is <10% fresh and a
// healthy rung sits in the same tier. Tool-loop events never move.

/// MEDIUM ladder: claude-bridge head, opencode-go-a1 second (different
/// models, same tier). Others mirror the stock helper.
fn uw_cfg() -> String {
    parse_config(
        json!({
            "version": "1",
            "mode": "enforce",
            "tiers": {
                "SIMPLE": [{"provider":"opencode-go-a1","model":"m0","costPer1k":0.5}],
                "MEDIUM": [{"provider":"claude-bridge","model":"claude-sonnet-4-5","costPer1k":1.0},
                           {"provider":"opencode-go-a1","model":"m1","costPer1k":1.0},
                           {"provider":"claude-bridge","model":"claude-haiku","costPer1k":1.0}],
                "COMPLEX": [{"provider":"prov","model":"complex-0","costPer1k":4.0}],
                "REASONING": [{"provider":"prov","model":"reasoning-0","variant":"high","costPer1k":8.0}]
            },
            "struggleThreshold": 0.35,
            "escalationCap": 1,
            "ttlTable": {"defaultMs": 300000}
        })
        .to_string(),
    )
    .expect("uw config")
}

/// Route, land on `ref_` (confirm), then run a prompt on the same clock
/// with the given per-plan fresh headroom. Returns the step output.
fn routed_then_prompt(config: &str, ref_: Value, usage: Value, now: u64) -> Value {
    let first = {
        let mut ev = prompt(now, auto(), "do the work", jev_medium());
        ev.as_object_mut().unwrap().insert("usageWeights".into(), usage.clone());
        run(&json!({}), ev, config)
    };
    assert_eq!(acts(&first).len(), 1, "first pick: {first}");
    assert_eq!(acts(&first)[0]["type"], "switch", "first pick: {first}");
    let st = first["state"].clone();
    // Confirm with the ref the client actually selected (the pending pick),
    // while the seed ref_ pins the conversation on the non-head rung.
    let picked = first["actions"][0]["ref"].clone();
    let out = run(&st, selected(now + 100, picked, "ours"), config);
    assert_eq!(out["actions"][0]["type"], "record", "land: {out}");
    let mut s = out["state"].clone();
    let obj = s.as_object_mut().unwrap();
    obj.insert("lastRef".into(), ref_.clone());
    obj.insert("pendingRef".into(), ref_);
    obj.insert("switchedAt".into(), json!(now + 100));
    obj.insert("lastUsedAt".into(), json!(now + 100));
    let mut ev2 = prompt(now + 1_000, auto(), "next turn", jev_medium());
    ev2.as_object_mut().unwrap().insert("usageWeights".into(), usage);
    run(&s, ev2, config)
}

#[test]
fn usage_low_warm_pin_not_head_moves_at_prompt_turn() {
    let config = uw_cfg();
    // Pin sits on rung 2 (opencode-go-a1/m1), which is nearly empty while
    // the head rung (claude-bridge) is healthy. Must move at the prompt.
    let out = routed_then_prompt(
        &config,
        mr("opencode-go-a1", "m1", None),
        json!({ "claude-bridge": 0.80, "opencode-go-a1": 0.05, "prov": 0.90 }),
        1_000_000,
    );
    assert!(acts(&out).len() >= 1, "moved pin must switch: {out}");
    assert_eq!(acts(&out)[0]["type"], "switch", "out={out}");
    assert_eq!(acts(&out)[0]["ref"]["provider"], json!("claude-bridge"), "out={out}");
    assert_eq!(acts(&out)[0]["ref"]["model"], json!("claude-sonnet-4-5"), "out={out}");
    // The decision row stays inside the decided MEDIUM tier and names
    // the usage-weights cause.
    let row = &out["state"]["pendingSwitch"]["row"];
    assert_eq!(row["model"]["provider"], json!("claude-bridge"), "out={out}");
    assert_eq!(row["cache_action"], json!("switch"), "out={out}");
    assert_eq!(row["cause"], json!("UsageWeights"), "out={out}");
}

#[test]
fn usage_healthy_warm_pin_not_head_stays() {
    let config = uw_cfg();
    // Same non-head pin, but every plan healthy: the warm pin stays.
    let out = routed_then_prompt(
        &config,
        mr("opencode-go-a1", "m1", None),
        json!({ "claude-bridge": 0.80, "opencode-go-a1": 0.60, "prov": 0.90 }),
        1_000_000,
    );
    assert_eq!(acts(&out).len(), 1, "stay records: {out}");
    // The row is the stay record; the action is a switch-to-current
    // because the prompt's client ref is Auto. Judge the row.
    let row = &out["state"]["pendingSwitch"]["row"];
    assert_eq!(row["cache_action"], json!("stay"), "out={out}");
    assert_eq!(row["model"]["provider"], json!("opencode-go-a1"), "out={out}");
}

#[test]
fn usage_no_fresh_data_warm_pin_stays() {
    let config = uw_cfg();
    // No usageWeights at all (stale/unknown): unchanged.
    let out = routed_then_prompt(
        &config,
        mr("opencode-go-a1", "m1", None),
        json!({}),
        1_000_000,
    );
    assert_eq!(acts(&out).len(), 1, "out={out}");
    let row = &out["state"]["pendingSwitch"]["row"];
    assert_eq!(row["cache_action"], json!("stay"), "out={out}");
    assert_eq!(row["cause"], json!("JeV"), "unknown usage changed nothing: {out}");
}

#[test]
fn usage_low_warm_pin_never_moves_mid_tool_loop() {
    let config = uw_cfg();
    // Land on the low rung, then a tool-failure event carrying fresh
    // usageWeights (<10% pin plan, healthy sibling) plus struggle signals:
    // the tool loop must not move for usage (struggle escalation aside,
    // which is kept below threshold here: failCount 1, noul 0).
    let out = routed_then_prompt(
        &config,
        mr("opencode-go-a1", "m1", None),
        json!({ "claude-bridge": 0.80, "opencode-go-a1": 0.60, "prov": 0.90 }),
        1_000_000,
    );
    let st = out["state"].clone();
    let tool = json!({"type":"tool_result","now":1_002_000,"sessionID":"s1","messageID":"m9",
        "tool":"shell","agent":"lead","id":"call-1","input":{"command":"exit 3"},
        "status":"completed",
        "result":{"output":{"exitCode":3,"truncated":false,"wallTimeSeconds":0.1,"output":"x"},
                  "content":[{"type":"text","text":"x"}],
                  "metadata":{"status":"completed","truncated":false,"exit":3}},
        "usageWeights": { "claude-bridge": 0.80, "opencode-go-a1": 0.05, "prov": 0.90 }});
    let out = run(&st, tool, &config);
    assert_eq!(acts(&out).len(), 0, "usage alone never moves mid tool-loop: {out}");
}
