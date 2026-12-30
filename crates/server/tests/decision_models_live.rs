//! Live (opt-in, network) smoke for the Decision-models data side.
//! Run manually: `cargo test -p duskrouter-server --test decision_models_live -- --ignored --nocapture`
//! Counts are asserted loosely (the listings move); exact rules are in the
//! fixture unit tests in `src/decision_models.rs`.

use duskrouter_server::config_store::DuskRouterSettings;
use duskrouter_server::decision_models::{
    build_decision_models, default_listing_sources, DecisionModelsInput,
};
use std::collections::BTreeMap;

#[tokio::test]
#[ignore = "live network listings; manual run only"]
async fn live_listings_rows_counts() {
    let settings = DuskRouterSettings::default();
    let connected: BTreeMap<String, bool> = [
        ("openrouter".to_string(), true),
        ("opencode-zen".to_string(), true),
        ("opencode-go".to_string(), true),
    ]
    .into_iter()
    .collect();
    let sources = default_listing_sources(&settings, &connected, &|_| None);
    let input = DecisionModelsInput {
        settings,
        connected_providers: connected,
        clock: None,
        listing_budget: Some(std::time::Duration::from_secs(60)),
    };
    let data = build_decision_models(&input, &sources).await;
    let by_provider: BTreeMap<&str, usize> = data
        .rows
        .iter()
        .fold(BTreeMap::new(), |mut m, r| {
            *m.entry(r.provider.as_str()).or_insert(0) += 1;
            m
        });
    eprintln!("active: {:?}", data.active);
    eprintln!("per-provider rows: {:?}", by_provider);
    eprintln!("unavailable: {:?}", data.unavailable);
    let with_bench = data.rows.iter().filter(|r| r.benchmark.is_some()).count();
    eprintln!("rows with benchmark: {} / {}", with_bench, data.rows.len());
    assert!(data.rows.iter().any(|r| r.is_active), "active judge row present");
    assert_eq!(data.active.model, "torchcast-decision-4b-v1.3");
    // Loose live floors (verified 56/7/5/1 on 2026-12-27 ET).
    assert!(by_provider.get("openrouter").copied().unwrap_or(0) >= 50);
    assert!(by_provider.get("opencode-zen").copied().unwrap_or(0) >= 7);
    assert!(by_provider.get("opencode-go").copied().unwrap_or(0) >= 5);
    assert!(data.rows.iter().any(|r| r.provider == "local-judge"));
    // The paid default OpenRouter judge slug is gone (only `:free`/`v1.2` remain).
    assert!(
        !data.rows.iter().any(|r| r.model_id == "perplexity/pplx-decider-v1.3-20261112"),
        "paid pplx slug must not appear"
    );
    assert!(with_bench > 0);
}
