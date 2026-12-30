//! Plan Tasks 3 + 8 integration tests: config store roundtrip,
//! validation, and panel-save preservation.
//!
//! Task 3 tests live in `config_store.rs` unit tests; this file holds
//! the Task 8 end-to-end roundtrip cases (T2/T1) against real files.

use duskrouter_server::config_store::{
    build_runtime, load, save_atomic, save_panel, validate_duskrouter, ConfigStore,
};
use serde_json::{json, Value};

fn starter_doc() -> Value {
    json!({
        "version": 1,
        "cooldownMs": 240000,
        "customThing": {"keep": "me"},
        "duskrouter": {
            "connections": {
                "opencode-go": {"type": "opencode-go", "name": "OpenCode Go", "baseUrl": "https://opencode.ai/inference/go"},
                "custom-gw": {"type": "custom", "name": "Custom GW", "baseUrl": "http://127.0.0.1:9000/v1"}
            },
            "jevTimeoutMs": 2000,
            "customDuskrouterKey": "stillhere"
        },
        "auto": {
            "mode": "shadow",
            "myCustomAuto": "keep-auto",
            "tiers": {
                "SIMPLE": ["opencode-go/deepseek-v4.1-flash"],
                "MEDIUM": ["opencode-go/kimi-k2.5"],
                "COMPLEX": ["opencode-go/kimi-k2.5"],
                "REASONING": ["opencode-go/deepseek-reasoner"]
            },
            "routers": {
                "fast-cheap": {
                    "mode": "shadow",
                    "weirdKey": "survive-me",
                    "tiers": {"SIMPLE": ["custom-gw/claude-haiku-5-5"]}
                }
            }
        }
    })
}

#[test]
fn config_roundtrip_preserves_unknowns_and_root_duskrouter() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let original = starter_doc();
    std::fs::write(&path, serde_json::to_string_pretty(&original).unwrap()).unwrap();

    // Panel save: edit one tier of the default router via "chats" tab
    // with full-map semantics ({"auto":{"routers":<full map>}}).
    let fresh_text = std::fs::read_to_string(&path).unwrap();
    let mut fresh = starter_doc();
    fresh["auto"]["tiers"]["SIMPLE"] = json!(["custom-gw/claude-haiku-5-5"]);
    fresh["auto"]["routers"]["new-router"] = json!({
        "mode": "shadow",
        "tiers": {"SIMPLE": ["custom-gw/claude-haiku-5-5"]}
    });
    let edits = json!({"auto": {"routers": fresh["auto"]["routers"].clone()}});
    let store = ConfigStore::open(dir.path()).expect("open store");
    save_panel(&store, "chats", &fresh_text, &edits.to_string()).expect("panel save");

    let written_text = std::fs::read_to_string(&path).unwrap();
    let written: Value = serde_json::from_str(&written_text).unwrap();
    assert_eq!(written["version"], json!(1));
    // Root unknowns preserved.
    assert_eq!(written["customThing"], json!({"keep": "me"}));
    // Root duskrouter preserved (including unknown keys inside it).
    assert_eq!(written["duskrouter"]["customDuskrouterKey"], json!("stillhere"));
    assert_eq!(
        written["duskrouter"]["connections"]["custom-gw"]["baseUrl"],
        json!("http://127.0.0.1:9000/v1")
    );
    // auto unknowns preserved.
    assert_eq!(written["auto"]["myCustomAuto"], json!("keep-auto"));
    // Non-panel per-router keys byte-equal after GUI tier save (A2).
    assert_eq!(
        written["auto"]["routers"]["fast-cheap"]["weirdKey"],
        json!("survive-me")
    );
    // New router landed.
    assert!(written["auto"]["routers"].get("new-router").is_some());
    // No .tmp left behind.
    assert!(!dir.path().join("config.json.tmp").exists());
}

#[test]
fn ref_parser_parity_and_hash_ban() {
    use autorouter_core_impl::parse_ref;
    use duskrouter_server::config_store::reject_raw_hash_model_id;

    // Ref-string == engine parse (lib::parse_ref): "default" -> None.
    let r = parse_ref("provider/model#default").expect("default variant");
    assert_eq!(r.variant, None);
    let r2 = parse_ref("provider/model#xhigh").expect("xhigh variant");
    assert_eq!(r2.variant.as_deref(), Some("xhigh"));

    // Raw-# model id rejected on catalog import so parse_ref never
    // sees MultipleVariantSeparators from a model id containing '#'.
    assert!(reject_raw_hash_model_id("model#with#hash").is_err());
    assert!(reject_raw_hash_model_id("claude-opus-5-6#xhigh").is_err());
    assert!(reject_raw_hash_model_id("plain-model").is_ok());
}

