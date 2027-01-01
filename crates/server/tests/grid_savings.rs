//! Task 4 (phone-tables plan): every Savings table emits the grid contract
//! markup with a unique id, the name column first, `data-detail` folding for
//! secondary columns on wide tables, and the long explanations folded into
//! closed <details>. The htmx partial refresh target (#savings-live) and the
//! headline tiles must survive so /gui/savings/partial keeps working.

const TPL: &str = include_str!("../templates/savings.html");

#[test]
fn savings_every_table_is_a_unique_grid() {
    let ids: Vec<&str> = TPL
        .match_indices("id=\"grid-")
        .map(|(i, _)| {
            let rest = &TPL[i + "id=\"grid-".len()..];
            let end = rest.find('"').expect("closing quote on grid id");
            &TPL[i + "id=\"".len()..i + "id=\"grid-".len() + end]
        })
        .collect();
    for want in [
        "grid-savings-providers",
        "grid-savings-classes",
        "grid-savings-subscriptions",
        "grid-savings-efficiency",
        "grid-savings-models",
        "grid-savings-quality",
    ] {
        assert!(ids.contains(&want), "missing {want}; have {ids:?}");
    }
    let mut uniq = ids.clone();
    uniq.sort();
    uniq.dedup();
    assert_eq!(uniq.len(), ids.len(), "grid ids unique: {ids:?}");
    assert_eq!(TPL.matches(" data-grid>").count(), 6, "six grids carry data-grid");
    assert_eq!(TPL.matches("data-grid-scroll").count(), 6, "six wrappers carry data-grid-scroll");
    assert_eq!(TPL.matches("class=\"grid\"").count(), 6, "six tables carry class grid");
    assert_eq!(TPL.matches("class=\"grid-wrap\"").count(), 6, "six grid wraps");
    assert!(!TPL.contains("savings-table"), "old stacked table class gone");
}

#[test]
fn savings_grid_name_column_first_with_text_filter_and_money_min() {
    // Each grid's first header cell is the name column with a text filter;
    // the main money column of each money table carries a min filter.
    for header in [
        "<th data-type=\"text\" data-filter=\"text\">Provider</th>",
        "<th data-type=\"text\" data-filter=\"text\">Token type</th>",
        "<th data-type=\"text\" data-filter=\"text\">Model</th>",
        "<th data-type=\"text\" data-filter=\"text\">Model</th>",
        "<th data-type=\"text\" data-filter=\"select\">Kind of work</th>",
    ] {
        assert!(TPL.contains(header), "name-first header present: {header}");
    }
    for money in [
        "<th data-type=\"num\" data-filter=\"min\">At API list prices</th>",
        "<th data-type=\"num\" data-filter=\"min\">For this period</th>",
        "<th data-detail data-type=\"num\" data-filter=\"min\">API list $ per success</th>",
        "<th data-type=\"num\" data-filter=\"min\">API list $ per task</th>",
    ] {
        assert!(TPL.contains(money), "money min-filter header present: {money}");
    }
}

#[test]
fn savings_wide_tables_fold_secondary_columns_into_detail() {
    // Wide tables (providers, efficiency, cost-by-model) hide secondary
    // columns behind data-detail so the phone row stays compact.
    assert!(!TPL.contains("<th data-detail data-type=\"num\" data-filter=\"min\">Would cost</th>"), "Would cost column gone (auto-router tiles instead)");
    assert!(TPL.contains("<th data-detail data-type=\"text\" data-filter=\"date\">Last used</th>"));
    assert!(TPL.contains("<th data-detail data-type=\"num\" data-filter=\"min\">Quota tokens per success</th>"), "quota in tapped row on phones (sv report 2)");
    assert!(TPL.contains("<th data-type=\"num\" data-filter=\"min\">Really paid</th>"));
    assert!(TPL.contains("<th data-detail data-type=\"text\" data-filter=\"select\">Verdict</th>"));
    assert!(TPL.contains("<th data-detail data-type=\"num\">Tokens out</th>"));
    assert!(TPL.contains("<th data-detail data-type=\"num\" data-filter=\"min\">Top-model cost</th>"));
}

#[test]
fn savings_page_is_subscription_plans_then_auto_router() {
    // Section order: headline (What plans saved you) first, Auto router second.
    let sub = TPL.find("What plans saved you").expect("headline section");
    let auto = TPL.find("id=\"savings-auto-router\"").expect("auto router section");
    assert!(sub < auto, "Subscription plans before Auto router");
    // Subscription headline tiles (all traffic).
    for tile in [">At API list prices</span>", ">Really paid</span>", ">Saved vs API list prices</span>", ">Value multiple</span>"] {
        assert!(TPL.contains(tile), "subscription tile {tile}");
    }
    // Auto router tiles: routed list cost, top-model comparison, saved.
    for tile in [">Routed, API list prices</span>", ">If all top model</span>"] {
        assert!(TPL.contains(tile), "auto router tile {tile}");
    }
    // Old headline labels gone from this page (moved/renamed).
    assert!(!TPL.contains(">Spent</span>"), "Spent tile gone");
    assert!(!TPL.contains(">Would cost</span>"), "Would cost tile gone");
    assert!(!TPL.contains("savings-basis"), "price-basis toggle gone");
    assert!(!TPL.contains("basis_opts"), "basis options gone");
    // Partial refresh still wraps everything below the range chips.
    assert!(TPL.contains("id=\"savings-live-section\""), "partial target section kept");
}

