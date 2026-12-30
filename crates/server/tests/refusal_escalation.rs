//! Provider guardrail-refusal escalation (user requirement 2026-12-26):
//! a provider safeguard refusal ("Claude denies…", "the task cannot
//! continue") benches the whole provider/connection for a bounded
//! window — not just the model — so the walk can escalate to a
//! same-tier candidate on a different provider (e.g. an OpenCode Go
//! model) instead of another model behind the same safeguard.

use duskrouter_server::failover::{is_provider_guardrail_rejection, FailoverWalk};
use duskrouter_server::pipeline::prefer_other_provider_same_tier;
use duskrouter_server::upstream::{Candidate, ErrorClass, UpstreamError};
use autorouter_core_impl::ModelRef;

fn err(status: u16, class: ErrorClass, msg: &str) -> UpstreamError {
    UpstreamError {
        status: Some(status),
        retry_after_s: None,
        class,
        message: msg.into(),
        pre_commit: true,
    }
}

fn mref(provider: &str, model: &str) -> ModelRef {
    ModelRef {
        provider: provider.into(),
        model: model.into(),
        variant: None,
        cost_per_1k: None,
    }
}

fn cand(provider: &str, model: &str) -> Candidate {
    Candidate {
        r: mref(provider, model),
        ..Default::default()
    }
}

// ---- Classifier: clear guardrail wording only -------------------------

#[test]
fn claude_style_refusal_is_provider_guardrail() {
    for msg in [
        "I'm sorry, but I can't help with that request.",
        "I cannot assist with this request as it violates our usage policy.",
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"This request triggers a safeguard: the task cannot continue."}}"#,
        r#"{"error":{"type":"content_policy_violation","message":"Your request was flagged by our content filter."}}"#,
        "refusal: this content is not allowed under our safety policy",
        "Request blocked by safety classifier",
        "This model has been stopped because the conversation cannot continue.",
    ] {
        let e = err(400, ErrorClass::BadRequest, msg);
        assert!(is_provider_guardrail_rejection(&e), "must classify: {msg}");
        assert!(
            FailoverWalk::should_walk(&e),
            "guardrail refusal must let the walk escalate: {msg}"
        );
    }
}

#[test]
fn generic_5xx_and_transient_are_not_guardrail_refusals() {
    for (status, class, msg) in [
        (503, ErrorClass::Server, "service unavailable: upstream overloaded"),
        (500, ErrorClass::Server, "internal server error"),
        (502, ErrorClass::Server, "bad gateway"),
        (429, ErrorClass::RateLimited, "rate limit exceeded"),
        (408, ErrorClass::Timeout, "request timed out"),
    ] {
        let e = err(status, class, msg);
        assert!(!is_provider_guardrail_rejection(&e), "must NOT classify: {msg}");
    }
    // Ambiguous wording stays on the normal error path.
    let ambiguous = err(400, ErrorClass::BadRequest, "request was rejected: invalid schema");
    assert!(!is_provider_guardrail_rejection(&ambiguous));
}

// ---- Provider bench ----------------------------------------------------

#[test]
fn guardrail_refusal_benches_whole_provider_not_other_providers() {
    let t0 = 1_700_000_000_000u64;
    let mut walk = FailoverWalk::new(4);
    let hit = mref("claude-bridge", "claude-opus-x");
    let sibling = mref("claude-bridge", "claude-sonnet-x");
    let other = mref("opencode-go", "claude-opus-x");

    let e = err(
        400,
        ErrorClass::BadRequest,
        "I cannot assist with this request; the task cannot continue.",
    );
    let until = walk
        .apply_failure(&e, &hit, 2, t0)
        .expect("guardrail refusal benches the provider");

    assert!(walk.is_cooled(&hit, t0), "refusing model cools");
    assert!(
        walk.is_cooled(&sibling, t0),
        "same provider's sibling model cools too (provider-tied safeguard)"
    );
    assert!(
        !walk.is_cooled(&other, t0),
        "other provider at the same tier stays eligible"
    );
    // Bounded window: the bench expires (at the returned until, which
    // must be in the future and finite).
    assert!(until > t0, "bounded future bench");
    assert!(!walk.is_cooled(&sibling, until), "eligible again at bench expiry");
}

// ---- Ordering: same tier, other provider first ------------------------

#[test]
fn prefer_other_provider_same_tier_picks_other_provider_first() {
    let cfg = duskrouter_server::pipeline::RouterCfg {
        tiers: vec![
            vec![
                mref("claude-bridge", "claude-a"),
                mref("opencode-go", "go-a"),
            ],
            vec![mref("claude-bridge", "claude-b")],
            vec![],
            vec![],
        ],
        ..Default::default()
    };
    let cands = vec![
        cand("claude-bridge", "claude-a"),
        cand("claude-bridge", "claude-b"),
        cand("opencode-go", "go-a"),
    ];

    // claude-bridge refused (guardrail-benched): same-tier go-a leads,
    // then higher tiers.
    let out = prefer_other_provider_same_tier(cands.clone(), &cfg, &["claude-bridge".to_string()]);
    let providers: Vec<&str> = out.iter().map(|c| c.r.provider.as_str()).collect();
    assert_eq!(providers[0], "opencode-go", "same-tier other provider first");
    assert_eq!(out[0].r.model, "go-a");
    assert_eq!(
        providers[providers.len() - 1],
        "claude-bridge",
        "benched provider goes last"
    );

    // No benched providers: order unchanged.
    let plain = prefer_other_provider_same_tier(cands.clone(), &cfg, &[]);
    let models: Vec<&str> = plain.iter().map(|c| c.r.model.as_str()).collect();
    assert_eq!(models, vec!["claude-a", "claude-b", "go-a"]);
}

// ---- No capable provider left: existing clear-error path --------------

#[test]
fn guardrail_with_no_other_provider_keeps_error_path() {
    // A sole candidate still cools per model (last-alive guard does not
    // hold a refusing provider hostage), and is_cooled clears after the
    // bounded window — the walk falls to its existing clear-error path
    // (all candidates exhausted) rather than looping on the refuser.
    let t0 = 1_700_000_000_000u64;
    let mut walk = FailoverWalk::new(4);
    let only = mref("claude-bridge", "claude-a");
    let e = err(
        400,
        ErrorClass::BadRequest,
        "I'm sorry, but I can't help with that.",
    );
    let until = walk
        .apply_failure(&e, &only, 0, t0)
        .expect("guardrail cools even with no alternative provider");
    assert!(walk.is_cooled(&only, t0));
    assert!(!walk.is_cooled(&only, until), "bounded: eligible again after window");
    assert!(
        FailoverWalk::cooldown_ms_for(&e).is_some(),
        "guardrail carries a cooldown like other fallback failures"
    );
}
