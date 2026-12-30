//! B1/B2 production wiring: adapter built the way `lib.rs` builds it
//! (catalog + ranking store only, NO `set_price_book`) must still stamp
//! plan-effective `shareCosts` from the live catalog price book, pick up
//! price refreshes, and flip the winner on a cache-heavy measured mix.
//! Plan-less Go must keep old-binary behaviour (no invented `"go"` plan).

use std::sync::Arc;

use duskrouter_server::adapter::{CoreAdapter, Purpose, RequestAnalysis};
use duskrouter_server::catalog::CatalogService;
use duskrouter_server::jev::{JevSource, Tier, TierContext, TierVerdict};
use duskrouter_server::pipeline::SessionContext;
use duskrouter_server::pricing::PriceBook;
use duskrouter_server::store::{DecisionRow, Store};
use serde_json::{json, Value};

const NOW: u64 = 1_800_000_000_000;
const NOW_I: i64 = NOW as i64;

fn iso_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn fresh_iso(age_ms: i64) -> String {
    iso_ms(NOW_I - age_ms)
}

fn ctx() -> SessionContext {
    let mut c = SessionContext::default();
    c.session_id = Some("s1".to_string());
    c.router_key = "auto".to_string();
    c
}

fn ana() -> RequestAnalysis {
    RequestAnalysis {
        purpose: Purpose::Primary,
        tier_ctx: TierContext {
            ask: "hello world do a thing".to_string(),
            prior: String::new(),
            assistant_tail: String::new(),
            prior_chars: 0,
        },
        evidence: String::new(),
        estimated_input_tokens: 12_000,
        tools: None,
        stream: false,
        max_tokens: None,
        checkpoint_hash: None,
        new_tool_results: vec![],
        force_fresh: false,
        tool_fail_count: 0,
        tool_fail_expected_count: 0,
        last_test_outcome: String::new(),
        task_type: String::new(),
        ask_image_tokens: 0,
    }
}

fn verdict_medium() -> TierVerdict {
    TierVerdict {
        tier: Some(Tier::Medium),
        choice: Some("MEDIUM".to_string()),
        probs: Some([0.1, 0.8, 0.05, 0.05]),
        noul: 0.0,
        from_server: true,
        source: JevSource::Server,
        latency_ms: 0,
        error: None,
    }
}

fn cfg_groups() -> autorouter_core_impl::config::Config {
    let v = json!({
        "version": "1",
        "mode": "enforce",
        "tiers": {
            "SIMPLE": ["opencode-go-a1/m0"],
            "MEDIUM": ["pa/kimi-k3.2-flash", "pb/kimi-k3.2-flash"],
            "COMPLEX": ["opencode-go-a1/m0"],
            "REASONING": ["opencode-go-a1/m0"]
        },
        "shareGroups": {"MEDIUM": [["pa/kimi-k3.2-flash", "pb/kimi-k3.2-flash"]]},
        "struggleThreshold": 0.35,
        "escalationCap": 1,
        "ttlTable": {"defaultMs": 300000},
        "cooldownMs": 240000
    });
    autorouter_core_impl::config::parse_config_value(&v).expect("cfg")
}

/// Full Go payload: list 0.30/1.20 per M, caps go=15 (factor 10/15).
fn go_payload(cap_go: f64) -> String {
    json!({"data": [{"id": "kimi-k3.2-flash",
        "cost": {"text": {"input": {"price": 0.3}, "output": {"price": 1.2}}},
        "go": {"monthly_usage": {"go": cap_go, "go-teams": cap_go}}}]
    })
    .to_string()
}

fn load_book(book_arc: &Arc<std::sync::Mutex<PriceBook>>) {
    let mut book = book_arc.lock().unwrap_or_else(|p| p.into_inner());
    book.load_go_with_conn("pb", &go_payload(15.0)).unwrap();
    // OD pa: same list rates, plan factor 10/100 via per-token map.
    book.load_per_token_map(
        r#"{"pa/kimi-k3.2-flash":{"input_cost_per_token":0.0000003,"output_cost_per_token":0.0000012}}"#,
    )
    .unwrap();
}

