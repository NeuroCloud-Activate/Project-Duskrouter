use autorouter_core_impl::merged_config::{
    export_auto_block, migrate_auto_block, parse_merged_config,
};
use serde_json::{json, Value};

fn auto_fixture() -> Value {
    json!({
        "mode": "shadow",
        "endpoint": {"url": "http://127.0.0.1:9", "model": "jev-model"},
        "tiers": {
            "SIMPLE": ["prov/simple-0"],
            "MEDIUM": ["prov/medium-0"],
            "COMPLEX": ["prov/complex-0"],
            "REASONING": ["prov/reason-0"]
        },
        "routers": {"Deep Work": {"mode": "shadow"}},
        "struggleThreshold": 0.35,
        "escalationCap": 1,
        "ttlTable": {"defaultMs": 300000},
        "rule": "choice",
        "complexFloor": 0.4,
        "cumThreshold": 0.8,
        "shareGroups": {},
        "cooldownMs": 240000
    })
}

#[test]
fn unknown_top_level_keys_survive_parse_merged_round_trip() {
    let raw = json!({
        "version": 1,
        "routes": {"implementer": ["prov/a", "prov/b"]},
        "errorPatterns": ["boom"],
        "disableAutomaticFallback": true,
        "futureSetting": {"x": 1, "nested": [true, null]},
        "legacyKey": "keep-me"
    })
    .to_string();
    let out = parse_merged_config(&raw).expect("parse_merged_config");
    assert_eq!(out["futureSetting"], json!({"x": 1, "nested": [true, null]}));
    assert_eq!(out["legacyKey"], json!("keep-me"));
    assert_eq!(out["routes"], json!({"implementer": ["prov/a", "prov/b"]}));
    assert_eq!(out["errorPatterns"], json!(["boom"]));
    assert_eq!(out["disableAutomaticFallback"], json!(true));
}

#[test]
fn unknown_router_keys_survive_parse_merged_round_trip() {
    let raw = json!({
        "version": 1,
        "auto": {
            "mode": "shadow",
            "unknownAuto": "keep-auto",
            "routers": {
                "lead": {"mode": "shadow", "unknownField": "keepme-456", "unknownNested": {"keep": "nested-1"}, "tiers": {"SIMPLE": ["prov/simple-0"]}},
                "other": {"mode": "shadow", "unknownOther": "keep-other-field", "tiers": {"SIMPLE": ["prov/simple-0"]}}
            }
        }
    })
    .to_string();
    let out = parse_merged_config(&raw).expect("parse_merged_config");
    assert_eq!(out["auto"]["unknownAuto"], json!("keep-auto"), "auto-level unknown survives");
    assert_eq!(out["auto"]["routers"]["lead"]["unknownField"], json!("keepme-456"), "lead unknown survives");
    assert_eq!(out["auto"]["routers"]["lead"]["unknownNested"], json!({"keep": "nested-1"}));
    assert_eq!(out["auto"]["routers"]["other"]["unknownOther"], json!("keep-other-field"), "other router unknown survives");
    // Re-parse the normalized output: unknowns must be stable, not one-shot.
    let out2 = parse_merged_config(&out.to_string()).expect("reparse");
    assert_eq!(out2["auto"]["routers"]["lead"]["unknownField"], json!("keepme-456"));
    assert_eq!(out2["auto"]["routers"]["other"]["unknownOther"], json!("keep-other-field"));
}

