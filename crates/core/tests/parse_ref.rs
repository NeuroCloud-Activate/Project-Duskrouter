use autorouter_core_impl::config::{parse_config_value, parse_ref_value, parse_ref_string};
use autorouter_core_impl::parse_ref;
use serde_json::json;
use autorouter_core_impl::ModelRef;

#[test]
fn parse_ref_accepts_provider_model() {
    let r = parse_ref("provider/model").expect("provider/model");
    assert_eq!(r.provider, "provider");
    assert_eq!(r.model, "model");
    assert_eq!(r.variant, None);
    assert_eq!(r.cost_per_1k, None);
}

#[test]
fn parse_ref_accepts_provider_model_variant() {
    let r = parse_ref("provider/model#variant").expect("provider/model#variant");
    assert_eq!(r.provider, "provider");
    assert_eq!(r.model, "model");
    assert_eq!(r.variant.as_deref(), Some("variant"));
}

#[test]
fn parse_ref_default_variant_is_none() {
    let r = parse_ref("provider/model#default").expect("default variant");
    assert_eq!(r.variant, None);
}

#[test]
fn parse_ref_rejects_empty() {
    assert!(parse_ref("").is_err());
}

#[test]
fn parse_ref_rejects_missing_model() {
    assert!(parse_ref("provider/").is_err());
}

#[test]
fn parse_ref_rejects_missing_provider() {
    assert!(parse_ref("/model").is_err());
}

#[test]
fn parse_ref_rejects_multiple_variant_separators() {
    assert!(parse_ref("a/b#c#d").is_err());
}

#[test]
fn parse_ref_rejects_empty_variant() {
    assert!(parse_ref("a/b#").is_err());
}

#[test]
fn parse_ref_rejects_no_slash() {
    assert!(parse_ref("ab").is_err());
}

#[test]
fn bare_grouped_ref_parses_and_round_trips_in_a_tier() {
    // Review CRIT-3: picker grouped entry is bare key; it must save into a tier.
    let r = parse_ref_string("shared-model").expect("bare grouped ref must parse");
    assert_eq!(r.provider, "");
    assert_eq!(r.model, "shared-model");
    assert_eq!(parse_ref_value(&json!("shared-model")).unwrap().model, "shared-model");
    let cfg = parse_config_value(&json!({
        "mode": "enforce",
        "tiers": {"MEDIUM": ["shared-model", "conA/shared-model"]}
    }))
    .expect("config with bare grouped tier ref must parse");
    assert_eq!(cfg.default_router.tiers[1].len(), 2, "bare ref must survive tier parse: {:?}", cfg.default_router.tiers[1]);
    assert_eq!(cfg.default_router.tiers[1][0].model, "shared-model");
    let out = autorouter_core_impl::config::normalize_config_json(&cfg);
    let tiers = out.get("tiers").or_else(|| out.get("auto").and_then(|a| a.get("tiers"))).expect("saved tiers");
    let saved_refs: Vec<ModelRef> = tiers["MEDIUM"]
        .as_array().expect("saved tier").iter()
        .filter_map(|v| parse_ref_value(v))
        .collect();
    assert!(saved_refs.iter().any(|r| r.provider.is_empty() && r.model == "shared-model"), "bare ref must round-trip, got {saved_refs:?} out={out}");
}