#[test]
fn savings_subscription_grid_is_one_row_per_connection() {
    assert!(TPL.contains("<th data-type=\"text\" data-filter=\"text\">Provider</th>"), "provider first");
    assert!(!TPL.contains("<th data-type=\"num\" data-filter=\"min\">Value</th>"), "Value column dropped from by-provider");
    // Plan name, requests, last used fold into the tapped row.
    assert!(TPL.contains("<th data-detail data-type=\"text\" data-filter=\"select\">Plan</th>"), "plan folded detail");
    assert!(TPL.contains("p.plan"), "plan per connection row");
    assert!(!TPL.contains("p.value"), "no per-row value rendered");
    // Honesty: only DuskRouter traffic counts (once, in the fig note).
    assert!(TPL.contains("Counted plan connections, selected period"), "counted-plan note, said once, no caption pointer");
}

#[test]
fn savings_headline_math_excludes_unknown_price_connection() {
    use serde_json::json;
    let summary = json!({
        "total_requests": 40, "priced_requests": 40, "unpriced_requests": 0,
        "list_usd": null, "actual_usd": null, "actual_estimated": false,
        "subscription_usd": null, "subscription_estimated": false,
        "savings": {"requests": 10, "list_known": 10, "baseline_known": 10,
            "actual_known": 10, "baseline_actual_known": 10,
            "list_usd": 20.0, "baseline_list_usd": 50.0, "saved_list_usd": 30.0,
            "actual_usd": 6.0, "baseline_actual_usd": 15.0, "saved_actual_usd": 9.0,
            "estimated": false, "baseline_model": "claude-bridge/claude-opus-5-6"},
        "by_provider": [
            {"key": "opencode-go", "requests": 10, "list_usd": 100.0, "list_known": 10, "actual_usd": 12.0, "actual_known": 10, "actual_estimated": false, "last_used_ms": 1798300000000i64},
            {"key": "opencode-go-b", "requests": 10, "list_usd": 50.0, "list_known": 10, "actual_usd": 6.0, "actual_known": 10, "actual_estimated": false, "last_used_ms": 1798300000000i64},
            {"key": "openrouter", "requests": 10, "list_usd": 30.0, "list_known": 10, "actual_usd": 30.0, "actual_known": 10, "actual_estimated": false, "last_used_ms": 1798300000000i64},
            {"key": "mystery", "requests": 10, "list_usd": 999.0, "list_known": 10, "actual_usd": 5.0, "actual_known": 10, "actual_estimated": false, "last_used_ms": 1798300000000i64}
        ],
        "subscriptions": [
            {"conn": "opencode-go", "plan": "go", "monthly_price_usd": 10.0, "estimated": false, "period_usd": 10.0},
            {"conn": "opencode-go-b", "plan": "go", "monthly_price_usd": 10.0, "estimated": false, "period_usd": 10.0},
            {"conn": "mystery", "plan": "pro", "monthly_price_usd": null, "estimated": true, "period_usd": null}
        ]
    });
    let calc = duskrouter_server::gui::savings_calc_from_summary(&summary, "7d", "api", &json!({}));
    // Headline over known-price connections only (mystery $999 excluded both sides):
    // API list 100+50+30=180, Actual 10+10+30=50, Saved 130, Value 3.6x.
    assert_eq!(calc.sub_api_list_usd, Some(180.0), "API list excludes unknown-price usage");
    assert_eq!(calc.sub_actual_usd, Some(50.0), "Actual = subscription period fees + billed pay-per-use");
    assert_eq!(calc.sub_saved_usd, Some(130.0), "Saved = API list - Actual");
    assert_eq!(calc.sub_value, Some(3.6), "Value multiple 180/50");
    // Per-connection rows: one per connection, subscription fee as Actual.
    let go = calc.sub_by_conn.iter().find(|r| r.0 == "opencode-go").expect("first Go row");
    assert_eq!(go.2, Some(100.0), "first Go API list");
    assert_eq!(go.3, Some(10.0), "first Go Actual = its period fee");
    let go_b = calc.sub_by_conn.iter().find(|r| r.0 == "opencode-go-b").expect("second Go row kept separate");
    assert_eq!(go_b.3, Some(10.0), "second Go Actual = its own period fee");
    let orow = calc.sub_by_conn.iter().find(|r| r.0 == "openrouter").expect("pay-per-use row");
    assert_eq!(orow.3, Some(30.0), "pay-per-use Actual = billed");
    let mys = calc.sub_by_conn.iter().find(|r| r.0 == "mystery").expect("unknown-price row");
    assert_eq!(mys.3, None, "unknown price Actual is unknown, never $0");
    // Basis must not change meaning: basis=actual reads the same list figures.
    let calc_actual = duskrouter_server::gui::savings_calc_from_summary(&summary, "7d", "actual", &json!({}));
    assert_eq!(calc_actual.sub_api_list_usd, calc.sub_api_list_usd, "basis-independent API list");
    assert_eq!(calc_actual.sub_actual_usd, calc.sub_actual_usd, "basis-independent Actual");
}