fn doc() -> Value {
    json!({
        "providers": {
            "pa": {"type": "open-design", "plan": "od-go"},
            "pb": {"type": "opencode-go", "plan": "go"},
            "opencode-go-a1": {"type": "opencode-go", "plan": "go"}
        },
        "usage": {
            "pa": {"fetchedAt": fresh_iso(10_000), "status": "ok",
                "remaining": {"monthly": 0.90},
                "windows": {"monthly": {"remaining": 0.90, "resetsAtMs": NOW_I + 30 * 86_400_000i64, "resetsAt": iso_ms(NOW_I + 30 * 86_400_000)}}},
            "pb": {"fetchedAt": fresh_iso(10_000), "status": "ok",
                "remaining": {"monthly": 0.90},
                "windows": {"monthly": {"remaining": 0.90, "resetsAtMs": NOW_I + 30 * 86_400_000i64, "resetsAt": iso_ms(NOW_I + 30 * 86_400_000)}}}
        }
    })
}

/// Production-shaped adapter: set_catalog + set_ranking_store only
/// (lib.rs:688-690). Prices live ONLY in the catalog's book.
fn production_adapter(
    store: Arc<Store>,
    catalog: Arc<CatalogService>,
) -> CoreAdapter {
    let adapter = CoreAdapter::default();
    adapter.set_catalog(catalog);
    adapter.set_ranking_store(store);
    adapter
}

