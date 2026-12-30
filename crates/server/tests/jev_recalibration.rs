//! Jev recalibration backend: capture -> label -> propose -> approve/revert.
//! Offline/unit + HTTP API tests. No network, no live judge calls.

use duskrouter_server::calibration::{default_params,
    compute_proposal, label_episode, load_gold_rows, replay_tier, CalibrationInput, Caps,
    Episode, GoldRow, Label, Params,
};
use duskrouter_server::config_store;
use duskrouter_server::jev::{JevParams, TierVerdict};
use duskrouter_server::pipeline::{build_decision_row, SettlementInput};
use serde_json::{json, Value};
use std::path::PathBuf;

fn verdict(choice: &str, probs: [f64; 4]) -> TierVerdict {
    TierVerdict {
        tier: Some(duskrouter_server::jev::Tier::from_label(choice).unwrap()),
        choice: Some(choice.to_string()),
        probs: Some(probs),
        noul: 0.2,
        from_server: true,
        source: duskrouter_server::jev::JevSource::Server,
        latency_ms: 5,
        error: None,
    }
}

fn capture(v: &TierVerdict) -> duskrouter_server::calibration::Capture {
    duskrouter_server::calibration::capture_from_verdict(v, &JevParams::default())
}

// ---- capture: probs + wording hash + in-force params, no text ----

#[test]
fn capture_carries_probs_and_params_but_no_request_text() {
    let v = verdict("COMPLEX", [0.05, 0.1, 0.8, 0.05]);
    let c = capture(&v);
    assert_eq!(c.probs, Some([0.05, 0.1, 0.8, 0.05]));
    assert_eq!(c.choice.as_deref(), Some("COMPLEX"));
    assert_eq!(c.source, "Server");
    assert!(c.from_server);
    assert!((c.noul - 0.2).abs() < 1e-9);
    assert_eq!(c.params_sha.len(), 64);
    // serialised capture must never carry ask/state text keys
    let s = serde_json::to_string(&c).unwrap();
    for banned in ["\"ask\"", "\"state\"", "\"prompt\"", "\"messages\""] {
        assert!(!s.contains(banned), "capture leaked {banned}: {s}");
    }
}

#[test]
fn capture_respects_one_hot_and_missing_probs() {
    let mut v = verdict("MEDIUM", [0.0, 1.0, 0.0, 0.0]);
    v.from_server = false;
    let c = capture(&v);
    assert!(!c.from_server);
    v.probs = None;
    let c2 = capture(&v);
    assert_eq!(c2.probs, None);
    v.source = duskrouter_server::jev::JevSource::Heuristic;
    v.probs = Some([0.0, 1.0, 0.0, 0.0]);
    let c3 = capture(&v);
    assert_eq!(c3.source, "Heuristic");
}

// ---- settlement capture into attempts_json.jevProbs ----

#[test]
fn settlement_row_carries_jev_capture_without_text() {
    let v = verdict("COMPLEX", [0.05, 0.1, 0.8, 0.05]);
    let input = SettlementInput {
        now_ms: 1_700_000_000_000,
        request_id: "req-recal-1".to_string(),
        session_id: Some("ses_1".to_string()),
        router_key: "auto".to_string(),
        tier: Some("COMPLEX".to_string()),
        cause: Some("jev".to_string()),
        rule: Some("choice".to_string()),
        status: "ok".to_string(),
        jev_capture: Some(capture(&v)),
        ..SettlementInput::default()
    };
    let row = build_decision_row(&input, &duskrouter_server::pricing::PriceBook::default());
    let attempts: Value = serde_json::from_str(&row.attempts_json).unwrap();
    let jp = &attempts["jevProbs"];
    assert_eq!(jp["choice"], "COMPLEX");
    assert_eq!(jp["probs"]["complex"], 0.8);
    assert_eq!(jp["fromServer"], true);
    assert_eq!(jp["source"], "Server");
    assert!(jp["paramsSha"].as_str().unwrap().len() == 64);
    // in-force params snapshot (defaults until threaded per-router)
    assert_eq!(jp["params"]["complexFloor"], 0.4);
    assert_eq!(jp["params"]["rule"], "choice");
    // no request/response text anywhere in the row payload
    let all = format!("{}|{}", row.attempts_json, row.tier.clone().unwrap_or_default());
    for banned in ["\"ask\"", "\"prompt\"", "\"response\"", "\"messages\""] {
        assert!(!all.contains(banned), "row leaked {banned}: {all}");
    }
    // absent capture -> no jevProbs key at all (legacy rows unchanged)
    let plain = SettlementInput {
        request_id: "req-recal-2".to_string(),
        status: "ok".to_string(),
        ..SettlementInput::default()
    };
    let row2 = build_decision_row(&plain, &duskrouter_server::pricing::PriceBook::default());
    let a2: Value = serde_json::from_str(&row2.attempts_json).unwrap();
    assert!(a2.get("jevProbs").is_none());
}