#[test]
fn savings_cost_columns_show_api_list_and_actual_side_by_side() {
    // Both cost views stay visible in the row (never data-detail) and are
    // named honestly: the list-price figure is "API list", the plan-share
    // figure is "Actual cost".
    assert!(TPL.contains("<th data-type=\"num\" data-filter=\"min\">At API list prices</th>"), "API list prices column visible");
    assert!(TPL.contains("<th data-type=\"num\" data-filter=\"min\">Really paid</th>"), "really paid column visible");
    assert!(!TPL.contains("data-detail data-type=\"num\" data-filter=\"min\">Really paid</th>"), "really paid never folded away");
    assert!(!TPL.contains("data-detail data-type=\"num\" data-filter=\"min\">Quota/clean</th>"), "quota visible in row");
    assert!(!TPL.contains("data-detail data-type=\"num\" data-filter=\"min\">Actual"), "actual never folded away");
    assert!(!TPL.to_ascii_lowercase().contains("deepswe"), "no DeepSWE text on the page");
}

#[test]
fn savings_long_explanations_are_closed_details() {
    assert!(TPL.contains("<details class=\"disclosure\" id=\"savings-how\" data-open-key=\"savings-how\">"), "how-this-is-calculated disclosure present (sv: keyed open-memory)");
    assert!(TPL.contains("<summary>How this is calculated</summary>"), "closed details summary wording");
    // The folded paragraphs keep their honesty meaning.
    assert!(TPL.contains("priciest priced COMPLEX-tier member"), "baseline meaning kept");
    assert!(TPL.contains("never added to what you paid"), "attributed-actual honesty kept");
    assert!(TPL.contains("unknown is —, never $0"), "unknown honesty kept");
    // No long muted paragraph stays unfolded outside a details block: the big
    // explanatory paragraphs must appear after the disclosure opens.
    let how = TPL.find("id=\"savings-how\"").expect("savings-how details");
    let cls = TPL.find("prices tokens at catalog API rates").expect("class explanation");
    let money_views = TPL.find("Three honest views").expect("money views paragraph");
    assert!(cls > how, "token-class explanation folded into details");
    assert!(money_views > how, "money-views explanation folded into details");
}

fn sub_summary() -> serde_json::Value {
    use serde_json::json;
    json!({
    "total_requests": 30, "priced_requests": 30, "unpriced_requests": 0,
    "savings": {"requests": 0, "list_known": 0, "baseline_known": 0,
    "actual_known": 0, "baseline_actual_known": 0,
    "list_usd": null, "baseline_list_usd": null, "saved_list_usd": null,
    "actual_usd": null, "baseline_actual_usd": null, "saved_actual_usd": null, "estimated": false},
    "by_provider": [
    {"key": "claude-headless", "requests": 5, "list_usd": 100.0, "list_known": 5, "actual_usd": 30.0, "actual_known": 5, "actual_estimated": false, "last_used_ms": 1798300000000i64},
    {"key": "go-a", "requests": 5, "list_usd": 10.0, "list_known": 5, "actual_usd": 5.0, "actual_known": 5, "actual_estimated": false, "last_used_ms": 1798300000000i64},
    {"key": "go-b", "requests": 5, "list_usd": 20.0, "list_known": 5, "actual_usd": 8.0, "actual_known": 5, "actual_estimated": false, "last_used_ms": 1798300000000i64},
    {"key": "partial-conn", "requests": 4, "list_usd": 40.0, "list_known": 2, "actual_usd": 99.0, "actual_known": 4, "actual_estimated": false, "last_used_ms": 1798300000000i64}
    ],
    "subscriptions": [
    {"conn": "claude-bridge", "conns": ["claude-bridge"], "plan": "claude-max", "monthly_price_usd": 20.0, "estimated": false, "period_usd": 20.0},
    {"conn": "go-a", "conns": ["go-a", "go-b"], "plan": "go", "monthly_price_usd": 40.0, "estimated": true, "period_usd": 40.0},
    {"conn": "go-idle", "conns": ["go-idle"], "plan": "go", "monthly_price_usd": 10.0, "estimated": true, "period_usd": 10.0}
    ]})
}

