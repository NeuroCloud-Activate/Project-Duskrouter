//! Quality-scoring tests: algorithmic signals, logistic combine,
//! held-out validation math, task rollup + gating, background queue sampling,
//! and privacy (no prompt/response text persisted).

use std::sync::Arc;

use duskrouter_server::quality::*;
use duskrouter_server::store::{DecisionRow, Store};

fn now_ms() -> i64 {
    1_700_000_000_000
}

fn err_row(req: &str, ts: i64, session: &str, model: &str, tier: &str, est: f64) -> DecisionRow {
    DecisionRow {
        ts_ms: ts,
        request_id: req.to_string(),
        session_id: Some(session.to_string()),
        router_key: "auto".to_string(),
        model_requested: Some("Auto".to_string()),
        conn: Some("custom-gw".to_string()),
        model: Some(model.to_string()),
        tier: Some(tier.to_string()),
        status: "error".to_string(),
        attempts_json: "{}".to_string(),
        est_cost: Some(est),
        error_class: Some("content_filter".to_string()),
        ..Default::default()
    }
}

fn ok_row(req: &str, ts: i64, session: &str, model: &str, tier: &str, est: f64) -> DecisionRow {
    let mut r = err_row(req, ts, session, model, tier, est);
    r.status = "ok".to_string();
    r.error_class = None;
    r.prompt_tokens = Some(1000);
    r.cached_tokens = Some(0);
    r.completion_tokens = Some(200);
    r
}

fn sig_base() -> SignalFeatures {
    SignalFeatures {
        error: false,
        refusal: false,
        content_filter: false,
        finish_length: false,
        empty_output: false,
        invalid_tool_json: false,
        tool_schema_mismatch: false,
        next_tool_failure: false,
        next_user_correction: false,
        repeated: false,
        same_request_retry: false,
        test_fail: false,
        test_pass: false,
        valid_tool_call: false,
    }
}

#[test]
fn signal_features_detect_each_hard_signal() {
    // finish_reason=length
    let mut s = sig_base();
    s.finish_length = true;
    assert!(s.features()[3] > 0.0);
    // empty output
    let mut s = sig_base();
    s.empty_output = true;
    assert!(s.features()[4] > 0.0);
    // refusal+content_filter each detected via from_parts helpers
    let f = SignalFeatures::from_outcome(Some("content_filter"), Some("length"), "hello", 0, 0, 0, None, None, 1, false);
    assert!(f.content_filter);
    assert!(f.finish_length);
    assert!(!f.empty_output);
    // invalid tool-call JSON: arguments not parseable
    let tc = r#"{"name":"edit","arguments":"{not json"}"#;
    assert!(SignalFeatures::tool_calls_invalid(tc));
    let tc_ok = r#"{"name":"edit","arguments":"{\"path\":\"a\"}"}"#;
    assert!(!SignalFeatures::tool_calls_invalid(tc_ok));
    // repetition: repeated line (lines >=12 chars counted)
    assert!(SignalFeatures::is_repetitive("same long line here\nsame long line here\nsame long line here"));
    assert!(!SignalFeatures::is_repetitive("one\ntwo\nthree"));
    // test pass/fail text in tool results
    assert_eq!(SignalFeatures::test_outcome("3 passed, 0 failed"), Some(true));
    assert_eq!(SignalFeatures::test_outcome("1 failed, 2 passed"), Some(false));
    assert_eq!(SignalFeatures::test_outcome("no tests here"), None);
}

#[test]
fn combined_score_is_calibrated_and_monotonic() {
    let good = sig_base();
    let bad = SignalFeatures { error: true, finish_length: true, empty_output: true, ..sig_base() };
    let qs_good = combined_score(None, &good);
    let qs_bad = combined_score(None, &bad);
    assert!((0.0..=1.0).contains(&qs_good));
    assert!((0.0..=1.0).contains(&qs_bad));
    assert!(qs_good > qs_bad, "good {qs_good} must beat bad {qs_bad}");
    // judge present lifts good, lowers bad when judge agrees
    let qs_good_j = combined_score(Some(0.95), &sig_base());
    let qs_bad_j = combined_score(Some(0.05), &bad);
    assert!(qs_good_j >= qs_good);
    assert!(qs_bad_j <= qs_bad);
    // missing judge still yields signal-only score in range
    assert!((0.0..=1.0).contains(&combined_score(None, &sig_base())));
}

#[test]
fn auc_and_prf_are_correct_on_known_vectors() {
    // perfect separation
    let scores = vec![0.9, 0.8, 0.2, 0.1];
    let labels = vec![true, true, false, false];
    assert!((auc(&scores, &labels).unwrap() - 1.0).abs() < 1e-9);
    // reversed
    let rev = vec![0.1, 0.2, 0.8, 0.9];
    assert!((auc(&rev, &labels).unwrap() - 0.0).abs() < 1e-9);
    // tied scores -> 0.5
    let tied = vec![0.5, 0.5];
    assert!((auc(&tied, &vec![true, false]).unwrap() - 0.5).abs() < 1e-9);
    // P/R at 0.5 threshold: perfect
    let (p, r) = precision_recall(&scores, &labels, 0.5);
    assert!((p - 1.0).abs() < 1e-9 && (r - 1.0).abs() < 1e-9);
    // one false positive, one false negative
    let (p2, r2) = precision_recall(&[0.9, 0.6, 0.4], &[true, false, true], 0.5);
    assert!((p2 - 0.5).abs() < 1e-9, "precision {p2}");
    assert!((r2 - 0.5).abs() < 1e-9, "recall {r2}");
}

