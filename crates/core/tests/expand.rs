use autorouter_core_impl::expand::expand_go_accounts;
use serde_json::{json, Value};

fn twins() -> Vec<String> {
    vec![
        "opencode-go/deepseek-v4.1-flash".to_string(),
        "opencode-go-a2/deepseek-v4.1-flash".to_string(),
    ]
}

#[test]
fn adds_twin_after_go_line_and_groups_it() {
    let doc = json!({
        "version": 1,
        "routes": {"implementer": ["opencode-go/deepseek-v4.1-flash", "p1/other"]},
        "shareGroups": {},
        "auto": {}
    });
    let out = expand_go_accounts(&doc, &twins());
    assert_eq!(
        out["routes"]["implementer"],
        json!(["opencode-go/deepseek-v4.1-flash", "opencode-go-a2/deepseek-v4.1-flash", "p1/other"])
    );
    assert_eq!(
        out["shareGroups"]["implementer"],
        json!([["opencode-go/deepseek-v4.1-flash", "opencode-go-a2/deepseek-v4.1-flash"]])
    );
}

#[test]
fn keeps_variant() {
    let doc = json!({
        "routes": {"implementer": ["opencode-go/deepseek-v4.1-flash#high"]},
        "shareGroups": {}
    });
    // Active refs match ignoring variant: the a2 entry carries a different
    // variant and still counts as the same model on the other account.
    let active = vec![
        "opencode-go/deepseek-v4.1-flash#low".to_string(),
        "opencode-go-a2/deepseek-v4.1-flash#low".to_string(),
    ];
    let out = expand_go_accounts(&doc, &active);
    assert_eq!(
        out["routes"]["implementer"],
        json!(["opencode-go/deepseek-v4.1-flash#high", "opencode-go-a2/deepseek-v4.1-flash#high"])
    );
    assert_eq!(
        out["shareGroups"]["implementer"],
        json!([["opencode-go/deepseek-v4.1-flash#high", "opencode-go-a2/deepseek-v4.1-flash#high"]])
    );
}

#[test]
fn no_twin_without_active_ref() {
    let doc = json!({
        "routes": {"implementer": ["opencode-go/deepseek-v4.1-flash", "p1/other"]},
        "shareGroups": {}
    });
    let only_self = vec!["opencode-go/deepseek-v4.1-flash".to_string()];
    assert_eq!(expand_go_accounts(&doc, &only_self), doc);
    assert_eq!(expand_go_accounts(&doc, &[]), doc);
}

#[test]
fn switch_false_is_identity() {
    let doc = json!({
        "routes": {"implementer": ["opencode-go/deepseek-v4.1-flash"]},
        "shareGroups": {},
        "auto": {"shareGoAccounts": false, "tiers": {"MEDIUM": ["opencode-go/deepseek-v4.1-flash"]}}
    });
    assert_eq!(expand_go_accounts(&doc, &twins()), doc);
    // Auto-only shape: the switch sits at the top level of the block.
    let auto_only = json!({
        "shareGoAccounts": false,
        "tiers": {"MEDIUM": ["opencode-go/deepseek-v4.1-flash"]}
    });
    assert_eq!(expand_go_accounts(&auto_only, &twins()), auto_only);
}

#[test]
fn absent_switch_is_on() {
    let doc = json!({
        "routes": {"implementer": ["opencode-go/deepseek-v4.1-flash"]},
        "shareGroups": {},
        "auto": {"mode": "shadow"}
    });
    let out = expand_go_accounts(&doc, &twins());
    assert_eq!(
        out["routes"]["implementer"],
        json!(["opencode-go/deepseek-v4.1-flash", "opencode-go-a2/deepseek-v4.1-flash"])
    );
    // Auto-only shape without the switch expands too.
    let auto_only = json!({"tiers": {"MEDIUM": ["opencode-go/deepseek-v4.1-flash"]}});
    let out = expand_go_accounts(&auto_only, &twins());
    assert_eq!(
        out["tiers"]["MEDIUM"],
        json!(["opencode-go/deepseek-v4.1-flash", "opencode-go-a2/deepseek-v4.1-flash"])
    );
}

#[test]
fn does_not_duplicate_or_regroup_listed_ref() {
    let doc = json!({
        "routes": {"implementer": ["opencode-go/deepseek-v4.1-flash", "opencode-go-a2/deepseek-v4.1-flash", "p1/other"]},
        "shareGroups": {"implementer": [["opencode-go-a2/deepseek-v4.1-flash", "p1/other"]]},
        "auto": {}
    });
    assert_eq!(expand_go_accounts(&doc, &twins()), doc);
}

#[test]
fn extends_existing_group() {
    let doc = json!({
        "routes": {"implementer": ["p0/first", "opencode-go/deepseek-v4.1-flash"]},
        "shareGroups": {"implementer": [["opencode-go/deepseek-v4.1-flash", "p0/first"]]}
    });
    let out = expand_go_accounts(&doc, &twins());
    assert_eq!(
        out["routes"]["implementer"],
        json!(["p0/first", "opencode-go/deepseek-v4.1-flash", "opencode-go-a2/deepseek-v4.1-flash"])
    );
    assert_eq!(
        out["shareGroups"]["implementer"],
        json!([["opencode-go/deepseek-v4.1-flash", "p0/first", "opencode-go-a2/deepseek-v4.1-flash"]])
    );
}