/// #1 legacy claude-headless meets its fee (analytics keys claude-bridge);
/// #2 shared fee: one row, all conns summed, fee once;
/// #3 no-traffic subscription still has a fee row + headline fee;
/// #15 partial list knowledge: counted in headline with `+`, numeric row;
/// genuinely unpriced conns stay excluded (never `$0`);
/// #8/#9 headline estimated flag + excluded-conn list for row marks.
#[test]
fn savings_headline_meets_fees_and_marks_exclusions() {
    use serde_json::json;
    let calc = duskrouter_server::gui::savings_calc_from_summary(&sub_summary(), "7d", "api", &json!({}));
    // rows: claude-bridge 100/20, go-a+go-b 30/40, go-idle 0/10.
    assert_eq!(calc.sub_by_conn.len(), 4, "one row per subscription plus excluded pay-per-use row: {:?}", calc.sub_by_conn);
    let cl = calc.sub_by_conn.iter().find(|r| r.0 == "claude-bridge").expect("claude row");
    assert_eq!(cl.2, Some(100.0), "#1 legacy headless list under canonical key");
    assert_eq!(cl.3, Some(20.0), "#1 legacy headless meets its fee");
    let go = calc.sub_by_conn.iter().find(|r| r.0 == "go-a").expect("shared-go row");
    assert_eq!(go.2, Some(30.0), "#2 both conns list summed");
    assert_eq!(go.3, Some(40.0), "#2 shared fee counted once");
    assert!(calc.sub_by_conn.iter().all(|r| r.0 != "go-b"), "#2 second conn is not pay-per-use");
    let idle = calc.sub_by_conn.iter().find(|r| r.0 == "go-idle").expect("#3 idle fee row");
    assert_eq!(idle.2, Some(0.0), "#3 idle API list honest 0");
    assert_eq!(idle.3, Some(10.0), "#3 idle fee in Actual");
    assert_eq!(idle.4, 0, "#3 idle requests 0");
    // Headline: API 100+30+0+40=170 (partial list counted with `+`), Actual 20+40+10+99=169.
    assert_eq!(calc.sub_api_list_usd, Some(170.0), "#15 partial list counted in headline");
    assert_eq!(calc.sub_actual_usd, Some(169.0), "#15 partial actual counted; fees counted once each");
    assert_eq!(calc.sub_saved_usd, Some(1.0), "saved = list - actual");
    assert_eq!(calc.sub_value, Some(170.0 / 169.0), "value multiple");
    let pc = calc.sub_by_conn.iter().find(|r| r.0 == "partial-conn").expect("#15 row shown");
    assert_eq!(pc.2, Some(40.0), "#15 row API list known");
    assert_eq!(pc.3, Some(99.0), "#15 row Actual known");
    assert!(!calc.sub_excluded_conns.contains(&"partial-conn".to_string()), "#15 only genuinely unpriced conns excluded, never $0");
    assert!(calc.sub_counted_est, "#8 headline est. when any included fee estimated");
    // #5 basis=actual must not change any subscription figure.
    let calc_a = duskrouter_server::gui::savings_calc_from_summary(&sub_summary(), "7d", "actual", &json!({}));
    assert_eq!(calc_a.sub_api_list_usd, calc.sub_api_list_usd, "#5 list basis-independent");
    assert_eq!(calc_a.sub_actual_usd, calc.sub_actual_usd, "#5 actual basis-independent");
}

/// #5 routed tiles must not swap under basis=actual; #7 denominator is
/// routed requests (summary savings.requests), never all traffic.
#[test]
fn savings_basis_never_swaps_routed_tiles() {
    use serde_json::json;
    let mut s = sub_summary();
    s["savings"] = json!({"requests": 12, "list_known": 12, "baseline_known": 12,
    "actual_known": 12, "baseline_actual_known": 12,
    "list_usd": 20.0, "baseline_list_usd": 50.0, "saved_list_usd": 30.0,
    "actual_usd": 6.0, "baseline_actual_usd": 15.0, "saved_actual_usd": 9.0, "estimated": false});
    let api = duskrouter_server::gui::savings_calc_from_summary(&s, "7d", "api", &json!({}));
    let act = duskrouter_server::gui::savings_calc_from_summary(&s, "7d", "actual", &json!({}));
    assert_eq!((api.total_cost, api.baseline_cost), (20.0, 50.0), "api tiles are list");
    assert_eq!((act.total_cost, act.baseline_cost), (20.0, 50.0), "#5 actual basis must not swap tiles");
    assert_eq!(api.paired_count, 12, "paired = list_known");
    assert_eq!(api.total_count, 12, "#7 denominator = routed requests, not total_requests(30)");
}

/// #10 partial cuts on element ids (no prose marker); the partial slice
/// must contain no duplicate ids; #7/#8/#9 template marks exist.
#[test]
fn savings_partial_cuts_on_ids_and_marks_survive() {
    let gui = include_str!("../src/gui.rs");
    assert!(!gui.contains("Added overhead p50/p95 shown above"), "#10 cut must not depend on prose");
    assert!(gui.contains("savings-live-end"), "#10 close marker is an element id");
    assert!(TPL.contains("id=\"savings-live-end\""), "#10 end marker in template");
    // Hand-flattened partial slice (test fixture shape): ids unique.
    let start = TPL.find("id=\"savings-live-section\"").expect("live section");
    let end = TPL.find("id=\"savings-live-end\"").expect("live end");
    let slice = &TPL[start..end];
    let mut ids: Vec<&str> = slice.match_indices("id=\"")
        .map(|(i, _)| { let rest = &slice[i + 4..]; let e = rest.find('"').unwrap(); &rest[..e] })
        .filter(|id| !id.is_empty()).collect();
    let n = ids.len();
    ids.sort(); ids.dedup();
    assert_eq!(ids.len(), n, "#10 partial slice has no duplicate ids: {ids:?}");
    // #8 headline est. mark + #9 not-counted row mark rendered.
    assert!(TPL.contains("sub_est_mark"), "#8 headline est. mark slot");
    assert!(TPL.contains("est-mark"), "#8/#9 est. / not-counted marks");
    assert!(TPL.contains("not_counted"), "#9 row not-counted mark slot");
}