#[test]
fn logistic_fit_separates_calibration_set() {
    // synthetic calibration: judge+signals separate labels
    let mut train: Vec<(SignalFeatures, Option<f64>, bool)> = Vec::new();
    for i in 0..20 {
        let mut good = sig_base();
        if i % 5 == 0 { good.test_pass = true; }
        train.push((good, Some(0.8), true));
        let mut bad = sig_base();
        if i % 3 == 0 { bad.finish_length = true; }
        if i % 4 == 0 { bad.test_fail = true; }
        train.push((bad, Some(0.2), false));
    }
    let fit = fit_logistic(&train);
    let mut scores = Vec::new();
    let mut labels = Vec::new();
    for (s, j, lab) in &train {
        scores.push(fit.predict(*j, s));
        labels.push(*lab);
    }
    let a = auc(&scores, &labels).unwrap();
    assert!(a > 0.85, "fit AUC {a} on train");
}

#[test]
fn queue_sampling_skips_when_busy_and_never_blocks() {
    let (tx, rx) = QualitySender::new(2);
    let cfg = QualityConfig { sample_rate: 1.0, ..Default::default() };
    let mut accepted = 0;
    for i in 0..10 {
        let ok = tx.try_enqueue(QualityJob::Score(ScoreJob {
            request_id: format!("r{i}"),
            session_id: "s".to_string(),
            turn_index: 1,
            router_key: "auto".to_string(),
            model: "m".to_string(),
            tier: "SIMPLE".to_string(),
            ts_ms: now_ms(),
            signals: sig_base(),
            state: "task".to_string(),
        }), &cfg);
        if ok { accepted += 1; }
    }
    assert_eq!(accepted, 2, "bounded queue accepts only capacity");
    let mut n = 0;
    while rx.try_recv().is_ok() { n += 1; }
    assert_eq!(n, 2);
    // sampling gate: rate 0 accepts nothing
    let off = QualityConfig { sample_rate: 0.0, ..Default::default() };
    assert!(!tx.try_enqueue(QualityJob::Score(ScoreJob {
        request_id: "rx".to_string(), session_id: "s".to_string(), turn_index: 1,
        router_key: "auto".to_string(), model: "m".to_string(), tier: "SIMPLE".to_string(),
        ts_ms: now_ms(), signals: sig_base(), state: "x".to_string(),
    }), &off));
    // disabled gate
    let dis = QualityConfig { enabled: false, sample_rate: 1.0, ..Default::default() };
    assert!(!tx.try_enqueue(QualityJob::Score(ScoreJob {
        request_id: "ry".to_string(), session_id: "s".to_string(), turn_index: 1,
        router_key: "auto".to_string(), model: "m".to_string(), tier: "SIMPLE".to_string(),
        ts_ms: now_ms(), signals: sig_base(), state: "x".to_string(),
    }), &dis));
}

#[test]
fn next_turn_update_patches_previous_turn_only() {
    let dir = tempfile::tempdir().unwrap();
    let q = QualityStore::open(dir.path().join("q.sqlite")).unwrap();
    q.record(&QualityRow {
        request_id: "t1".to_string(), session_id: "s".to_string(), turn_index: 1,
        router_key: "auto".to_string(), model: "m".to_string(), tier: "SIMPLE".to_string(),
        ts_ms: now_ms(), judge_score: Some(0.9), signals_score: 0.9, combined_score: 0.9,
        signals_json: SignalFeatures::default().to_json(), scorer_version: SCORER_VERSION,
    }).unwrap();
    q.record(&QualityRow {
        request_id: "t2".to_string(), session_id: "s".to_string(), turn_index: 2,
        router_key: "auto".to_string(), model: "m".to_string(), tier: "SIMPLE".to_string(),
        ts_ms: now_ms(), judge_score: Some(0.9), signals_score: 0.9, combined_score: 0.9,
        signals_json: SignalFeatures::default().to_json(), scorer_version: SCORER_VERSION,
    }).unwrap();
    let upd = NextTurnUpdate {
        session_id: "s".to_string(), prev_turn_index: 1,
        next_tool_failure: true, next_user_correction: true, invalid_tool_json: true,
    };
    let n = q.apply_next_turn(&upd).unwrap();
    assert_eq!(n, 1, "only previous turn patched");
    let rows = q.rows_for_session("s").unwrap();
    let t1 = rows.iter().find(|r| r.turn_index == 1).unwrap();
    let t2 = rows.iter().find(|r| r.turn_index == 2).unwrap();
    assert!(t1.combined_score < 0.9, "corrected turn scored down: {}", t1.combined_score);
    assert_eq!(t2.combined_score, 0.9);
    let sig = SignalFeatures::from_json(&t1.signals_json);
    assert!(sig.next_tool_failure && sig.next_user_correction && sig.invalid_tool_json);
}