// ---- replay parity with core rule_tier ----

#[test]
fn replay_matches_core_choice_floor_and_cumulative() {
    let p = Params { rule: "choice".into(), complex_floor: 0.40, cum_threshold: 0.8, struggle_threshold: 0.35, escalation_cap: 1 };
    // COMPLEX choice, floor mass below 0.40 -> demoted to MEDIUM (1)
    assert_eq!(replay_tier(&p, Some(2), Some([0.1, 0.3, 0.3, 0.05]), true), Some(1));
    // floor mass at/above 0.40 keeps COMPLEX
    assert_eq!(replay_tier(&p, Some(2), Some([0.1, 0.3, 0.5, 0.1]), true), Some(2));
    // one-hot never engages floor
    assert_eq!(replay_tier(&p, Some(2), Some([0.0, 0.0, 1.0, 0.0]), false), Some(2));
    // cumulative: lowest tier reaching 0.8
    let pc = Params { rule: "cumulative".into(), cum_threshold: 0.8, ..p.clone() };
    assert_eq!(replay_tier(&pc, Some(0), Some([0.5, 0.4, 0.05, 0.05]), true), Some(1));
    let pa = Params { rule: "argmax".into(), ..p };
    assert_eq!(replay_tier(&pa, None, Some([0.1, 0.2, 0.6, 0.1]), true), Some(2));
}

// ---- labelling ----

fn ep(over: serde_json::Value) -> Episode {
    let mut base = json!({
        "session_id": "s1", "turn_index": 1, "ts_ms": 1_700_000_000_000i64,
        "tier": "MEDIUM", "cause": "jev", "rule": "choice", "is_shadow": false,
        "escalated": 0, "assignment": null, "clean": 1, "basis": "objective",
        "struggle_evidence": false, "captured": {
            "probs": [0.1, 0.6, 0.25, 0.05], "choice": "MEDIUM",
            "source": "Server", "from_server": true, "noul": 0.2
        }
    });
    if let Value::Object(m) = over {
        for (k, v) in m { base[k] = v; }
    }
    serde_json::from_value(base).unwrap()
}

#[test]
fn label_rules_match_design_table() {
    // escalated + finally clean at higher tier => too low (strong)
    let e = ep(json!({"escalated": 1, "clean": 1}));
    assert_eq!(label_episode(&e), Some(Label::TooLowStrong));
    // objective failure + struggle evidence => too low (weak)
    let e = ep(json!({"clean": 0, "basis": "objective", "struggle_evidence": true}));
    assert_eq!(label_episode(&e), Some(Label::TooLowWeak));
    // clean, no escalation at T => sufficient at T
    let e = ep(json!({}));
    assert_eq!(label_episode(&e), Some(Label::Sufficient));
    // excluded rows
    assert_eq!(label_episode(&ep(json!({"basis": "unknown", "clean": null}))), None);
    assert_eq!(label_episode(&ep(json!({"cause": "heuristic"}))), None);
    assert_eq!(label_episode(&ep(json!({"is_shadow": true}))), None);
    assert_eq!(label_episode(&ep(json!({"assignment": "user-pin"}))), None);
    // review (judged labels circular; trial serves off-policy)
    assert_eq!(label_episode(&ep(json!({"basis": "judged"}))), None);
    assert_eq!(label_episode(&ep(json!({"assignment": "trial"}))), None);
    assert_eq!(label_episode(&ep(json!({"cause": "trial"}))), None);
    assert_eq!(label_episode(&ep(json!({"clean": 0, "tier": "COMPLEX", "struggle_evidence": true}))), None);
    // no captured server probs => not replayable
    let e = ep(json!({"captured": {"probs": null, "choice": "MEDIUM", "source": "Heuristic", "from_server": false, "noul": 0.0}}));
    assert_eq!(label_episode(&e), None);
}