#[test]
fn savings_partial_refresh_target_and_headline_tiles_survive() {
    assert!(TPL.contains("id=\"savings-live\""), "60s partial refresh target kept");
    assert!(TPL.contains("hx-get=\"/gui/savings/partial"), "partial endpoint kept");
    assert!(TPL.contains("hx-trigger=\"every 60s\""), "60s trigger kept");
    assert!(TPL.contains("id=\"savings-live-section\""), "partial target section kept");
    assert!(TPL.contains(">At API list prices</span>"), "API list prices tile kept");
    assert!(TPL.contains(">Really paid</span>"), "really paid tile kept");
    assert!(TPL.contains(">Saved vs API list prices</span>"), "Saved tile kept");
    // Est. marks and unknown dash survive in the grids.
    assert!(TPL.contains("est-mark"), "est. marks kept");
    assert!(TPL.contains("p.saved"), "per-provider saved value rendered");
    assert!(!TPL.contains("p.value"), "per-provider value column dropped");
    assert!(TPL.contains("m.actual_cost"), "per-model actual rendered");
}

#[test]
fn savings_by_model_est_mark_threads_summary_actual_estimated() {
    use serde_json::json;
    let summary = json!({
        "savings": {"requests": 1, "list_known": 1, "baseline_known": 1, "list_usd": 1.0, "baseline_list_usd": 2.0, "saved_list_usd": 1.0},
        "by_model": [
            {"key": "opencode-go/shared-1", "requests": 1, "tokens_in": 10, "tokens_out": 5, "list_usd": 1.0, "actual_usd": 0.5, "actual_estimated": true, "baseline_usd": 2.0, "paired_list_usd": 1.0, "baseline_actual_usd": 1.0, "paired_actual_usd": 0.5, "last_used_ms": 1798300000000i64},
            {"key": "openrouter/exact-1", "requests": 1, "tokens_in": 10, "tokens_out": 5, "list_usd": 1.0, "actual_usd": 0.5, "actual_estimated": false, "baseline_usd": 2.0, "paired_list_usd": 1.0, "baseline_actual_usd": 1.0, "paired_actual_usd": 0.5, "last_used_ms": 1798300000000i64}
        ],
        "by_provider": [], "subscriptions": []
    });
    let calc = duskrouter_server::gui::savings_calc_from_summary(&summary, "7d", "api", &json!({}));
    let est = calc.actual_by_model.iter().find(|r| r.0 == "shared-1").expect("shared-1");
    assert!(est.4, "by_model actual_estimated=true must thread to per-model flag: {est:?}");
    let exact = calc.actual_by_model.iter().find(|r| r.0 == "exact-1").expect("exact-1");
    assert!(!exact.4, "actual_estimated=false stays unmarked: {exact:?}");
}

#[test]
fn savings_by_model_partially_priced_marks_partial_and_hides_saved() {
    use serde_json::json;
    // 4 requests, list_known 1 ($0.42): API list reads partial,
    // Saved hidden — never a complete-looking "$0.42" total.
    let summary = json!({
        "total_requests": 4,
        "savings": {"requests": 1, "list_known": 1, "baseline_known": 1,
            "list_usd": 0.42, "baseline_list_usd": 0.50, "saved_list_usd": 0.08,
            "actual_usd": 0.30, "baseline_actual_usd": 0.50, "saved_actual_usd": 0.20,
            "actual_known": 1, "baseline_actual_known": 1, "estimated": false},
        "by_model": [
            {"key": "conn-a/part-model", "requests": 4, "tokens_in": 400, "tokens_out": 200,
             "list_usd": 0.42, "list_known": 1, "actual_usd": 0.30, "actual_known": 1,
             "baseline_usd": 0.50, "paired_list_usd": 0.42,
             "baseline_actual_usd": 0.50, "paired_actual_usd": 0.30}
        ],
        "by_provider": [], "subscriptions": []
    });
    let calc = duskrouter_server::gui::savings_calc_from_summary(&summary, "7d", "api", &json!({}));
    let row = calc.by_model.iter().find(|r| r.0 == "part-model").expect("part-model");
    assert_eq!(row.4, Some(0.42), "priced sum kept: {row:?}");
    assert!(row.7, "partly priced list must flag partial: {row:?}");
    assert_eq!(row.6, None, "saved from mismatched partials must hide: {row:?}");
    let act = calc.actual_by_model.iter().find(|r| r.0 == "part-model").expect("part actual");
    assert_eq!(act.1, Some(0.30), "priced actual kept: {act:?}");
    assert!(act.5, "partly priced actual must flag partial: {act:?}");
    assert_eq!(act.3, None, "saved_actual from partials must hide: {act:?}");
}

#[test]
fn savings_auto_saved_dash_when_no_paired_and_headline_words() {
    use serde_json::json;
    let summary = json!({"savings": {"requests": 0, "list_known": 0, "baseline_known": 0},
        "by_model": [], "by_provider": [], "subscriptions": []});
    let calc = duskrouter_server::gui::savings_calc_from_summary(&summary, "all", "api", &json!({}));
    assert_eq!(calc.paired_count, 0);
    let gui = include_str!("../src/gui.rs");
    assert!(gui.contains("auto_saved: if calc.paired_count > 0"), "auto Saved tile dashes when nothing comparable");
    assert!(!gui.contains("auto_saved: money2_opt(Some(calc.saved))"), "never $0.00 fake saved");
    assert!(!gui.contains("of API list value [{}]"), "no internal range key in headline");
    assert!(gui.contains("Counted plan usage at API list prices: {} ({})"), "plain range words via range_label, truthful counted-plan wording");
    assert!(!gui.contains("auto-routed rows counted"), "router count not in top caption (moved to Auto router note)");
    assert!(gui.contains("of {} counted"), "count lives in Auto router note");
    assert!(gui.contains("fn savings_all_time_note"), "all-time start note helper");
}