#[test]
fn extract_answer_handles_json_and_sse_shapes() {
    let js = br#"{"choices":[{"message":{"content":"hello","tool_calls":[{"function":{"arguments":"{\"a\":1}"}}]},"finish_reason":"stop"}]}"#;
    let a = extract_answer(js);
    assert_eq!(a.content, "hello");
    assert!(a.tool_calls_json.contains("arguments"), "tool calls captured: {}", a.tool_calls_json);
    let sse = b"data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n";
    let b = extract_answer(sse);
    assert_eq!(b.content, "Hello");
    assert!(user_correction("No, that's wrong, please redo it"));
    assert!(!user_correction("Thanks, looks good"));
    assert!(prev_tool_calls_invalid(br#"{"messages":[{"role":"assistant","tool_calls":[{"function":{"arguments":"{bad"}}]}]}"#));
}

#[test]
fn extract_answer_handles_anthropic_and_responses_shapes() {
    // Anthropic non-stream: text block + tool_use block, max_tokens stop.
    let anth = br#"{"content":[{"type":"text","text":"anthropic hello"},{"type":"tool_use","id":"toolu_1","name":"edit","input":{"path":"a"}}],"stop_reason":"max_tokens"}"#;
    let a = extract_answer(anth);
    assert_eq!(a.content, "anthropic hello");
    assert!(a.tool_calls_json.contains("edit"), "tool call captured: {}", a.tool_calls_json);
    assert_eq!(a.finish_reason.as_deref(), Some("length"), "max_tokens must map to length");
    let sig = SignalFeatures::from_outcome(None, a.finish_reason.as_deref(), &a.content, 0, 0, 0, None, None, 0, false);
    assert!(sig.finish_length && !sig.empty_output);

    // Anthropic SSE: text deltas + message_delta stop_reason.
    let sse = b"data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"streamed anth\"}}\n\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n";
    let b = extract_answer(sse);
    assert_eq!(b.content, "streamed anth");
    assert_eq!(b.finish_reason.as_deref(), Some("length"));

    // Responses non-stream: output message text + function_call item.
    let resp = br#"{"output":[{"type":"message","content":[{"type":"output_text","text":"responses hello"}]},{"type":"function_call","call_id":"call_1","name":"edit","arguments":"{\"path\":\"a\"}"}],"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}"#;
    let r = extract_answer(resp);
    assert_eq!(r.content, "responses hello");
    assert!(r.tool_calls_json.contains("edit"), "tool call captured: {}", r.tool_calls_json);
    assert_eq!(r.finish_reason.as_deref(), Some("length"), "incomplete/max_output_tokens must map to length");

    // Responses SSE: output_text deltas + completed status.
    let rsse = b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"resp \"}\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"stream\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"resp stream\"}]}]}}\n\n";
    let rs = extract_answer(rsse);
    assert!(rs.content.contains("resp stream"), "deltas accumulated once: {:?}", rs.content);
    assert_eq!(rs.finish_reason.as_deref(), Some("stop"));
}

#[test]
fn quality_settings_default_on_with_sampling() {
    let s = QualitySettings::from_config_json(&serde_json::json!({"duskrouter":{}}));
    assert!(s.enabled, "default on");
    assert!(s.sample_rate > 0.0 && s.sample_rate <= 1.0, "rate {}", s.sample_rate);
    let off = QualitySettings::from_config_json(&serde_json::json!({"duskrouter":{"quality":{"enabled":false}}}));
    assert!(!off.enabled);
    let rated = QualitySettings::from_config_json(&serde_json::json!({"duskrouter":{"quality":{"samplingRate":0.5}}}));
    assert!((rated.sample_rate - 0.5).abs() < 1e-9);
}

#[test]
fn valid_tool_call_lifts_bare_tool_turn() {
    // Bare valid tool call: judge rates ~0.2 (no prose answer), but the
    // valid_tool_call signal must lift the combined score above a
    // prose-only turn with the same judge score.
    let bare = SignalFeatures { valid_tool_call: true, ..sig_base() };
    let prose = sig_base();
    assert!(combined_score(Some(0.2), &bare) > combined_score(Some(0.2), &prose));
    assert!(combined_score(Some(0.2), &bare) >= 0.5, "bare valid tool call at judge 0.2: {}", combined_score(Some(0.2), &bare));
    // Invalid tool JSON must NOT count as valid and stays penalized.
    let bad = SignalFeatures { invalid_tool_json: true, ..sig_base() };
    assert!(!bad.valid_tool_call);
    assert!(combined_score(Some(0.2), &bad) < combined_score(Some(0.2), &prose));
    // Server-fitted next_tool_failure de-escalated: a tool failure on the
    // NEXT turn with later fix (test_pass) must not drag a good turn down
    // as hard as the old -1.2 did.
    let fixed = SignalFeatures { next_tool_failure: true, test_pass: true, ..sig_base() };
    let clean = SignalFeatures { test_pass: true, ..sig_base() };
    assert!(combined_score(Some(0.8), &fixed) > 0.6, "fixed turn: {}", combined_score(Some(0.8), &fixed));
    assert!(combined_score(Some(0.8), &fixed) < combined_score(Some(0.8), &clean));
    // Round-trip through JSON keeps the new field.
    let j = bare.to_json();
    assert!(SignalFeatures::from_json(&j).valid_tool_call);
}

#[test]
fn bare_valid_tool_call_ignores_low_judge_but_bad_signals_stay_low() {
    // Live failure: judge=0.06, combined=0.51, signals {valid_tool_call}.
    // On the labelled set (quality2) dropping the judge term only for a
    // clean valid tool call ties current held-out AUC/Acc (1.000/0.988)
    // and tool-only 7/7; a model-known-valid call must not sit at ~0.5
    // just because the judge cannot read a prose-free tool call.
    let bare = SignalFeatures { valid_tool_call: true, ..sig_base() };
    let lifted = combined_score(Some(0.06), &bare);
    assert!(lifted >= 0.75, "clean bare tool call at judge 0.06: {lifted}");
    // A prose answer with the same judge and no tool call stays low.
    assert!(combined_score(Some(0.06), &sig_base()) < 0.5);
    // Failure evidence still decides: no score rescue over bad signals.
    let cases: Vec<SignalFeatures> = vec![
        SignalFeatures { valid_tool_call: true, invalid_tool_json: true, ..sig_base() },
        SignalFeatures { valid_tool_call: true, tool_schema_mismatch: true, ..sig_base() },
        SignalFeatures { valid_tool_call: true, next_tool_failure: true, ..sig_base() },
        SignalFeatures { valid_tool_call: true, next_user_correction: true, ..sig_base() },
        SignalFeatures { valid_tool_call: true, error: true, ..sig_base() },
        SignalFeatures { valid_tool_call: true, empty_output: true, ..sig_base() },
        SignalFeatures { valid_tool_call: true, finish_length: true, ..sig_base() },
        SignalFeatures { valid_tool_call: true, test_fail: true, ..sig_base() },
    ];
    for sig in &cases {
        let s = combined_score(Some(0.06), sig);
        assert!(s < lifted, "bad signal must not be rescued: {s} vs {lifted}");
    }
}

#[test]
fn sessionless_requests_are_each_their_own_task() {
    // RED: empty session_id collapsed every sessionless request with the
    // same turn into one ('' , turn) task, inflating cost/task and
    // shrinking n_scored. Each sessionless request is its own task.
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    for i in 0..3 {
        let mut r = ok_row(&format!("sl{i}"), now_ms() + i, "", "sl-model", "SIMPLE", 0.02);
        r.session_id = None;
        r.turn_index = Some(7);
        store.record_decision(r).unwrap();
    }
    store.flush().unwrap();
    let q = QualityStore::open(dir.path().join("quality.sqlite")).unwrap();
    for i in 0..3 {
        q.record(&QualityRow {
            request_id: format!("sl{i}"), session_id: "".to_string(), turn_index: 7,
            router_key: "auto".to_string(), model: "sl-model".to_string(), tier: "SIMPLE".to_string(),
            ts_ms: now_ms() + i, judge_score: Some(0.9), signals_score: 0.9, combined_score: 0.9,
            signals_json: SignalFeatures::default().to_json(), scorer_version: SCORER_VERSION,
        }).unwrap();
    }
    let rows = quality_rollup(&store, &q, now_ms()).unwrap();
    let row = rows.iter().find(|r| r.model.as_deref() == Some("sl-model")).expect("sl-model row");
    assert_eq!(row.n_tasks, 3, "each sessionless request its own task: {rows:?}");
    assert_eq!(row.n_scored, 3, "quality rows must not collapse either: {rows:?}");
    assert!((row.cost_per_task.unwrap_or(-1.0) - 0.02).abs() < 1e-12,
        "cost/task must be per-request 0.02, got {:?}", row.cost_per_task);
}

#[test]
fn task_rollup_gates_below_min_n_and_joins_cost() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    // one model with 2 tasks (2 requests each), costs known
    for i in 0..2 {
        store.record_decision(ok_row(&format!("g{i}a"), now_ms() + i, "sess-g", "good-model", "SIMPLE", 0.02)).unwrap();
        store.record_decision(ok_row(&format!("g{i}b"), now_ms() + 10 + i, "sess-g", "good-model", "SIMPLE", 0.03)).unwrap();
    }
    store.flush().unwrap();
    let q = QualityStore::open(dir.path().join("quality.sqlite")).unwrap();
    // quality rows for the same task ids (scores only)
    q.record(&QualityRow {
        request_id: "g0a".to_string(), session_id: "sess-g".to_string(), turn_index: 1,
        router_key: "auto".to_string(), model: "good-model".to_string(), tier: "SIMPLE".to_string(),
        ts_ms: now_ms(), judge_score: Some(0.9), signals_score: 0.9, combined_score: 0.9,
        signals_json: SignalFeatures::default().to_json(), scorer_version: SCORER_VERSION,
    }).unwrap();
    q.record(&QualityRow {
        request_id: "g0b".to_string(), session_id: "sess-g".to_string(), turn_index: 1,
        router_key: "auto".to_string(), model: "good-model".to_string(), tier: "SIMPLE".to_string(),
        ts_ms: now_ms() + 1, judge_score: Some(0.85), signals_score: 0.85, combined_score: 0.85,
        signals_json: SignalFeatures::default().to_json(), scorer_version: SCORER_VERSION,
    }).unwrap();
    // only 1 task with quality -> below min n 30 -> not enough data
    let rows = quality_rollup(&store, &q, now_ms() + 1000).unwrap();
    let good = rows.iter().find(|r| r.model.as_deref() == Some("good-model")).expect("model row");
    assert_eq!(good.n_tasks, 1);
    assert_eq!(good.n_scored, 1);
    assert!(good.not_enough_data, "n=1 < 30 must gate");
    assert!(good.cost_per_task.is_none() || good.cost_per_task.unwrap() > 0.0);
    assert!(good.quality_per_task.is_some());
    // privacy: no prompt/response columns anywhere
    let cols = q.column_names().unwrap();
    assert!(!cols.iter().any(|c| c.contains("prompt") || c.contains("response") || c.contains("answer") || c.contains("content")), "cols {cols:?}");
}

#[test]
fn cost_task_prices_unpriced_rows_from_catalog() {
    use duskrouter_server::store::CatalogRow;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    // Catalog for claude-bridge/haiku: input $1/M, output $5/M.
    store.upsert_catalog_row(CatalogRow {
        conn: "claude-bridge".to_string(),
        model: "haiku-x".to_string(),
        input_per_m: Some(1.0),
        output_per_m: Some(5.0),
        cached_input_per_m: Some(0.1),
        ..Default::default()
    }).unwrap();
    // One unpriced task (est_cost NULL), 10000 prompt / 500 completion:
    // list = 10000*1/1e6 + 500*5/1e6 = 0.010 + 0.0025 = 0.0125.
    // One priced task on same model: est 0.02. Hand rollup:
    // cost/task = (0.0125 + 0.02) / 2 tasks = 0.01625.
    let mut unpriced = ok_row("u0", now_ms(), "sess-u", "haiku-x", "SIMPLE", 0.0);
    unpriced.conn = Some("claude-bridge".to_string());
    unpriced.est_cost = None;
    unpriced.prompt_tokens = Some(10000);
    unpriced.completion_tokens = Some(500);
    unpriced.turn_index = Some(1);
    store.record_decision(unpriced).unwrap();
    let mut priced = ok_row("p0", now_ms(), "sess-u", "haiku-x", "SIMPLE", 0.02);
    priced.conn = Some("claude-bridge".to_string());
    priced.turn_index = Some(2);
    store.record_decision(priced).unwrap();
    store.flush().unwrap();
    let q = QualityStore::open(dir.path().join("quality.sqlite")).unwrap();
    // Quality rows for both tasks (one scored request each).
    for (req, turn, score) in [("u0", 1, 0.8), ("p0", 2, 0.6)] {
        q.record(&QualityRow {
            request_id: req.to_string(), session_id: "sess-u".to_string(), turn_index: turn,
            router_key: "auto".to_string(), model: "haiku-x".to_string(), tier: "SIMPLE".to_string(),
            ts_ms: now_ms(), judge_score: Some(score), signals_score: score, combined_score: score,
            signals_json: SignalFeatures::default().to_json(), scorer_version: SCORER_VERSION,
        }).unwrap();
    }
    let rows = quality_rollup(&store, &q, now_ms()).unwrap();
    let row = rows.iter().find(|r| r.model.as_deref() == Some("haiku-x")).expect("haiku-x row");
    assert_eq!(row.n_tasks, 2);
    assert_eq!(row.n_scored, 2);
    let cpt = row.cost_per_task.expect("catalog-priced cost/task must not be None");
    assert!((cpt - 0.01625).abs() < 1e-12, "cost/task {cpt} want 0.01625");
    // Quality/task = mean over requests = (0.8+0.6)/2.
    assert!((row.quality_per_task.unwrap() - 0.7).abs() < 1e-12);
    assert!(row.not_enough_data, "2 tasks < 30");

    // Fully unknown model (no est_cost, no catalog rates): stays unknown.
    let mut unknown = ok_row("x0", now_ms(), "sess-x", "nosuch-model", "SIMPLE", 0.0);
    unknown.conn = Some("nope-conn".to_string());
    unknown.est_cost = None;
    unknown.turn_index = Some(1);
    store.record_decision(unknown).unwrap();
    store.flush().unwrap();
    q.record(&QualityRow {
        request_id: "x0".to_string(), session_id: "sess-x".to_string(), turn_index: 1,
        router_key: "auto".to_string(), model: "nosuch-model".to_string(), tier: "SIMPLE".to_string(),
        ts_ms: now_ms(), judge_score: Some(0.5), signals_score: 0.5, combined_score: 0.5,
        signals_json: SignalFeatures::default().to_json(), scorer_version: SCORER_VERSION,
    }).unwrap();
    let rows = quality_rollup(&store, &q, now_ms()).unwrap();
    let row = rows.iter().find(|r| r.model.as_deref() == Some("nosuch-model")).expect("nosuch row");
    assert!(row.cost_per_task.is_none(), "unknown model must stay unknown, got {:?}", row.cost_per_task);
}

#[test]
fn quality_rollup_range_filters_rows_by_range() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let now = now_ms();
    // Recent task (today) + old task (8 days ago), distinct models.
    store.record_decision(ok_row("r0", now, "sess-r", "recent-model", "SIMPLE", 0.02)).unwrap();
    store.record_decision(ok_row("o0", now - 8 * 86_400_000, "sess-o", "old-model", "SIMPLE", 0.03)).unwrap();
    store.flush().unwrap();
    let q = QualityStore::open(dir.path().join("quality.sqlite")).unwrap();
    for (req, sess, model, ts) in [("r0", "sess-r", "recent-model", now), ("o0", "sess-o", "old-model", now - 8 * 86_400_000)] {
        q.record(&QualityRow {
            request_id: req.to_string(), session_id: sess.to_string(), turn_index: 1,
            router_key: "auto".to_string(), model: model.to_string(), tier: "SIMPLE".to_string(),
            ts_ms: ts, judge_score: Some(0.9), signals_score: 0.9, combined_score: 0.9,
            signals_json: SignalFeatures::default().to_json(), scorer_version: SCORER_VERSION,
        }).unwrap();
    }
    let week = quality_rollup_range(&store, &q, now, "7d").unwrap();
    assert!(week.iter().any(|r| r.model.as_deref() == Some("recent-model")), "7d keeps recent: {week:?}");
    assert!(!week.iter().any(|r| r.model.as_deref() == Some("old-model")), "7d drops 8-day-old rows: {week:?}");
    let all = quality_rollup_range(&store, &q, now, "all").unwrap();
    assert!(all.iter().any(|r| r.model.as_deref() == Some("old-model")), "all keeps old rows: {all:?}");
    let today = quality_rollup_range(&store, &q, now, "today").unwrap();
    assert!(today.iter().any(|r| r.model.as_deref() == Some("recent-model")), "today keeps today's row: {today:?}");
    assert!(!today.iter().any(|r| r.model.as_deref() == Some("old-model")), "today drops old rows: {today:?}");
    assert!(quality_rollup_range(&store, &q, now, "bogus").is_err(), "unknown range is an error, never silently all");
}

