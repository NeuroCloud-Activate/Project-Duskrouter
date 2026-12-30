use autorouter_core_impl::panel_save::{merge_panel_save, save_allowance};
use serde_json::{json, Value};

fn fresh_merged() -> Value {
    json!({
        "version": 1,
        "cooldownMs": 300000,
        "errorPatterns": ["rate limit"],
        "routes": {"explorer": ["prov-a/model-a#max"]},
        "shareGroups": {"explorer": [["prov-a/model-a#max", "prov-b/model-b#max"]]},
        "auto": {
            "mode": "shadow",
            "endpoint": {"url": "http://x", "model": "m", "extraEp": 1},
            "tiers": {"MEDIUM": ["prov-a/model-a"]},
            "customAuto": 7
        },
        "unknownTop": {"keep": true}
    })
}

#[test]
fn chats_save_preserves_subagents_section_and_unknown_keys() {
    let fresh = fresh_merged();
    let edits = json!({"auto": {"mode": "enforce", "tiers": {"MEDIUM": ["prov-b/model-b"]}}}).to_string();
    let out = merge_panel_save("chats", &fresh.to_string(), &edits).unwrap();
    // subagents section + unknowns value-identical
    assert_eq!(out["routes"], fresh["routes"]);
    assert_eq!(out["errorPatterns"], fresh["errorPatterns"]);
    assert_eq!(out["shareGroups"], fresh["shareGroups"]);
    assert_eq!(out["cooldownMs"], json!(240000)); // A3: chats save pins top-level cooldownMs
    assert_eq!(out["unknownTop"], fresh["unknownTop"]);
    // edited auto fields merged field-by-field
    assert_eq!(out["auto"]["mode"], json!("enforce"));
    assert_eq!(out["auto"]["tiers"], json!({"MEDIUM": ["prov-b/model-b"]}));
    assert_eq!(out["auto"]["endpoint"], fresh["auto"]["endpoint"]);
    assert_eq!(out["auto"]["customAuto"], json!(7));
}

#[test]
fn chats_save_preserves_named_router_extras_and_pins_top_level() {
    // A2 Probe P-d at core level + A3 top-level pin.
    let fresh = json!({
        "version": 7, "cooldownMs": 300000, "unknownTop": "keep",
        "routes": {"explorer": ["a/b"]},
        "auto": {"mode": "shadow", "tiers": {"SIMPLE": ["a/b"]}, "routers": {
            "r1": {"name": "R1", "escalationCap": 3, "ttlTable": {"defaultMs": 7}, "cooldownMs": 111, "mysteryRouter": 1, "tiers": {"SIMPLE": ["a/b"]}},
            "gone": {"name": "Gone", "escalationCap": 2, "tiers": {"SIMPLE": ["a/b"]}}
        }}
    });
    let edits = json!({"auto": {"mode": "enforce", "routers": {
        "r1": {"name": "R1", "tiers": {"SIMPLE": ["b/2"]}}
    }}}).to_string();
    let out = merge_panel_save("chats", &fresh.to_string(), &edits).unwrap();
    let r1 = &out["auto"]["routers"]["r1"];
    assert_eq!(r1["escalationCap"], json!(3), "r1={r1}");
    assert_eq!(r1["ttlTable"], json!({"defaultMs": 7}));
    assert_eq!(r1["cooldownMs"], json!(111));
    assert_eq!(r1["mysteryRouter"], json!(1));
    assert_eq!(r1["tiers"], json!({"SIMPLE": ["b/2"]}));
    assert!(out["auto"]["routers"].get("gone").is_none(), "deleted router must stay deleted");
    assert_eq!(out["version"], json!(1));
    assert_eq!(out["cooldownMs"], json!(240000));
    assert_eq!(out["unknownTop"], json!("keep"));
}

#[test]
fn chats_flat_edits_merge_into_auto_and_never_touch_subagents_keys() {
    let fresh = fresh_merged();
    let edits = json!({"mode": "enforce", "routes": {"explorer": ["evil/model"]}}).to_string();
    let out = merge_panel_save("chats", &fresh.to_string(), &edits).unwrap();
    assert_eq!(out["auto"]["mode"], json!("enforce"));
    assert_eq!(out["routes"], fresh["routes"]);
}