#[test]
fn savings_all_time_note_plain_date_only_for_all() {
    // Date-relative: never time-bombs at a year boundary.
    let tz: chrono_tz::Tz = "America/New_York".parse().unwrap();
    let now_ms = chrono::Utc::now().with_timezone(&tz).timestamp_millis();
    let note = duskrouter_server::gui::savings_all_time_note("all", Some(now_ms));
    assert!(note.starts_with("Since "), "short start words: {note}");
    assert!(note.ends_with("(oldest kept record)"), "oldest-kept caveat: {note}");
    // No seconds: the clock carries exactly one colon (h:mm AM/PM).
    assert_eq!(note.matches(':').count(), 1, "no seconds in the clock: {note}");
    let now_year = chrono::Utc::now().with_timezone(&tz).format("%Y").to_string();
    assert!(!note.contains(&now_year), "current-year note drops the year: {note}");
    let old_year = now_year.parse::<i32>().unwrap() - 2;
    let old_ms = chrono::NaiveDate::from_ymd_opt(old_year, 6, 15)
        .unwrap()
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_local_timezone(tz)
        .unwrap()
        .timestamp_millis();
    let old = duskrouter_server::gui::savings_all_time_note("all", Some(old_ms));
    assert!(old.contains(&old_year.to_string()), "past-year note keeps the year: {old}");
    assert!(duskrouter_server::gui::savings_all_time_note("7d", Some(now_ms)).is_empty(), "bounded ranges no note");
    assert!(duskrouter_server::gui::savings_all_time_note("all", None).is_empty(), "no rows no fake date");
}

#[test]
fn providers_sub_line_short_and_last_used_in_stats() {
    let tpl = include_str!("../templates/providers.html");
    let sub_end = tpl.find("row-summary provider-summary").expect("collapsed provider row summary");
    let sub = &tpl[sub_end..sub_end + 900];
    assert!(sub.contains("ready_label"), "collapsed summary shows readiness");
    assert!(sub.contains("summary_usage_label"), "collapsed summary shows one short usage figure");
    assert!(!sub.contains("p.updated_label"), "no duplicated updated clock in summary: {sub}");
    assert!(!sub.contains("last successful request"), "traffic time not in summary vetted");
    assert!(tpl.contains("p.last_used_label"), "last-used lives in stats line");
    let gui = include_str!("../src/gui.rs");
    assert!(gui.contains("last successful request {}"), "stats line carries the full traffic time");
    assert!(!gui.contains("Working · last successful request"), "sub-line status is short");
}


#[test]
fn savings_decided_merges_and_labels_present() {
    assert!(!TPL.contains("Subscription (period)"), "broken duplicate tile deleted");
    assert!(!TPL.contains(">Class list total</span>"), "class jargon label gone");
    assert!(TPL.contains(">Tokens at API list prices</span>"));
    assert!(TPL.contains(">Really paid</span>"));
    assert!(TPL.contains("Bills: {{ classes_actual_total }}"));
    assert!(TPL.contains("Plan-use estimate"));
    assert!(TPL.contains("Quota tokens per success"), "efficiency quota renamed");
    // Review fixes: headline note counts billed pay-per-use; all-traffic
    // sub-line carries the unsplit plan fee when non-zero; quota cell is
    // a token count with its unit, no $ prefix.
    assert!(!TPL.contains("Pay-per-use is not counted here"), "headline note must not deny billed pay-per-use");
    assert!(TPL.contains("Billed pay-per-use included"), "headline note counts billed pay-per-use");
    assert!(TPL.contains("{{ classes_unsplit_note }}"), "all-traffic sub-line shows unsplit fees");
    assert!(!TPL.contains("${{ e.cost_quota }}"), "quota tokens never $-prefixed");
    assert!(TPL.contains("{{ e.cost_quota }}"), "quota cell shows token count");
    let gui_src = include_str!("../src/gui.rs");
    assert!(gui_src.contains("classes_unsplit_note"), "unsplit note built in gui.rs");
    assert!(gui_src.contains("Unsplit plan fees:"), "unsplit note labelled");
    assert!(gui_src.contains("quota tokens"), "quota value carries its unit");
    assert!(gui_src.contains("no-store"), "shown-once page no-store");
    assert!(gui_src.contains("consume_create_form_token"), "single-use form token consumed");
    assert!(gui_src.contains("That%20key%20was%20already%20created."), "replay plain message");
    let keys_tpl = include_str!("../templates/keys_partial.html");
    assert!(keys_tpl.contains("name=\"form_token\""), "create form carries single-use token");
    // Routers bridge tag shows the display name (Claude), never the raw id;
    // cell.conn keeps the raw id for data-conn/form use.
    let routers_tpl = include_str!("../templates/routers.html");
    assert!(routers_tpl.contains("tag-bridge\">{{ cell.conn_label }}"), "bridge tag shows display name: no raw conn id");
    assert!(routers_tpl.contains("data-conn=\"{{ cell.conn }}\""), "data-conn keeps raw id");
    assert!(gui_src.contains("conn_label:"), "CellView carries conn_label from gui.rs");
    assert!(!TPL.contains(">Actual cost/clean</th>"), "mislabelled efficiency header gone");
    assert!(TPL.contains("data-filter=\"date\">Last used</th>"), "last-used headers use date filter");
    assert!(TPL.contains("p.last_used_sort"), "provider last-used carries epoch sort");
    assert!(TPL.contains("m.last_used_sort"), "model last-used carries epoch sort");
    assert!(!TPL.contains("attributed"), "no jargon attributed on page");
    // Unsplit tile hidden when unknown: guarded block present.
    assert!(TPL.contains("classes_unsplit_plan_fee != \"—\""));
}