#[test]
fn quality_store_is_idempotent_by_request() {
    let dir = tempfile::tempdir().unwrap();
    let q = QualityStore::open(dir.path().join("q.sqlite")).unwrap();
    let row = QualityRow {
        request_id: "dup".to_string(), session_id: "s".to_string(), turn_index: 1,
        router_key: "auto".to_string(), model: "m".to_string(), tier: "SIMPLE".to_string(),
        ts_ms: now_ms(), judge_score: Some(0.5), signals_score: 0.5, combined_score: 0.5,
        signals_json: "{}".to_string(), scorer_version: SCORER_VERSION,
    };
    q.record(&row).unwrap();
    q.record(&row).unwrap();
    assert_eq!(q.count().unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quality_worker_is_single_inflight_and_drops_overflow() {
    // A slow judge keeps the single quality slot busy: a bounded-capacity
    // queue drops overflow jobs instead of ever running two grades at once.
    // GREEN for latency fix: one long-lived runtime + single in-flight grade
    // (never a per-job runtime, never concurrent judge calls).
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(300))
                .set_body_json(serde_json::json!({"answers": {"quality": {"noul": 0.9}}})),
        )
        .mount(&srv)
        .await;
    let url = format!("{}/v1/systemone", srv.uri());
    let judge = Arc::new(LocalQualityJudge::new(&url, "judge-m").unwrap());
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(QualityStore::open(dir.path().join("q.sqlite")).unwrap());
    let (tx, rx) = QualitySender::new(8);
    let cfg = QualityConfig { sample_rate: 1.0, ..Default::default() };
    let mk = |i: usize| {
        QualityJob::Score(ScoreJob {
            request_id: format!("r{i}"),
            session_id: "s".to_string(),
            turn_index: i as i64,
            router_key: "auto".to_string(),
            model: "m".to_string(),
            tier: "SIMPLE".to_string(),
            ts_ms: now_ms(),
            signals: sig_base(),
            state: "task".to_string(),
        })
    };
    // Spawn worker first, then enqueue a burst while the slow judge is
    // busy: queue holds at most capacity, the rest drop. Single-threaded
    // worker => at most one grade in flight at any moment.
    let _h = spawn_quality_worker(rx, Some(judge), store.clone(), Arc::new(LogisticFit::default()));
    let mut accepted = 0usize;
    for i in 0..40 {
        if tx.try_enqueue(mk(i), &cfg) { accepted += 1; }
    }
    assert!(accepted <= 9, "bounded queue + one in flight must drop overflow, accepted {accepted}");
    // Grades complete asynchronously on the worker's own runtime; wait
    // briefly for the scored rows to appear.
    let stop = std::time::Instant::now();
    while store.count().unwrap_or(0) == 0 && stop.elapsed() < std::time::Duration::from_secs(5) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(store.count().unwrap() >= 1, "at least one grade must land");
}