#[test]
fn duplicate_cooldown_collapses_to_single_240000() {
    let out = parse_merged_config(r#"{"version":1,"cooldownMs":360000,"cooldownMs":240000}"#)
        .expect("parse_merged_config");
    assert_eq!(out["cooldownMs"], json!(240000));
    assert_eq!(out.to_string().matches("\"cooldownMs\"").count(), 1);

    // A single stale selector value is superseded by the merged 240000 too.
    let out = parse_merged_config(r#"{"version":1,"cooldownMs":360000}"#)
        .expect("parse_merged_config");
    assert_eq!(out["cooldownMs"], json!(240000));
}

#[test]
fn version_string_int_and_missing_all_coerce_to_integer_1() {
    for raw in [r#"{"version":"1"}"#, r#"{"version":1}"#, r#"{}"#] {
        let out = parse_merged_config(raw).expect("parse_merged_config");
        assert_eq!(out["version"], json!(1), "raw={raw}");
        assert_eq!(out["version"].as_i64(), Some(1), "raw={raw}");
    }
}

#[test]
fn parse_merged_normalizes_auto_block_and_preserves_its_unknowns() {
    let raw = json!({
        "version": "1",
        "auto": {
            "mode": "SHADOW",
            "tiers": {"simple": ["prov/m"]},
            "planScale": "garbage",
            "kind": "weird"
        }
    })
    .to_string();
    let out = parse_merged_config(&raw).expect("parse_merged_config");
    assert_eq!(out["auto"]["mode"], json!("shadow"));
    assert_eq!(
        out["auto"]["tiers"]["SIMPLE"][0],
        json!({"provider": "prov", "model": "m"})
    );
    assert_eq!(out["auto"]["struggleThreshold"], json!(0.35));
    assert_eq!(out["auto"]["cooldownMs"], json!(240000));
    // Unknown keys inside the auto block survive normalization untouched.
    assert_eq!(out["auto"]["planScale"], json!("garbage"));
    assert_eq!(out["auto"]["kind"], json!("weird"));
}

#[test]
fn migrate_without_auto_inserts_field_for_field_and_collapses_cooldown() {
    let doc = json!({
        "version": "1",
        "routes": {"implementer": ["prov/a"]},
        "errorPatterns": ["boom"],
        "cooldownMs": 360000,
        "unknownKey": 7
    })
    .to_string();
    let auto = auto_fixture();
    let migrated = migrate_auto_block(&doc, &auto.to_string()).expect("migrate_auto_block");
    let v: Value = serde_json::from_str(&migrated).unwrap();
    assert_eq!(v["auto"], auto);
    assert_eq!(v["auto"]["mode"], json!("shadow"));
    assert_eq!(v["routes"], json!({"implementer": ["prov/a"]}));
    assert_eq!(v["unknownKey"], json!(7));
    assert_eq!(v["cooldownMs"], json!(240000));
    assert_eq!(v["version"], json!(1));
}

#[test]
fn migrate_output_is_pretty_two_space_no_bom() {
    let migrated = migrate_auto_block("{}", &auto_fixture().to_string())
        .expect("migrate_auto_block");
    assert!(!migrated.starts_with('\u{FEFF}'));
    let second_line = migrated.lines().nth(1).expect("pretty second line");
    assert!(second_line.starts_with("  \""), "line={second_line:?}");
}

#[test]
fn migrate_with_existing_auto_returns_doc_unchanged_byte_identical() {
    let doc = r#"{"version":1,"auto":{},"routes":{}}"#.to_string();
    let out = migrate_auto_block(&doc, &auto_fixture().to_string())
        .expect("migrate_auto_block");
    assert_eq!(out, doc);

    // Detect-on-rerun: a second migration never overwrites the first,
    // even when handed a different auto block.
    let doc = json!({"version": 1, "routes": {}}).to_string();
    let first = migrate_auto_block(&doc, &auto_fixture().to_string()).expect("first migrate");
    let second = migrate_auto_block(&first, r#"{"mode":"enforce"}"#).expect("second migrate");
    assert_eq!(second, first);
}

#[test]
fn export_after_migrate_deep_equals_original_auto() {
    let doc = json!({"version": 1, "routes": {"explorer": ["prov/x"]}}).to_string();
    let auto = auto_fixture();
    let migrated = migrate_auto_block(&doc, &auto.to_string()).expect("migrate_auto_block");
    let exported = export_auto_block(&migrated).expect("export_auto_block");
    assert_eq!(exported, auto);
}

#[test]
fn export_without_auto_errors() {
    assert!(export_auto_block(r#"{"version":1,"routes":{}}"#).is_err());
}

#[test]
fn unparsable_and_non_object_inputs_error() {
    assert!(parse_merged_config("not json").is_err());
    assert!(parse_merged_config("[1,2]").is_err());
    assert!(parse_merged_config(r#"{"auto":"nope"}"#).is_err());
    assert!(migrate_auto_block("not json", "{}").is_err());
    assert!(migrate_auto_block("[1]", "{}").is_err());
    assert!(migrate_auto_block("{}", "not json").is_err());
    assert!(migrate_auto_block("{}", r#""nope""#).is_err());
    assert!(export_auto_block("not json").is_err());
    assert!(export_auto_block("[1,2]").is_err());
}