#[test]
fn expands_tiers_and_named_routers() {
    let active = twins();
    let doc = json!({
        "auto": {
            "tiers": {
                "MEDIUM": ["opencode-go/deepseek-v4.1-flash"],
                "COMPLEX": [{"provider": "opencode-go", "model": "deepseek-v4.1-flash", "variant": "high"}]
            },
            "routers": {
                "Deep Work": {"tiers": {"SIMPLE": ["opencode-go/deepseek-v4.1-flash"]}}
            }
        }
    });
    let out = expand_go_accounts(&doc, &active);
    assert_eq!(
        out["auto"]["tiers"]["MEDIUM"],
        json!(["opencode-go/deepseek-v4.1-flash", "opencode-go-a2/deepseek-v4.1-flash"])
    );
    assert_eq!(
        out["auto"]["shareGroups"]["MEDIUM"],
        json!([["opencode-go/deepseek-v4.1-flash", "opencode-go-a2/deepseek-v4.1-flash"]])
    );
    // Object-shaped tier refs keep their shape; only the provider swaps.
    assert_eq!(
        out["auto"]["tiers"]["COMPLEX"],
        json!([
            {"provider": "opencode-go", "model": "deepseek-v4.1-flash", "variant": "high"},
            {"provider": "opencode-go-a2", "model": "deepseek-v4.1-flash", "variant": "high"}
        ])
    );
    assert_eq!(
        out["auto"]["shareGroups"]["COMPLEX"],
        json!([["opencode-go/deepseek-v4.1-flash#high", "opencode-go-a2/deepseek-v4.1-flash#high"]])
    );
    assert_eq!(
        out["auto"]["routers"]["Deep Work"]["tiers"]["SIMPLE"],
        json!(["opencode-go/deepseek-v4.1-flash", "opencode-go-a2/deepseek-v4.1-flash"])
    );
    assert_eq!(
        out["auto"]["routers"]["Deep Work"]["shareGroups"]["SIMPLE"],
        json!([["opencode-go/deepseek-v4.1-flash", "opencode-go-a2/deepseek-v4.1-flash"]])
    );
}

#[test]
fn six_line_route_with_3_go_lines_keeps_9() {
    let doc = json!({
        "routes": {"implementer": [
            "opencode-go/deepseek-v4.1-flash",
            "p1/a",
            "opencode-go/muse-ember-1.1",
            "p2/b",
            "opencode-go/hy4",
            "p3/c"
        ]},
        "shareGroups": {}
    });
    let active: Vec<String> = [
        "opencode-go/deepseek-v4.1-flash",
        "opencode-go-a2/deepseek-v4.1-flash",
        "opencode-go/muse-ember-1.1",
        "opencode-go-a2/muse-ember-1.1",
        "opencode-go/hy4",
        "opencode-go-a2/hy4",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let out = expand_go_accounts(&doc, &active);
    let route = out["routes"]["implementer"].as_array().expect("route array");
    assert_eq!(route.len(), 9);
    assert_eq!(
        out["routes"]["implementer"],
        json!([
            "opencode-go/deepseek-v4.1-flash",
            "opencode-go-a2/deepseek-v4.1-flash",
            "p1/a",
            "opencode-go/muse-ember-1.1",
            "opencode-go-a2/muse-ember-1.1",
            "p2/b",
            "opencode-go/hy4",
            "opencode-go-a2/hy4",
            "p3/c"
        ])
    );
    assert_eq!(
        out["shareGroups"]["implementer"],
        json!([
            ["opencode-go/deepseek-v4.1-flash", "opencode-go-a2/deepseek-v4.1-flash"],
            ["opencode-go/muse-ember-1.1", "opencode-go-a2/muse-ember-1.1"],
            ["opencode-go/hy4", "opencode-go-a2/hy4"]
        ])
    );
}

#[test]
fn twin_object_with_both_provider_keys_updates_every_one_present() {
    let doc = json!({
        "routes": {"implementer": [{"providerID": "opencode-go", "provider": "opencode-go", "model": "deepseek-v4.1-flash"}]},
        "shareGroups": {}
    });
    let out = expand_go_accounts(&doc, &twins());
    assert_eq!(
        out["routes"]["implementer"],
        json!([
            {"providerID": "opencode-go", "provider": "opencode-go", "model": "deepseek-v4.1-flash"},
            {"providerID": "opencode-go-a2", "provider": "opencode-go-a2", "model": "deepseek-v4.1-flash"}
        ])
    );
}

#[test]
fn switch_string_false_is_off() {
    for off in ["false", " False ", "FALSE"] {
        let doc = json!({
            "routes": {"implementer": ["opencode-go/deepseek-v4.1-flash"]},
            "shareGroups": {},
            "auto": {"shareGoAccounts": off}
        });
        assert_eq!(expand_go_accounts(&doc, &twins()), doc, "switch {off:?} must be off");
    }
    // Auto-only shape: the string switch at the top level is off too.
    let auto_only = json!({
        "shareGoAccounts": "false",
        "tiers": {"MEDIUM": ["opencode-go/deepseek-v4.1-flash"]}
    });
    assert_eq!(expand_go_accounts(&auto_only, &twins()), auto_only);
}

#[test]
fn expansion_is_idempotent() {
    let doc = json!({
        "routes": {"implementer": ["opencode-go/deepseek-v4.1-flash", "p1/other"]},
        "shareGroups": {},
        "auto": {"tiers": {"MEDIUM": ["opencode-go/deepseek-v4.1-flash"]}}
    });
    let once = expand_go_accounts(&doc, &twins());
    let twice = expand_go_accounts(&once, &twins());
    assert_eq!(twice, once);
}