#[test]
fn quality_model_key_matches_analytics_conn_model() {
    // RED: quality store keyed provider/model must normalize onto the
    // analytics by_model key "conn/model" (and bare legacy keys stay bare),
    // so cost/task joins quality/task per model.
    assert_eq!(bare_model_key("mockconn/mock-m"), "mock-m");
    assert_eq!(bare_model_key("mock-m"), "mock-m");
    assert_eq!(bare_model_key("a/b/c"), "c");
    assert_eq!(model_rollup_key("mockconn/mock-m"), "mockconn/mock-m");
    assert_eq!(model_rollup_key("mock-m"), "mock-m");
}

#[test]
fn rollup_joins_quality_provider_model_to_bare_decisions() {
    // RED: quality row stores provider/model, decisions store bare model.
    // Rollup must emit ONE row whose quality joins the bare decisions cost.
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    store.record_decision(ok_row("j0", now_ms(), "sess-j", "mock-m", "SIMPLE", 0.03)).unwrap();
    store.flush().unwrap();
    let q = QualityStore::open(dir.path().join("quality.sqlite")).unwrap();
    q.record(&QualityRow {
        request_id: "j0".to_string(), session_id: "sess-j".to_string(), turn_index: 1,
        router_key: "auto".to_string(), model: "mockconn/mock-m".to_string(), tier: "SIMPLE".to_string(),
        ts_ms: now_ms(), judge_score: Some(0.9), signals_score: 0.9, combined_score: 0.9,
        signals_json: SignalFeatures::default().to_json(), scorer_version: SCORER_VERSION,
    }).unwrap();
    let rows = quality_rollup(&store, &q, now_ms()).unwrap();
    let hit: Vec<_> = rows.iter().filter(|r| r.model.as_deref() == Some("mock-m")).collect();
    assert_eq!(hit.len(), 1, "exactly one bare-model row: {rows:?}");
    let r = hit[0];
    assert!((r.cost_per_task.unwrap_or(-1.0) - 0.03).abs() < 1e-12, "cost must join: {}", r.cost_per_task.unwrap_or(-1.0));
    assert!((r.quality_per_task.unwrap_or(-1.0) - 0.9).abs() < 1e-12, "quality must join: {}", r.quality_per_task.unwrap_or(-1.0));
    assert!(rows.iter().all(|r| r.model.as_deref() != Some("mockconn/mock-m")), "no provider/model split row");
}