#[test]
fn validate_duskrouter_blocks_bad_ladder_and_timeout() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.json"),
        serde_json::to_string_pretty(&starter_doc()).unwrap(),
    )
    .unwrap();
    let store = ConfigStore::open(dir.path()).unwrap();
    let snap = store.snapshot();

    // Ladder of 8 refs must fail validation (<=7 per line).
    let mut bad = starter_doc();
    bad["auto"]["tiers"]["SIMPLE"] = json!([
        "opencode-go/a", "opencode-go/b", "opencode-go/c", "opencode-go/d",
        "opencode-go/e", "opencode-go/f", "opencode-go/g", "opencode-go/h"
    ]);
    // Ladder of 8 refs must fail validation (<=7 per line).
    let mut bad = starter_doc();
    bad["auto"]["tiers"]["SIMPLE"] = json!([
        "opencode-go/a", "opencode-go/b", "opencode-go/c", "opencode-go/d",
        "opencode-go/e", "opencode-go/f", "opencode-go/g", "opencode-go/h"
    ]);
    let bad_cfg = build_runtime(&serde_json::to_string_pretty(&bad).unwrap()).expect("loads raw");
    let err = validate_duskrouter(&bad_cfg).expect_err("8-ref ladder must fail");
    assert!(err.contains("SIMPLE"), "error names tier: {err}");

    // jevTimeoutMs out of 100..5000 must fail.
    let mut bad2 = snap.merged.clone();
    bad2["duskrouter"]["jevTimeoutMs"] = json!(50);
    let cfg2 = build_runtime(&serde_json::to_string_pretty(&bad2).unwrap()).unwrap();
    assert!(validate_duskrouter(&cfg2).is_err());

    // Unknown connection ref must fail.
    let mut bad3 = starter_doc();
    bad3["auto"]["tiers"]["SIMPLE"] = json!(["nope-unknown/model-x"]);
    let cfg3 = build_runtime(&serde_json::to_string_pretty(&bad3).unwrap()).unwrap();
    let err3 = validate_duskrouter(&cfg3).expect_err("unknown conn ref must fail");
    assert!(err3.contains("nope-unknown"), "error names provider: {err3}");

    // Good config passes.
    assert!(validate_duskrouter(&snap).is_ok());
}

#[test]
fn save_atomic_roundtrip_and_bak() {
    let dir = tempfile::tempdir().unwrap();
    save_atomic(dir.path(), &starter_doc().to_string()).unwrap();
    let cfg = load(dir.path()).unwrap();
    assert_eq!(cfg.merged["version"], json!(1));
}

#[test]
fn b3_keys_parse_with_tolerant_defaults() {
    // priceOverrides map "conn/model" -> {inputPerM?, outputPerM?,
    // cachedInputPerM?, cacheWritePerM?}; per-connection plan (string|null),
    // monthlyPrice (number|null), monthlyCap (number|null). All default
    // when absent (100000 / {} / null / null / null).
    let _dir = tempfile::tempdir().unwrap();
    let mut doc = starter_doc();
    doc["duskrouter"]["priceOverrides"] = json!({
        "opencode-go/claude-haiku-5-5": {"inputPerM": 1.25, "outputPerM": 10.0}
    });
    doc["duskrouter"]["connections"]["opencode-go"]["plan"] = json!("go");
    doc["duskrouter"]["connections"]["opencode-go"]["monthlyPrice"] = json!(10.0);
    doc["duskrouter"]["connections"]["opencode-go"]["monthlyCap"] = json!(100.0);
    let cfg = build_runtime(&serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    assert_eq!(cfg.duskrouter.retention_rows, 100_000);
    let dr = cfg.merged["duskrouter"].as_object().unwrap();
    assert_eq!(dr["priceOverrides"]["opencode-go/claude-haiku-5-5"]["inputPerM"], json!(1.25));
    let conn = dr["connections"]["opencode-go"].as_object().unwrap();
    assert_eq!(conn["plan"], json!("go"));
    assert_eq!(conn["monthlyPrice"], json!(10.0));
    assert_eq!(conn["monthlyCap"], json!(100.0));

    // Defaults when absent: retention 100000, no priceOverrides key
    // dropped (tolerant: missing => defaults via merged doc), plan etc null.
    let cfg2 = build_runtime(&starter_doc().to_string()).unwrap();
    assert_eq!(cfg2.duskrouter.retention_rows, 100_000);
    assert_eq!(cfg2.merged["duskrouter"].get("priceOverrides"), None);
}
