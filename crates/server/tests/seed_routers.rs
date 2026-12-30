//! Decisions Â§26 (Sub-Agent unchanged) + Â§33 (Lead-Agent update) default seed routers.

use autorouter_core_impl::config::parse_ref_value;
use autorouter_core_impl::{parse_config, step};
use duskrouter_server::config_store::{load, load_dir, ConfigStore};
use duskrouter_server::pipeline::picker_model_ids;
use serde_json::{json, Value};

const TIERS: [&str; 4] = ["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"];

fn expected_lead(tier: &str) -> Vec<&'static str> {
    match tier {
        "SIMPLE" => vec![
            "local/swift-qwen4-35b#xhigh",
            "opencode-go/muse-ember-1.1#max",
            "opencode-go/deepseek-v4.1-flash#max",
            "opencode-go/glm-5.3-flash#high",
            "claude-bridge/claude-haiku-5-5#xhigh",
        ],
        "MEDIUM" => vec![
            "opencode-go/muse-ember-1.1#max",
            "opencode-go/deepseek-v4.1-flash#max",
            "claude-bridge/claude-sonnet-5-6#high",
            "opencode-go/kimi-k3.2-flash#high",
        ],
        "COMPLEX" => vec![
            "claude-bridge/claude-sonnet-5-6#xhigh",
            "claude-bridge/claude-opus-5-6#medium",
            "opencode-go/kimi-k3.2-flash#max",
        ],
        "REASONING" => vec![
            "claude-bridge/claude-opus-5-6#max",
            "opencode-go/kimi-k3.2-flash#max",
            "opencode-go/minimax-m4#max",
        ],
        other => panic!("unknown tier {other}"),
    }
}

fn expected_sub(tier: &str) -> Vec<&'static str> {
    match tier {
        "SIMPLE" => vec![
            "opencode/muse-ember-1.1-free#xhigh",
            "opencode/deepseek-v4.1-flash-free#max",
            "opencode-go/muse-ember-1.1#max",
            "opencode-go/hy4-flash#high",
            "opencode-go/deepseek-v4.1-flash#max",
            "claude-bridge/claude-haiku-5-5#high",
        ],
        "MEDIUM" => vec![
            "opencode-go/muse-ember-1.1#max",
            "opencode-go/deepseek-v4.1-flash#max",
            "opencode-go/hy4-flash#high",
            "claude-bridge/claude-haiku-5-5#high",
        ],
        "COMPLEX" => vec![
            "opencode-go/muse-ember-1.1#max",
            "opencode-go/kimi-k3.2-flash#max",
            "claude-bridge/claude-sonnet-5-6#high",
        ],
        "REASONING" => vec![
            "opencode-go/muse-ember-1.1#max",
            "opencode-go/kimi-k3.2-flash#max",
            "claude-bridge/claude-opus-5-6#max",
        ],
        other => panic!("unknown tier {other}"),
    }
}

fn tier_refs(router: &Value, tier: &str) -> Vec<String> {
    router["tiers"][tier]
        .as_array()
        .unwrap_or_else(|| panic!("tier {tier} must be an array: {router}"))
        .iter()
        .map(|v| {
            let r = parse_ref_value(v).expect("valid model ref");
            match r.variant {
                Some(var) if !var.is_empty() => format!("{}/{}#{}", r.provider, r.model, var),
                _ => format!("{}/{}", r.provider, r.model),
            }
        })
        .collect()
}

fn assert_seed_lists(merged: &Value) {
    let routers = merged["auto"]["routers"]
        .as_object()
        .expect("auto.routers object");
    assert_eq!(routers.len(), 2, "exactly the two seed routers: {routers:?}");
    let lead = &routers["lead-agent-router"];
    assert_eq!(lead["name"], json!("Lead-Agent-Router"));
    for tier in TIERS {
        assert_eq!(tier_refs(lead, tier), expected_lead(tier), "Lead tier {tier}");
    }
    let sub = &routers["sub-agent-router"];
    assert_eq!(sub["name"], json!("Sub-Agent-Router"));
    for tier in TIERS {
        assert_eq!(
            tier_refs(sub, tier),
            expected_sub(tier),
            "Sub-Agent tier {tier}"
        );
    }
}