#[test]
fn next_tool_failure_doesnt_penalise_fail_then_fixed_turn() {
    // RED (validator lines 189-214): next_tool_failure penalises a turn whose
    // OVERALL outcome was fixed (test_pass later). Clear it when the same
    // turn earned test_pass so fail-then-fixed isn't double-penalised.
    let mut sig = SignalFeatures { test_pass: true, ..sig_base() };
    sig.apply_next(true, false, false);
    assert!(!sig.next_tool_failure, "test_pass turn must not carry next_tool_failure");
    let mut sig2 = SignalFeatures { ..sig_base() };
    sig2.apply_next(true, false, false);
    assert!(sig2.next_tool_failure, "unresolved failure still counts");
}

#[test]
fn queue_counts_drops_and_caps_state_before_enqueue() {
    // RED (rereview): queue job-count was bounded but bytes were not, and
    // overflow drops were silent. Enqueue must cap state to the judge cap
    // (8000 tokens = 32000 chars) and count every drop.
    let (tx, rx) = QualitySender::new(1);
    let cfg = QualityConfig { sample_rate: 1.0, ..Default::default() };
    let mk = |req: &str, state: String| QualityJob::Score(ScoreJob {
        request_id: req.to_string(), session_id: "s".to_string(), turn_index: 1,
        router_key: "auto".to_string(), model: "m".to_string(), tier: "SIMPLE".to_string(),
        ts_ms: now_ms(), signals: sig_base(), state,
    });
    assert!(tx.try_enqueue(mk("r0", "x".repeat(100_000)), &cfg), "first job fits");
    for i in 1..4 {
        assert!(!tx.try_enqueue(mk(&format!("r{i}"), "task".to_string()), &cfg), "full queue rejects");
    }
    assert_eq!(tx.dropped_count(), 3, "every overflow drop counted");
    match rx.recv().unwrap() {
        QualityJob::Score(s) => assert!(s.state.chars().count() <= 32_000,
            "queued state capped before enqueue, got {} chars", s.state.chars().count()),
        other => panic!("expected Score, got {other:?}"),
    }
    assert_eq!(tx.dropped_count(), 3, "successful drain does not change drops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grade_runs_anyway_after_bounded_wait_when_routing_never_quiet() {
    // RED (rereview): under steady multi-client traffic the quiet gate
    // never opens; the old code waited the full bound then graded
    // signals-only, starving the judge. After the bounded wait the grade
    // must run anyway (still single in-flight on the worker).
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .respond_with(ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"answers": {"quality": {"noul": 0.9}}})))
        .mount(&srv)
        .await;
    let url = format!("{}/v1/systemone", srv.uri());
    let judge = LocalQualityJudge::new(&url, "judge-m").unwrap();
    // Fresh routing client: last routing end = now, so a 60s idle window
    // can never open during this test.
    let routing = duskrouter_server::jev::HttpJevClient::new(
        duskrouter_server::jev::JevClientConfig {
            url: url.clone(), model: "judge-m".to_string(), ..Default::default()
        });
    let t0 = std::time::Instant::now();
    let v = judge.grade_if_routing_quiet_within("state", Some(&routing), 60_000, 100).await;
    assert!(v.is_some_and(|x| (x - 0.9).abs() < 1e-9),
        "grade must run after bounded wait even when routing never quiet, got {v:?}");
    assert!(t0.elapsed() < std::time::Duration::from_secs(2),
        "bounded wait honoured, took {:?}", t0.elapsed());
}