// ---- proposal: gates + planted boundary + gold anchor ----

fn planted_episodes(n: usize) -> Vec<Episode> {
    // MEDIUM-gold asks the judge scores as COMPLEX with floor mass ~0.30:
    // at floor 0.40 they demote to MEDIUM (correct); episodes that needed
    // escalation cluster above. Current params are wrong on purpose:
    // choice COMPLEX with pc=0.55 passes the 0.40 floor (over-tier) while
    // struggle_threshold 0.09 would wrongly bump. A good fit lowers both.
    (0..n).map(|i| {
        let clean = if i % 5 == 0 { 0 } else { 1 };
        ep(json!({
            "session_id": format!("s{i}"), "turn_index": 1,
            "ts_ms": 1_700_000_000_000 + (i as i64) * 86_400_000,
            "clean": clean, "basis": "objective",
            "struggle_evidence": i % 5 == 0,
            "captured": {"probs": [0.05, 0.35, 0.55, 0.05], "choice": "COMPLEX",
                         "source": "Server", "from_server": true, "noul": 0.30}
        }))
    }).collect()
}

#[test]
fn collecting_below_30_and_no_proposal() {
    let inp = CalibrationInput {
        current: default_params(),
        episodes: planted_episodes(10),
        gold: duskrouter_server::calibration::gold_anchor_rows(),
        caps: Caps::default(),
        now_ms: 1_700_000_000_000 + 20 * 86_400_000,
    };
    let out = compute_proposal(&inp);
    assert_eq!(out.status, "collecting");
    assert!(out.proposal.is_none());
    assert!(out.evidence.get("labelled").is_some());
}

#[test]
fn planted_boundary_proposal_beats_current_and_never_auto_applies() {
    // The compiled-in anchor itself must be present (Critical 1); the
    // planted candidate is judged against synthetic gold it improves
    // (a floor raise demotes pc=0.55 COMPLEX choices to MEDIUM) while
    // strong-COMPLEX gold rows stay COMPLEX either way.
    assert_eq!(duskrouter_server::calibration::gold_anchor_rows().len(), 148);
    let mut gold: Vec<GoldRow> = (0..40).map(|_| GoldRow {
        probs: [0.05, 0.35, 0.55, 0.05], choice: Some(2), gold: 1,
    }).collect();
    gold.extend((0..40).map(|_| GoldRow {
        probs: [0.02, 0.08, 0.85, 0.05], choice: Some(2), gold: 2,
    }));
    let inp = CalibrationInput {
        current: default_params(),
        episodes: planted_episodes(90),
        gold,
        caps: Caps::default(),
        now_ms: 1_700_000_000_000 + 95 * 86_400_000,
    };
    let out = compute_proposal(&inp);
    assert_eq!(out.status, "proposal", "evidence: {}", out.evidence);
    let prop = out.proposal.clone().expect("proposal");
    // must move at least one knob from the fixed defaults
    assert!(prop != default_params(), "proposal identical to current: {prop:?}");
    assert!(prop.complex_floor >= 0.0 && prop.complex_floor <= 1.0);
    assert!(prop.cum_threshold >= 0.0 && prop.cum_threshold <= 1.0);
    assert!(prop.struggle_threshold >= 0.0 && prop.struggle_threshold <= 1.0);
    assert!(prop.escalation_cap >= 1);
    // evidence present, no prompt text
    let ev = &out.evidence["before"];
    assert!(ev["loss"].is_number());
    assert!(out.evidence["after"]["loss"].as_f64().unwrap() < ev["loss"].as_f64().unwrap());
    let s = serde_json::to_string(&out.evidence).unwrap();
    for banned in ["\"ask\"", "\"state\"", "\"prompt\""] {
        assert!(!s.contains(banned));
    }
}