#[test]
fn seed_routers_match_section33() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = load(dir.path()).expect("first-run load");
    assert_seed_lists(&cfg.merged);

    let pickers = picker_model_ids(&cfg.merged);
    for key in ["lead-agent-router", "sub-agent-router"] {
        assert!(pickers.contains(&key.to_string()), "{key} pickable: {pickers:?}");
    }
}

#[test]
fn user_edited_router_survives() {
    let dir = tempfile::tempdir().unwrap();
    let store = ConfigStore::open(dir.path()).expect("open store");
    assert_seed_lists(&store.snapshot().merged);

    let mut doc = store.snapshot().merged.clone();
    doc["auto"]["routers"]["lead-agent-router"]["tiers"]["SIMPLE"] =
        json!(["custom-gw/user-chosen-model#high"]);
    doc["auto"]["routers"]["lead-agent-router"]["name"] = json!("My Lead");
    store
        .save_text(&serde_json::to_string_pretty(&doc).unwrap())
        .expect("save user edit");

    store.reload().expect("reload from disk");
    let after_reload = store.snapshot();
    assert_eq!(
        after_reload.merged["auto"]["routers"]["lead-agent-router"]["name"],
        json!("My Lead")
    );
    assert_eq!(
        tier_refs(
            &after_reload.merged["auto"]["routers"]["lead-agent-router"],
            "SIMPLE"
        ),
        vec!["custom-gw/user-chosen-model#high"]
    );

    let reopened = ConfigStore::open(dir.path()).expect("reopen store");
    assert_eq!(
        tier_refs(
            &reopened.snapshot().merged["auto"]["routers"]["lead-agent-router"],
            "SIMPLE"
        ),
        vec!["custom-gw/user-chosen-model#high"]
    );
    assert_eq!(
        tier_refs(
            &reopened.snapshot().merged["auto"]["routers"]["sub-agent-router"],
            "SIMPLE"
        ),
        expected_sub("SIMPLE")
    );

    // Explicitly empty routers map (user deleted all named routers) is respected.
    let empty_routers = json!({"auto": {"routers": {}}});
    std::fs::write(
        dir.path().join("config.json"),
        serde_json::to_string_pretty(&empty_routers).unwrap(),
    )
    .unwrap();
    let deleted = load_dir(dir.path()).expect("load explicit empty routers");
    assert_eq!(
        deleted.merged["auto"]["routers"]
            .as_object()
            .map(|m| m.len()),
        Some(0),
        "user-deleted routers must not reappear"
    );
}

#[test]
fn escalate_to_reasoning_forces_reasoning_tier() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = load_dir(dir.path()).expect("first-run load").merged;
    cfg["auto"]["routers"]["lead-agent-router"]["mode"] = json!("enforce");
    let normalized = parse_config(cfg["auto"].to_string()).expect("parse seed config");

    let run_prompt = |text: &str, now: u64| -> Value {
        let ev = json!({
            "type": "prompt",
            "now": now,
            "sessionID": "s-escalate",
            "messageID": format!("m-{now}"),
            "router": "lead-agent-router",
            "prompt": {"text": text},
            "contextTokens": 10_000,
            "current": {"provider": "autorouter", "model": "lead-agent-router"},
            "jev": {"tierProbs": {"simple": 0.95, "medium": 0.03, "complex": 0.01, "reasoning": 0.01}, "struggleNoul": 0.0}
        });
        let out = step("{}", &ev.to_string(), &normalized).expect("step");
        serde_json::from_str(&out).expect("step output json")
    };

    let plain = run_prompt("rename a variable in this file", 1_000_000);
    assert_eq!(
        plain["actions"][0]["ref"],
        json!({"provider": "local", "model": "swift-qwen4-35b", "variant": "xhigh"}),
        "control prompt picks SIMPLE primary: {plain}"
    );

    let forced = run_prompt("this is hard, please escalate to reasoning on it", 1_000_100);
    assert_eq!(
        forced["actions"][0]["ref"],
        json!({"provider": "claude-bridge", "model": "claude-opus-5-6", "variant": "max"}),
        "escalate to reasoning must pick REASONING primary: {forced}"
    );
}