fn qrow(req: &str, sess: &str, turn: i64, model: &str, ts: i64, score: f64) -> QualityRow {
    QualityRow {
        request_id: req.to_string(), session_id: sess.to_string(), turn_index: turn,
        router_key: "auto".to_string(), model: model.to_string(), tier: "SIMPLE".to_string(),
        ts_ms: ts, judge_score: Some(score), signals_score: score, combined_score: score,
        signals_json: SignalFeatures::default().to_json(), scorer_version: SCORER_VERSION,
    }
}

#[test]
fn fixes9_rollup_counts_scored_separately_and_gates_on_scored() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    // Massive single scored turn in a sea of unscored decisions (the live bug).
    for t in 0..150i64 {
        store.record_decision({
            let mut r = ok_row(&format!("big{t}"), now_ms(), "sess-big", "big-model", "SIMPLE", 0.02);
            r.turn_index = Some(t + 1); r
        }).unwrap();
    }
    store.flush().unwrap();
    let q = QualityStore::open(dir.path().join("quality.sqlite")).unwrap();
    q.record(&qrow("big0", "sess-big", 1, "big-model", now_ms(), 0.9)).unwrap();
    // Two scored turns, no unscored decisions: quality must show, no CI is
    // asserted here (covered below), but gate stays on n_scored.
    store.record_decision({
        let mut r = ok_row("two0", now_ms(), "sess-two", "two-model", "SIMPLE", 0.02);
        r.turn_index = Some(1); r
    }).unwrap();
    store.record_decision({
        let mut r = ok_row("two1", now_ms(), "sess-two", "two-model", "SIMPLE", 0.02);
        r.turn_index = Some(2); r
    }).unwrap();
    store.flush().unwrap();
    q.record(&qrow("two0", "sess-two", 1, "two-model", now_ms(), 0.8)).unwrap();
    q.record(&qrow("two1", "sess-two", 2, "two-model", now_ms(), 0.6)).unwrap();

    let rows = quality_rollup(&store, &q, now_ms()).unwrap();
    let big = rows.iter().find(|r| r.model.as_deref() == Some("big-model")).expect("big row");
    assert_eq!(big.n_tasks, 150, "n_tasks stays all tasks (cost/task denominator)");
    assert_eq!(big.n_scored, 1);
    assert!(big.not_enough_data, "1 scored < 30 must gate even with 150 tasks");
    assert_eq!(big.quality_per_task, Some(0.9), "mean still shown, marked low-sample upstream");
    assert_eq!(big.quality_ci, None, "no CI from a single scored task (zero-width was the bug)");

    let two = rows.iter().find(|r| r.model.as_deref() == Some("two-model")).expect("two row");
    assert_eq!(two.n_scored, 2);
    assert!(two.not_enough_data);
    assert!(two.quality_ci.is_some(), "CI only when n_scored >= 2");
}