fn pick_provider(adapter: &CoreAdapter, cfg: &autorouter_core_impl::config::Config) -> String {
    let mut st = autorouter_core_impl::machine::State::default();
    let acts = adapter.step(&mut st, cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    acts.iter()
        .find(|a| a.type_ == "switch" || a.type_ == "record")
        .and_then(|a| a.ref_.clone())
        .map(|r| r.provider)
        .unwrap_or_default()
}

fn svc_with_book(dir: &tempfile::TempDir) -> (Arc<Store>, Arc<CatalogService>, Arc<std::sync::Mutex<PriceBook>>) {
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let svc = Arc::new(CatalogService::new(store.clone(), vec![]));
    let book = svc.price_book();
    load_book(&book);
    (store, svc, book)
}

#[test]
fn production_wiring_stamps_share_costs_and_picks_cheaper() {
    let dir = tempfile::TempDir::new().unwrap();
    let (store, svc, _book) = svc_with_book(&dir);
    let adapter = production_adapter(store, svc);
    adapter.set_allowance_snapshot(doc());
    let cfg = cfg_groups();

    let got = pick_provider(&adapter, &cfg);
    assert_eq!(got, "pa", "cheaper OD (factor 0.10 vs 0.667) must serve: {got}");

    let st = autorouter_core_impl::machine::State::default();
    let ev = adapter.prompt_event_json(&st, &cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    let pa = ev["shareCosts"]["pa/kimi-k3.2-flash"]
        .as_f64()
        .expect("pa shareCost stamped from catalog book (no set_price_book)");
    let pb = ev["shareCosts"]["pb/kimi-k3.2-flash"]
        .as_f64()
        .expect("pb shareCost stamped from catalog book (no set_price_book)");
    assert!(pa < pb, "OD effective cost {pa} must beat Go {pb}");
    // Plan-effective magnitudes: list attempt = (12000*0.3 + 1500*1.2)/1e6
    // = 0.0054; OD factor 0.10 -> ~0.00054 * attempts. Go factor 10/15.
    assert!(pb > pa * 5.0, "plan factors must apply: pa {pa} pb {pb}");
}

#[test]
fn catalog_price_refresh_is_picked_up_without_rewiring() {
    let dir = tempfile::TempDir::new().unwrap();
    let (store, svc, book) = svc_with_book(&dir);
    let adapter = production_adapter(store, svc);
    adapter.set_allowance_snapshot(doc());
    let cfg = cfg_groups();
    assert_eq!(pick_provider(&adapter, &cfg), "pa");

    // Price refresh: Go cap 15 -> 150 (factor 10/150 = 0.0667 < OD 0.10).
    {
        let mut b = book.lock().unwrap_or_else(|p| p.into_inner());
        b.load_go_with_conn("pb", &go_payload(150.0)).unwrap();
    }
    let got = pick_provider(&adapter, &cfg);
    assert_eq!(got, "pb", "refreshed Go cap must flip winner to pb: {got}");
}

#[test]
fn cache_heavy_history_flips_winner_through_request_path() {
    let dir = tempfile::TempDir::new().unwrap();
    let (store, svc, book) = svc_with_book(&dir);
    // Price pb with a cheap cache-read rate, pa without one.
    {
        let mut b = book.lock().unwrap_or_else(|p| p.into_inner());
        b.load_per_token_map(
            r#"{"pb/kimi-k3.2-flash":{"input_cost_per_token":0.0000003,"output_cost_per_token":0.0000012,"cache_read_input_token_cost":0.00000003}}"#,
        )
        .unwrap();
    }
    // Measured history: pb serves cache-heavy prompts (90% cache read),
    // pa serves cold prompts. Enough rows to pass the mix threshold.
    for i in 0..30 {
        store
            .record_decision(DecisionRow {
                ts_ms: NOW_I - 60_000,
                request_id: format!("pb-hot-{i}"),
                conn: Some("pb".into()),
                model: Some("kimi-k3.2-flash".into()),
                tier: Some("MEDIUM".into()),
                prompt_tokens: Some(100_000),
                cached_tokens: Some(90_000),
                cache_write_tokens: Some(0),
                completion_tokens: Some(1_500),
                status: "ok".into(),
                attempts_json: "{}".into(),
                ..Default::default()
            })
            .unwrap();
        store
            .record_decision(DecisionRow {
                ts_ms: NOW_I - 60_000,
                request_id: format!("pa-cold-{i}"),
                conn: Some("pa".into()),
                model: Some("kimi-k3.2-flash".into()),
                tier: Some("MEDIUM".into()),
                prompt_tokens: Some(100_000),
                cached_tokens: Some(0),
                cache_write_tokens: Some(0),
                completion_tokens: Some(1_500),
                status: "ok".into(),
                attempts_json: "{}".into(),
                ..Default::default()
            })
            .unwrap();
    }
    store.flush().unwrap();
    let mix_rows = store.token_mix_rows().expect("mix rows");
    assert!(
        mix_rows.iter().any(|r| r.conn == "pb" && r.cached > r.prompt / 2),
        "pb cache-heavy history must be in mix rows: {mix_rows:?}"
    );

    let adapter = production_adapter(store.clone(), svc);
    // Equalise plan factors (both go, cap 15 -> 0.667) so the cache
    // mix alone decides: cold pb equals pa, hot pb must win.
    {
        let mut b = book.lock().unwrap_or_else(|p| p.into_inner());
        b.load_per_token_map(
            r#"{"pa/kimi-k3.2-flash":{"input_cost_per_token":0.0000003,"output_cost_per_token":0.0000012}}"#,
        )
        .unwrap();
    }
    let mut d = doc();
    d["providers"]["pa"] = json!({"type": "opencode-go", "plan": "go"});
    adapter.set_allowance_snapshot(d);
    let cfg = cfg_groups();
    let st = autorouter_core_impl::machine::State::default();
    let ev = adapter.prompt_event_json(&st, &cfg, &ctx(), &ana(), &verdict_medium(), NOW);
    let pa = ev["shareCosts"]["pa/kimi-k3.2-flash"]
        .as_f64()
        .expect("pa cost stamped");
    let pb = ev["shareCosts"]["pb/kimi-k3.2-flash"]
        .as_f64()
        .expect("pb cost stamped");
    // Cold predicted: pb (0.667) loses to pa (0.10). With measured mix,
    // pb list cost per 1M drops ~10x on cache read, and even after the
    // 0.667 factor it must beat pa's cold 0.10-factor cost.
    assert!(
        pb < pa,
        "cache-heavy measured mix must flip winner: pb {pb} vs pa {pa} (ev shareCosts={})",
        ev["shareCosts"]
    );
}

#[test]
fn plan_less_go_unchanged_end_to_end() {
    // No plan on either provider + priced book: old binary behaviour =
    // ladder head serves, no invented plan factor, no shareCosts winner.
    let dir = tempfile::TempDir::new().unwrap();
    let (store, svc, _book) = svc_with_book(&dir);
    let adapter = production_adapter(store, svc);
    let mut d = doc();
    d["providers"]["pb"] = json!({"type": "opencode-go"});
    d["providers"]["pa"] = json!({"type": "opencode-go"});
    adapter.set_allowance_snapshot(d);
    let cfg = cfg_groups();
    let got = pick_provider(&adapter, &cfg);
    assert_eq!(got, "pa", "plan-less Go keeps ladder head (old binary): {got}");
}