#[test]
fn empty_gold_blocks_every_proposal() {
    let inp = CalibrationInput {
        current: default_params(),
        episodes: planted_episodes(90),
        gold: vec![],
        caps: Caps::default(),
        now_ms: 1_700_000_000_000 + 95 * 86_400_000,
    };
    let out = compute_proposal(&inp);
    assert_eq!(out.status, "blocked_gold", "evidence: {}", out.evidence);
    assert!(out.proposal.is_none());
}

#[test]
fn validate_rejects_zero_escalation_cap_and_partial_params() {
    let full = json!({"rule": "choice", "complexFloor": 0.5, "cumThreshold": 0.8,
        "struggleThreshold": 0.35, "escalationCap": 0});
    assert!(Params::validate(&full).is_err(), "cap 0 must be rejected");
    let partial = json!({"rule": "choice", "complexFloor": 0.5});
    assert!(Params::validate(&partial).is_err(), "partial params must not silently default");
    let ok = json!({"rule": "choice", "complexFloor": 0.5, "cumThreshold": 0.8,
        "struggleThreshold": 0.35, "escalationCap": 1});
    assert!(Params::validate(&ok).is_ok());
}

#[test]
fn params_from_doc_unknown_router_errors() {
    let doc = json!({"auto": {"tiers": {}, "routers": {"known": {}}}});
    assert!(duskrouter_server::calibration::params_from_doc(&doc, "auto").is_ok());
    assert!(duskrouter_server::calibration::params_from_doc(&doc, "").is_ok());
    assert!(duskrouter_server::calibration::params_from_doc(&doc, "known").is_ok());
    assert!(duskrouter_server::calibration::params_from_doc(&doc, "nope").is_err());
}

#[test]
fn capture_uses_pre_bump_verdict() {
    use duskrouter_server::pipeline::{analyze_request, apply_struggle_bump, PurposePatterns};
    let body = json!({
        "model": "Auto",
        "messages": [
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "fix the build"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"x\"}"}}]},
            {"role": "tool", "tool_call_id": "c1", "name": "shell", "content": "exited with code 1\nboom trace"},
            {"role": "user", "content": "try again please"}],
        "tools": [{"type": "function", "function": {"name": "shell", "parameters": {}}}]});
    let ana = analyze_request(&body, None, &PurposePatterns::default(), 2_000);
    assert!(!ana.evidence.trim().is_empty(), "failed-tool evidence fixture");
    let cfg = json!({"duskrouter": {}});
    let mut v = verdict("MEDIUM", [0.1, 0.6, 0.25, 0.05]);
    v.noul = 0.9;
    let pre = v.clone();
    let note = apply_struggle_bump(&mut v, &ana, &cfg, None);
    assert!(note.is_some() || v.tier == Some(duskrouter_server::jev::Tier::Complex),
        "fixture must actually bump (ana evidence non-empty: {})", !ana.evidence.trim().is_empty());
    assert_eq!(v.tier, Some(duskrouter_server::jev::Tier::Complex), "post-bump tier stays served");
    let c = capture(&pre);
    assert_eq!(c.choice.as_deref(), Some("MEDIUM"), "capture must carry pre-bump choice");
    assert_eq!(c.probs, Some([0.1, 0.6, 0.25, 0.05]), "capture must carry pre-bump probs");
}

#[test]
fn gold_worse_candidate_is_rejected() {
    // Gold rows where the current choice params are perfect; any move that
    // degrades gold exact-match must be rejected in favour of no proposal.
    let gold: Vec<GoldRow> = (0..40).map(|_| GoldRow {
        probs: [0.05, 0.85, 0.05, 0.05], choice: Some(1), gold: 1,
    }).collect();
    let inp = CalibrationInput {
        current: default_params(),
        episodes: planted_episodes(90),
        gold,
        caps: Caps::default(),
        now_ms: 1_700_000_000_000 + 95 * 86_400_000,
    };
    let out = compute_proposal(&inp);
    // either no proposal, or a proposal that does not degrade gold
    if let Some(p) = &out.proposal {
        let cur = duskrouter_server::calibration::gold_metrics(&default_params(), &inp.gold);
        let cand = duskrouter_server::calibration::gold_metrics(p, &inp.gold);
        assert!(cand.exact >= cur.exact, "gold degraded {cur:?} -> {cand:?}");
    } else {
        assert!(out.status == "collecting" || out.status == "no_proposal" || out.status == "blocked_gold");
    }
}