#[test]
fn fixes9_old_schema_db_migrates_and_old_version_rows_are_ignored_not_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    store.record_decision({
        let mut r = ok_row("old0", now_ms(), "sess-old", "old-model", "SIMPLE", 0.02);
        r.turn_index = Some(1); r
    }).unwrap();
    store.record_decision({
        let mut r = ok_row("new0", now_ms(), "sess-new", "new-model", "SIMPLE", 0.02);
        r.turn_index = Some(1); r
    }).unwrap();
    store.flush().unwrap();
    // Old-schema DB exactly as shipped before today: no scorer_version column.
    let qpath = dir.path().join("quality.sqlite");
    {
        let conn = rusqlite::Connection::open(&qpath).unwrap();
        conn.execute_batch(
            "CREATE TABLE quality_scores (request_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, turn_index INTEGER NOT NULL, router_key TEXT NOT NULL, model TEXT NOT NULL, tier TEXT NOT NULL, ts_ms INTEGER NOT NULL, judge_score REAL, signals_score REAL NOT NULL, combined_score REAL NOT NULL, signals_json TEXT NOT NULL);",
        ).unwrap();
        conn.execute(
            "INSERT INTO quality_scores (request_id, session_id, turn_index, router_key, model, tier, ts_ms, judge_score, signals_score, combined_score, signals_json) VALUES ('old0','sess-old',1,'auto','old-model','SIMPLE',?1,0.1,0.1,0.1,'{}')",
            [now_ms()],
        ).unwrap();
    }
    // Open through the owning store: migration must add the column, default old rows to v1.
    let q = QualityStore::open(qpath.clone()).unwrap();
    let cols = q.column_names().unwrap();
    assert!(cols.iter().any(|c| c == "scorer_version"), "migrated cols {cols:?}");
    q.record(&qrow("new0", "sess-new", 1, "new-model", now_ms(), 0.9)).unwrap();

    let rows = quality_rollup(&store, &q, now_ms()).unwrap();
    let old = rows.iter().find(|r| r.model.as_deref() == Some("old-model")).expect("old model still has a cost row");
    assert_eq!(old.n_tasks, 1);
    assert_eq!(old.n_scored, 0, "v1 garbage rows ignored");
    assert_eq!(old.quality_per_task, None);
    assert_eq!(old.quality_ci, None);
    assert!(old.not_enough_data);
    assert_eq!(old.cost_per_task, Some(0.02), "cost/task keeps using all tasks");
    let new = rows.iter().find(|r| r.model.as_deref() == Some("new-model")).expect("new row");
    assert_eq!(new.n_scored, 1);
    assert_eq!(new.quality_per_task, Some(0.9));
    assert!(q.normalized_model_rows().unwrap().iter().all(|r| r.scorer_version == SCORER_VERSION), "readers show current version only");
    assert!(q.rows_for_session("sess-old").unwrap().is_empty(), "session reader excludes old version");
    assert_eq!(q.count().unwrap(), 2, "old rows are kept, not deleted");
    let raw = rusqlite::Connection::open(&qpath).unwrap();
    let v: i64 = raw.query_row("SELECT scorer_version FROM quality_scores WHERE request_id='old0'", [], |r| r.get(0)).unwrap();
    assert_eq!(v, LEGACY_SCORER_VERSION);
}

#[test]
fn local_shim_judge_url_guard_rejects_cloud() {
    assert!(is_local_judge_url("http://192.168.2.11:8013/v1/systemone"));
    assert!(is_local_judge_url("http://127.0.0.1:8013/v1/systemone"));
    assert!(!is_local_judge_url("https://openrouter.ai/api/v1/decisions"));
    assert!(!is_local_judge_url("https://api.anthropic.com/v1"));
    assert!(!is_local_judge_url(""));
}