#[test]
fn subagents_save_preserves_auto_block_and_coerces_version() {
    let fresh = fresh_merged();
    let edits = json!({
        "routes": {"explorer": ["prov-c/model-c"]},
        "cooldownMs": 240000,
        "version": "1",
        "auto": {"mode": "enforce"}
    })
    .to_string();
    let out = merge_panel_save("subagents", &fresh.to_string(), &edits).unwrap();
    assert_eq!(out["auto"], fresh["auto"]); // auto block verbatim, edits to it ignored
    assert_eq!(out["routes"], json!({"explorer": ["prov-c/model-c"]}));
    assert_eq!(out["cooldownMs"], json!(240000));
    assert_eq!(out["version"].as_i64(), Some(1)); // string "1" coerced to int
    assert_eq!(out["unknownTop"], fresh["unknownTop"]);
}

#[test]
fn allowance_tab_preserves_usage_and_drops_bad_plan_scale() {
    let fresh = json!({
        "providers": {"prov-a": {"planScale": 2, "kind": "paid", "extra": 1}},
        "usage": {"prov-a": {"tightestRemaining": 0.5, "status": "ok"}},
        "otherTop": 3
    });
    let edits = json!({
        "prov-a": {"planScale": "2.5", "kind": "paid"},
        "prov-b": {"planScale": 0, "kind": "free", "planLabel": "  plus "}
    })
    .to_string();
    let out = merge_panel_save("allowance", &fresh.to_string(), &edits).unwrap();
    assert_eq!(out["usage"], fresh["usage"]);
    assert_eq!(out["otherTop"], json!(3));
    assert_eq!(out["providers"]["prov-a"]["planScale"], json!(2.5)); // numeric string coerced
    assert_eq!(out["providers"]["prov-a"]["extra"], json!(1)); // existing per-provider extra survives
    assert_eq!(out["providers"]["prov-b"]["kind"], json!("free"));
    assert_eq!(out["providers"]["prov-b"]["planLabel"], json!("plus"));
    assert!(out["providers"]["prov-b"].get("planScale").is_none()); // non-positive dropped
}

#[test]
fn allowance_tab_empty_providers_deletes_key() {
    let fresh = json!({"providers": {"prov-a": {"kind": "free"}}, "usage": {"prov-a": {"status": "ok"}}});
    let out = merge_panel_save("allowance", &fresh.to_string(), "{\"providers\": {}}").unwrap();
    assert!(out.get("providers").is_none());
    assert_eq!(out["usage"], fresh["usage"]);
}

#[test]
fn unparsable_fresh_or_edits_is_error() {
    assert!(merge_panel_save("chats", "{bad", "{}").is_err());
    assert!(merge_panel_save("chats", "[1,2]", "{}").is_err());
    assert!(merge_panel_save("subagents", "{}", "{bad").is_err());
    assert!(merge_panel_save("nope", "{}", "{}").is_err());
    assert!(merge_panel_save("subagents", "{}", "{\"cooldownMs\": \"soon\"}").is_err());
    assert!(merge_panel_save("subagents", "{}", "{\"version\": 2}").is_err());
}

#[test]
fn save_allowance_only_named_provider_changes() {
    let doc = json!({
        "providers": {
            "prov-a": {"planScale": 2, "kind": "paid", "extra": 9},
            "prov-b": {"kind": "free"}
        },
        "usage": {"prov-a": {"x": 1}},
        "unknownTop": 5
    });
    let out = save_allowance(&doc, "prov-a", &json!({"planScale": 3})).unwrap();
    assert_eq!(out["providers"]["prov-a"]["planScale"], json!(3));
    assert_eq!(out["providers"]["prov-a"]["kind"], json!("paid")); // absent field preserved (partial update)
    assert_eq!(out["providers"]["prov-a"]["extra"], json!(9)); // per-provider extra preserved
    assert_eq!(out["providers"]["prov-b"], doc["providers"]["prov-b"]);
    assert_eq!(out["usage"], doc["usage"]);
    assert_eq!(out["unknownTop"], json!(5));
}