#[test]
fn gold_fixture_loads_and_baseline_scores() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let rows = load_gold_rows(&root.join("test-vectors/jev_s10/search148.json")).unwrap();
    assert_eq!(rows.len(), 148);
    let m = duskrouter_server::calibration::gold_metrics(&default_params(), &rows);
    assert!(m.exact > 0 && m.exact <= 148);
    assert!(m.complex_recall.is_some());
}

// ---- HTTP API: status / proposal / approve / revert ----

fn seed_decision(svc: &duskrouter_server::auth::AuthService, i: i64, clean: i64, struggle: bool) {
    let row = duskrouter_server::store::DecisionRow {
        ts_ms: 1_700_000_000_000 + i * 86_400_000,
        request_id: format!("recal-seed-{i}"),
        session_id: Some(format!("seed-s{i}")),
        router_key: "auto".to_string(),
        tier: Some("MEDIUM".to_string()),
        cause: Some("jev".to_string()),
        rule: Some("choice".to_string()),
        status: "ok".to_string(),
        turn_index: Some(1),
        escalated: Some(0),
        attempts_json: json!({"jevProbs": {
            "probs": [0.05, 0.35, 0.55, 0.05], "choice": "COMPLEX",
            "source": "Server", "fromServer": true, "noul": 0.30,
            "paramsSha": "x".repeat(64),
            "params": {"rule": "choice", "complexFloor": 0.4, "cumThreshold": 0.8, "struggleThreshold": 0.35, "escalationCap": 1}
        }}).to_string(),
        ..Default::default()
    };
    svc.store().record_decision(row).unwrap();
    let _ = svc.store().record_task_rollup(duskrouter_server::store::TaskRollupRow {
        session_id: format!("seed-s{i}"),
        turn_index: 1,
        tier: Some("COMPLEX".to_string()),
        router_key: Some("auto".to_string()),
        clean: Some(clean),
        basis: "objective".to_string(),
        closed_ms: 1_700_000_000_000 + i * 86_400_000,
        escalated: 0,
        tool_fail_count: if struggle { 3 } else { 0 },
        ..Default::default()
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recal_api_status_proposal_approve_revert() {
    let dir = tempfile::TempDir::new().unwrap();
    let state = duskrouter_server::AppState::new().with_data_dir(dir.path().to_path_buf());
    let svc = state.auth_service().unwrap().clone();
    let token = std::fs::read_to_string(dir.path().join("setup-token")).unwrap();
    let master = svc.bootstrap(token.trim(), "admin", "test-password-123").unwrap();
    for i in 0..40 {
        seed_decision(&svc, i, if i % 5 == 0 { 0 } else { 1 }, i % 5 == 0);
    }
    svc.store().flush().unwrap();
    state.set_config_value(json!({
        "duskrouter": {"connections": {}},
        "auto": {"mode": "enforce", "tiers": {
            "SIMPLE": [{"provider": "p", "model": "s"}],
            "MEDIUM": [{"provider": "p", "model": "m"}],
            "COMPLEX": [{"provider": "p", "model": "c"}],
            "REASONING": [{"provider": "p", "model": "r"}]
        }}
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = duskrouter_server::build_router(state.clone());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
    });
    let cli = reqwest::Client::builder().no_proxy().timeout(std::time::Duration::from_secs(10)).build().unwrap();
    let base = format!("http://{addr}");

    // unauthenticated -> 401
    let r = cli.get(format!("{base}/api/jev/recal/status")).send().await.unwrap();
    assert_eq!(r.status(), 401);

    // status
    let r = cli.get(format!("{base}/api/jev/recal/status")).bearer_auth(&master).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let st: Value = r.json().await.unwrap();
    assert!(st["labelled"].as_u64().unwrap_or(0) >= 30, "status: {st}");
    assert!(st["current"].is_object());
    assert!(st["wordingSha"].as_str().unwrap().len() == 64);

    // proposal (read)
    let r = cli.get(format!("{base}/api/jev/recal/proposal?router=auto")).bearer_auth(&master).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let prop: Value = r.json().await.unwrap();
    assert!(prop["status"].as_str().is_some(), "proposal: {prop}");
    assert!(prop["current"].is_object());

    // approve with a fresh proposal params object -> applies to router config
    let cur = st["current"].clone();
    let proposed = json!({
        "rule": "choice",
        "complexFloor": 0.55,
        "cumThreshold": 0.75,
        "struggleThreshold": 0.30,
        "escalationCap": 1
    });
    let r = cli.post(format!("{base}/api/jev/recal/approve"))
        .bearer_auth(&master)
        .json(&json!({"router": "auto", "params": proposed, "current": cur}))
        .send().await.unwrap();
    assert_eq!(r.status(), 200, "approve: {}", r.text().await.unwrap_or_default());
    let doc = state.config_value();
    let auto = doc.pointer("/auto").unwrap();
    assert_eq!(auto["complexFloor"], 0.55);
    // first atomic save creates config.json (no backup yet); the
    // revert save below backs it up as config.json.bak-<ts>

    // revert restores the pre-approve values
    let r = cli.post(format!("{base}/api/jev/recal/revert"))
        .bearer_auth(&master)
        .json(&json!({"router": "auto"}))
        .send().await.unwrap();
    assert_eq!(r.status(), 200, "revert: {}", r.text().await.unwrap_or_default());
    let doc = state.config_value();
    let auto = doc.pointer("/auto").unwrap();
    assert_ne!(auto["complexFloor"], 0.55);
    // atomic save backup of the pre-revert file now exists
    let baks: Vec<_> = std::fs::read_dir(dir.path()).unwrap()
        .filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().starts_with("config.json.bak-")).collect();
    assert!(!baks.is_empty(), "no config backup written after second save");

    // second revert is a conflict (409), never a 500 bounce
    let r = cli.post(format!("{base}/api/jev/recal/revert"))
        .bearer_auth(&master)
        .json(&json!({"router": "auto"})).send().await.unwrap();
    assert_eq!(r.status(), 409, "second revert: {}", r.text().await.unwrap_or_default());

    // approve requires the current values the user saw
    let r = cli.post(format!("{base}/api/jev/recal/approve"))
        .bearer_auth(&master)
        .json(&json!({"router": "auto", "params": proposed})).send().await.unwrap();
    assert_eq!(r.status(), 400, "approve without current: {}", r.text().await.unwrap_or_default());

    // unknown router errors on reads too, not silently default params
    let r = cli.get(format!("{base}/api/jev/recal/status?router=nope")).bearer_auth(&master).send().await.unwrap();
    assert_eq!(r.status(), 400, "status unknown router: {}", r.text().await.unwrap_or_default());
    let r = cli.get(format!("{base}/api/jev/recal/proposal?router=nope")).bearer_auth(&master).send().await.unwrap();
    assert_eq!(r.status(), 400, "proposal unknown router: {}", r.text().await.unwrap_or_default());
    let r = cli.post(format!("{base}/api/jev/recal/approve"))
        .bearer_auth(&master)
        .json(&json!({"router": "nope", "params": proposed, "current": cur})).send().await.unwrap();
    assert_eq!(r.status(), 400, "approve unknown router: {}", r.text().await.unwrap_or_default());

    // virtual Chat key may read status but not approve
    let key_resp = cli.post(format!("{base}/api/keys")).bearer_auth(&master)
        .json(&json!({"name": "chat-recal", "profile": "Chat"})).send().await.unwrap();
    assert_eq!(key_resp.status(), 201);
    let chat: Value = key_resp.json().await.unwrap();
    let chat_key = chat["key"].as_str().unwrap().to_string();
    let r = cli.post(format!("{base}/api/jev/recal/approve")).bearer_auth(&chat_key)
        .json(&json!({"router": "auto", "params": proposed, "current": cur})).send().await.unwrap();
    assert_eq!(r.status(), 403);
    let r = cli.get(format!("{base}/api/jev/recal/status")).bearer_auth(&chat_key).send().await.unwrap();
    assert_ne!(r.status(), 401);

    handle.abort();
    let _ = config_store::DuskRouterSettings::default();
}