/// Findings 1+2: keys table has NO sticky cell (a sticky Actions
/// cell painted over Owner/Profile/Created at 390px), Name is
/// the FIRST column with the menu inside its cell, panel in-flow (static, never
/// absolute inside the scroll box, so it cannot clip) — the menu
/// works with JS off (native <details>) on one key or many,
/// including the last row. Finding 3: the create page (no table)
/// shows its own "Create a key" heading and no leftover
/// explanation paragraph. Finding 4: the two "Really paid"
/// figures have distinct labels (headline counted-only vs
/// token-costs all-traffic) and old caption wording is gone.
#[test]
fn keys_menu_first_column_inflow_and_create_page_trimmed() {
    let keys = include_str!("../templates/keys_partial.html");
    let css = include_str!("../assets/app.css");
    let gui = include_str!("../src/gui.rs");
    // No separate actions column: Name is first in header and
    // row; the menu sits inside the Name cell next to the name.
    let head = keys.split("<tbody>").next().expect("keys thead");
    let pos = |s: &str| head.find(s).unwrap_or_else(|| panic!("{s} in thead"));
    assert!(pos(">Name</th>") < pos(">Owner</th>") && pos(">Owner</th>") < pos(">Profile</th>"), "Name first, Owner/Profile after: {head}");
    assert!(!head.contains("Actions"), "no separate Actions header column: {head}");
    let row = keys.split("{% for k in keys %}").nth(1).expect("keys row loop");
    let row = row.split("</tr>").next().expect("first row");
    assert!(row.contains("data-label=\"Name\" class=\"keys-name-cell\""), "Name is first cell: {row}");
    assert!(!row.contains("keys-action-cell") && !row.contains("data-label=\"Action\""), "no separate action cell: {row}");
    assert!(
        row.find("keys-name-text").expect("name text") < row.find("keys-menu-btn").expect("menu button"),
        "menu inside Name cell next to name text: {row}"
    );
    assert!(css.contains(".keys-table td.keys-name-cell"), "name cell capped so Name+Owner fit 390px");
    // Measured root cause: generic phone rule made thead tr
    // display:block at <=759px, headers left table layout
    // (body Name column 679px, headers 62px, off-by-617px).
    assert!(css.contains(".keys-table thead tr { display: table-row"), "header row forced into table layout");
    // No sticky keys cell anywhere; panel in-flow (static).
    assert!(!css.contains("td.keys-action-cell { position: sticky"), "no sticky action cell");
    assert!(!css.contains(".keys-table thead th:last-child"), "no sticky last header cell");
    assert!(!css.contains(".keys-menu-panel { position: static"), "dead in-flow override removed from app.css");
    let enhance = include_str!("../assets/enhance.css");
    assert!(enhance.contains(".keys-menu-panel { position: absolute"), "shipping menu panel is the absolute overlay (enhance.css)");
    assert!(enhance.contains("right: calc(100%"), "menu opens beside its button, never below the last row");
    // Create page: dedicated create-details disclosure with a direct link; no intro paragraph.
    assert!(keys.contains("id=\"create-key-details\""), "create details disclosure present");
    assert!(keys.contains("class=\"row-card key-create-details\""), "create details class present");
    assert!(keys.contains("<summary><a href=\"/gui/api-keys/new\">Create a key</a></summary>"), "create page has its own heading link");
    assert!(!keys.contains("Addresses and keys, profiles, and backup stay"), "create/list intro paragraph dropped");
    // Savings finding 4: distinct Really paid labels, old wording gone.
    assert!(TPL.contains(">Really paid (all traffic)</span>"), "token-costs tile renamed distinct");
    assert_eq!(TPL.matches(">Really paid</span>").count(), 1, "exactly one bare Really paid tile (headline)");
    assert!(!gui.contains("Actual cost = what you really paid"), "old basis caption wording gone");
    assert!(gui.contains("At API list prices = usage valued at published API list prices"), "caption matches current tiles");
    // No "(caption above)" pointers; each tile note self-contained.
    assert!(!TPL.contains("(caption above)"), "no caption-above pointers left");
    for seg in TPL.split("savings-fig-note\">").skip(1) {
        let note = seg.split('<').next().unwrap_or("");
        assert!(note.chars().count() <= 90, "fig-note self-contained <=90 chars: {note:?}");
    }
    // Old delivery sentence reworded truthfully (counted plan usage).
    assert!(!gui.contains("Your subscriptions delivered"), "old delivered sentence gone");
    assert!(gui.contains("Counted plan usage at API list prices"), "truthful counted-plan headline");
    // Negative money leads with the minus.
    assert!(gui.contains("format!(\"-${:.2}\"") && gui.contains("format!(\"-${:.4}\""), "negative money as -$X");
    assert!(!gui.contains("\"$-0.0040\"") && !TPL.contains("$-"), "no $- negative money anywhere");
}