#[test]
fn save_allowance_plan_scale_coercion_and_drop() {
    let doc = json!({"providers": {"prov-a": {"planScale": 2, "kind": "paid"}}, "usage": {}});
    let out = save_allowance(&doc, "prov-a", &json!({"planScale": 0})).unwrap();
    assert!(out["providers"]["prov-a"].get("planScale").is_none());
    assert_eq!(out["providers"]["prov-a"]["kind"], json!("paid"));
    let out = save_allowance(&doc, "prov-a", &json!({"planScale": "abc"})).unwrap();
    assert!(out["providers"]["prov-a"].get("planScale").is_none());
    let out = save_allowance(&doc, "prov-a", &json!({"planScale": -1.5})).unwrap();
    assert!(out["providers"]["prov-a"].get("planScale").is_none());
    let out = save_allowance(&doc, "prov-a", &json!({"planScale": "1.5"})).unwrap();
    assert_eq!(out["providers"]["prov-a"]["planScale"], json!(1.5));
}

#[test]
fn plan_survives_panel_saves() {
    // Partial save: edits without `plan` keep the stored plan.
    let doc = json!({"providers": {"opencode-go": {"plan": "go-plus", "planScale": 4}}, "usage": {"opencode-go": {"status": "ok"}}});
    let out = save_allowance(&doc, "opencode-go", &json!({"planScale": 2})).unwrap();
    assert_eq!(out["providers"]["opencode-go"]["plan"], json!("go-plus"));
    assert_eq!(out["providers"]["opencode-go"]["planScale"], json!(2));
    // Allowance-tab full replace: an entry without `plan` keeps the fresh plan.
    let fresh = doc.to_string();
    let edits = json!({"providers": {"opencode-go": {"planScale": 4}}}).to_string();
    let out = merge_panel_save("allowance", &fresh, &edits).unwrap();
    assert_eq!(out["providers"]["opencode-go"]["plan"], json!("go-plus"));
    // An explicit plan edit wins.
    let out = save_allowance(&doc, "opencode-go", &json!({"plan": "go-teams"})).unwrap();
    assert_eq!(out["providers"]["opencode-go"]["plan"], json!("go-teams"));
    // Clearing to "Not set" (blank, null, or the label) removes the plan.
    for clear in [json!(""), json!(null), json!("Not set")] {
        let out = save_allowance(&doc, "opencode-go", &json!({"plan": clear})).unwrap();
        assert!(out["providers"]["opencode-go"].get("plan").is_none(), "clear={clear}");
    }
    // Unrecognised hand-written values pass through verbatim (never
    // rejected or dropped); the router treats them like no plan.
    let out = save_allowance(&doc, "opencode-go", &json!({"plan": "enterprise"})).unwrap();
    assert_eq!(out["providers"]["opencode-go"]["plan"], json!("enterprise"));
    let out = save_allowance(&doc, "opencode-go", &json!({"plan": 4})).unwrap();
    assert_eq!(out["providers"]["opencode-go"]["plan"], json!(4));
    // A recognised value with hand-written casing also passes verbatim.
    let out = save_allowance(&doc, "opencode-go", &json!({"plan": "Go-Plus"})).unwrap();
    assert_eq!(out["providers"]["opencode-go"]["plan"], json!("Go-Plus"));
}

#[test]
fn save_allowance_new_provider_and_invalid_kind() {
    let doc = json!({"providers": {"prov-b": {"kind": "free"}}, "usage": {"prov-b": {"status": "ok"}}});
    let out = save_allowance(&doc, "prov-new", &json!({"kind": "free", "planLabel": " hi "})).unwrap();
    assert_eq!(out["providers"]["prov-new"], json!({"kind": "free", "planLabel": "hi"}));
    assert_eq!(out["providers"]["prov-b"], doc["providers"]["prov-b"]);
    assert_eq!(out["usage"], doc["usage"]);
    assert!(save_allowance(&doc, "prov-b", &json!({"kind": "bogus"})).is_err());
    assert!(save_allowance(&doc, "bad id", &json!({"kind": "free"})).is_err());
    assert!(save_allowance(&json!([1]), "prov-b", &json!({"kind": "free"})).is_err());
}
