//! Records re-review round 2: sessionless episodes each get a
//! unique rollup key (no first-wins drop), the seen-request set is
//! bounded, actual cost folds only inside the dedupe branch, and
//! non-stream Responses finishes settle (E1).
use duskrouter_server::sessions::SessionMeta;
use duskrouter_server::store::{Store, TaskRollupRow};
use serde_json::json;

fn meta_with_pending(list: f64) -> SessionMeta {
    let mut m = SessionMeta::default();
    m.turn_index = 1;
    assert!(m.note_episode_request_id(Some("req-1")));
    m.note_episode_request(
        Some("custom-gw"), Some("m0"), None, Some("MEDIUM"), Some("auto"),
        false, None, Some("ok"), None, 1, 0, 0, 100, 10,
        Some(list), None, false, Some("router"), Some(1.0),
    );
    m
}

#[test]
fn sessionless_keys_are_unique_per_episode() {
    // C2: two sessionless closes must produce two distinct rollup
    // rows, not one shared ("sessionless", 0) key that drops #2.
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    for req in ["req-a", "req-b"] {
        let m = meta_with_pending(0.10);
        let mut row = m.pending_rollup("sessionless", 1_800_000_000_000).expect("row");
        m.stamp_sessionless_close(&mut row, req, 1_800_000_000_000, 0);
        assert!(row.session_id.starts_with(&format!("sessionless:{req}-")), "key carries request id + time/seq: {}", row.session_id);
        assert_eq!(row.turn_index, 0);
        store.record_task_rollup(row).unwrap();
    }
    // Both rows landed under distinct keys.
    let n: i64 = store.with_read(|c| Ok(c.query_row("SELECT COUNT(*) FROM task_rollups", [], |r| r.get(0))?)).unwrap();
    assert_eq!(n, 2, "both sessionless episodes recorded");
}

#[test]
fn seen_request_ids_bounded_ring() {
    // C2 bound: the seen set never grows past the ring cap.
    let mut m = SessionMeta::default();
    for i in 0..3_000 {
        let id = format!("req-{i}");
        assert!(m.note_episode_request_id(Some(&id)));
    }
    assert!(m.pending_seen_request_ids.len() <= 500, "bounded: {}", m.pending_seen_request_ids.len());
    // Evicted ids may fold again (bounded memory trade-off), live
    // ids still dedupe.
    assert!(!m.note_episode_request_id(Some("req-2999")), "recent id still deduped");
}

#[test]
fn actual_cost_only_inside_dedupe_branch() {
    // C3 ordering proof at the SessionMeta seam: the production
    // path checks note_episode_request_id BEFORE any actual fold,
    // so an exact re-fold contributes no extra actual sum. Here we
    // assert the dedupe predicate itself gates the second fold.
    let mut m = meta_with_pending(0.50);
    m.note_pending_actual(Some(0.10));
    assert!(!m.note_episode_request_id(Some("req-1")), "exact re-fold deduped");
    let row = m.pending_rollup("s1", 1_800_000_000_000).expect("row");
    assert_eq!(row.actual_cost_usd, Some(0.10), "actual counted once: {row:?}");
    assert_eq!(row.list_cost_usd, Some(0.50));
}

#[test]
fn sessionless_same_body_twice_gets_two_rollups() {
    // r2-1: two DISTINCT headerless episodes with identical body hash
    // to the same request_id. The close key must still differ per
    // episode (closed_ms/seq), or the second rollup drops (PK).
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let same = "3cafae9ddeadbeefcafe000000000000";
    for i in 0..2 {
        let mut m = meta_with_pending(0.10);
        let closed = 1_800_000_000_000 + i * 1000;
        let mut row = m.pending_rollup("sessionless", closed).expect("row");
        // stamp only keys on real closes (proxy passes now+seq).
        m.stamp_sessionless_close(&mut row, same, closed, i as u64);
        store.record_task_rollup(row).unwrap();
    }
    let n: i64 = store
        .with_read(|c| {
            Ok(c.query_row("SELECT COUNT(*) FROM task_rollups", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(n, 2, "identical-body sessionless episodes must both record");
}

#[test]
fn non_stream_responses_completed_settles() {
    // E1: a non-stream Responses body carries status/finish under
    // /status + /output, not /choices — the finish reader must map
    // it so should_turn_settle fires.
    let body = json!({
        "id": "resp_1", "object": "response", "status": "completed",
        "output": [{"type": "message", "content": [{"type": "output_text", "text": "hi"}]}],
        "usage": {"input_tokens": 10, "output_tokens": 5}
    });
    let fr = duskrouter_server::upstream::finish_reason_of(&body, duskrouter_server::upstream::Dialect::Responses);
    assert_eq!(fr.as_deref(), Some("completed"), "Responses status maps to finish: {body}");
    assert!(duskrouter_server::pipeline::should_turn_settle(fr.as_deref().unwrap_or(""), false));
    let chat = json!({"choices": [{"finish_reason": "stop"}]});
    assert_eq!(duskrouter_server::upstream::finish_reason_of(&chat, duskrouter_server::upstream::Dialect::OpenAiChat).as_deref(), Some("stop"));
}

#[test]
fn non_stream_responses_error_output_does_not_settle() {
    // r2-2: status=error/in_progress with output must NOT read as
    // completed. Only a successful completed response settles.
    for (status, extra) in [
        ("error", json!({})),
        ("in_progress", json!({})),
        ("queued", json!({})),
        ("", json!({"error": {"message": "boom"}})),
    ] {
        let mut body = json!({
            "id": "resp_e", "object": "response", "status": status,
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "partial"}]}]
        });
        if let Some(o) = body.as_object_mut() {
            for (k, v) in extra.as_object().cloned().unwrap_or_default() {
                o.insert(k, v);
            }
        }
        if status.is_empty() {
            body.as_object_mut().unwrap().remove("status");
        }
        let fr = duskrouter_server::upstream::finish_reason_of(
            &body,
            duskrouter_server::upstream::Dialect::Responses,
        );
        assert_eq!(fr, None, "status={status:?} with output must not settle: {body}");
        assert!(!duskrouter_server::pipeline::should_turn_settle(
            fr.as_deref().unwrap_or(""),
            false
        ));
    }
    // Incomplete still maps (length), without settling as completed.
    let inc = json!({"status": "incomplete", "output": [{"type": "message"}]});
    assert_eq!(
        duskrouter_server::upstream::finish_reason_of(
            &inc,
            duskrouter_server::upstream::Dialect::Responses
        )
        .as_deref(),
        Some("length")
    );
}