/// sv-2026-12-28 (user report 1): no "shop price(s)" wording anywhere user
/// sees on Savings. The exact requested label is "At API list prices".
#[test]
fn savings_says_api_list_prices_never_shop_prices() {
    let low = TPL.to_ascii_lowercase();
    assert!(!low.contains("shop"), "no shop wording left in savings.html");
    assert!(TPL.contains(">At API list prices</span>"), "headline tile is the user's words");
    assert!(TPL.contains(">Saved vs API list prices</span>"), "saved tile matches");
    assert!(TPL.contains(">Tokens at API list prices</span>"), "classes tile matches");
    assert!(TPL.contains(">Routed, API list prices</span>"), "auto-router tile matches");
    assert!(TPL.contains(">Model</th>") && !TPL.contains(">Candidate</th>"), "efficiency first column is Model, not Candidate");
    assert!(TPL.contains(">Kind of work</th>") && !TPL.contains(">Stratum</th>"), "efficiency second column is Kind of work, not Stratum");
    let gui = include_str!("../src/gui.rs");
    assert!(!gui.to_ascii_lowercase().contains("shop"), "no shop wording left in gui.rs user strings");
    assert!(gui.contains("Counted plan usage at API list prices"), "headline sentence matches tiles");
    assert!(gui.contains("At API list prices = usage valued at published API list prices"), "caption matches tiles");
    assert!(gui.contains("Token type (API list price)"), "classes explanation matches");
}

/// sv-2026-12-28 (user report 3): every <details> inside the 60s-polled
/// savings body must carry a stable key the app.js open-state memory
/// restores after each innerHTML swap, so a pane the user opened stays
/// open until they close it. Unkeyed disclosures reset closed on swap.
#[test]
fn savings_polled_details_are_keyed_for_open_memory() {
    // Both details inside #savings-live carry data-open-key.
    for id in ["id=\"savings-how\"", "id=\"savings-detail\""] {
        let pos = TPL.find(id).unwrap_or_else(|| panic!("{id} present"));
        let tag_start = TPL[..pos].rfind("<details").expect("details tag before id");
        let tag_end = TPL[pos..].find('>').expect("tag close") + pos;
        let tag = &TPL[tag_start..=tag_end];
        assert!(tag.contains("data-open-key"), "keyed open-memory on {id}: {tag}");
    }
    // The efficiency "How this is calculated" disclosure is inside the
    // polled body too and must be keyed (it has no id today).
    let eff = TPL.find("id=\"efficiency-card\"").expect("efficiency card");
    let how_tail = &TPL[eff..];
    let tag_start = how_tail.find("<details").expect("efficiency details");
    let tag_end = how_tail[tag_start..].find('>').expect("tag close") + tag_start;
    let tag = &how_tail[tag_start..=tag_end];
    assert!(tag.contains("data-open-key"), "keyed open-memory on efficiency disclosure: {tag}");
    // app.js restores keyed details after swaps (wireOpenMemory wired in
    // afterSwap + boot) and persists toggles in sessionStorage.
    let app = include_str!("../assets/app.js");
    assert!(app.contains("data-open-key"), "app.js remembers keyed details");
    assert!(app.contains("dr-open-key:"), "open state stored per key");
}

/// Grouped-only plan (spec § Plain-language explanations): Savings
/// `#savings-how` explains fees/saved in plain terms and Routers gains a
/// `routers-how` disclosure; neither new copy uses banned jargon.
#[test]
fn plain_language_calculation_explanations_present() {
    let routers_tpl = include_str!("../templates/routers.html");
    let how_start = TPL.find("id=\"savings-how\"").expect("savings-how details");
    let how_end = TPL[how_start..]
        .find("</details>")
        .expect("savings-how close")
        + how_start;
    let how = &TPL[how_start..how_end];
    assert!(how.contains("plan fees for the period"), "savings-how explains really paid as plan fees for the period: {how}");
    assert!(how.contains("published API prices"), "savings-how explains saved at published API prices: {how}");
    assert!(routers_tpl.contains("data-open-key=\"routers-how\""), "routers-how disclosure present");
    assert!(routers_tpl.contains("5-hour or weekly limit"), "routers-how explains plan limits");
    // Banned terms only in the new copy (whole files pre-date this task
    // with e.g. a server-side cache comment, so scope to the new text).
    let savings_new_start = how.find("In plain terms:").expect("plain-terms savings paragraph");
    let savings_new = &how[savings_new_start..];
    let routers_start = routers_tpl.find("data-open-key=\"routers-how\"").expect("routers-how start");
    let routers_end = routers_tpl[routers_start..]
        .find("</details>")
        .expect("routers-how close")
        + routers_start;
    let routers_new = &routers_tpl[routers_start..routers_end];
    for banned in ["shop", "model ref", "server-side", "opencode-go/", " lan "] {
        assert!(!savings_new.to_ascii_lowercase().contains(banned), "savings new copy bans {banned:?}: {savings_new}");
        assert!(!routers_new.to_ascii_lowercase().contains(banned), "routers new copy bans {banned:?}: {routers_new}");
    }
}
