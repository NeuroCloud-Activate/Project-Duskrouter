//! Task 3 (phone tables): activity.html must emit a `table.grid`
//! per the Grid contract (plan 2026-12-26-phone-tables), with the
//! sharing-weights rows moved to their own closed plain-table
//! section (htmx refresh intact) and the server filter form +
//! export links in one closed "All history and export" section.

const ACT: &str = include_str!("../templates/activity.html");
const ACT_GROUP: &str = include_str!("../templates/activity_group.html");

/// The slice of the template that is the grid table itself.
fn grid_slice() -> &'static str {
    let start = ACT.find("id=\"grid-activity\"").expect("grid-activity table present");
    let start = ACT[..start].rfind("<table").expect("grid table tag present");
    let rest = &ACT[start..];
    let end = rest.find("</table>").expect("grid table closes");
    &rest[..end]
}

#[test]
fn grid_table_present_per_contract() {
    let grid = grid_slice();
    assert!(ACT.contains("class=\"grid-wrap\""), "grid-wrap div present");
    assert!(ACT.contains("tabindex=\"0\""), "grid-wrap focusable");
    assert!(grid.contains("class=\"grid\""), "table carries grid class");
    assert!(grid.contains("data-grid"), "table carries data-grid");
}

#[test]
fn visible_columns_in_spec_order() {
    let grid = grid_slice();
    let heads = ["Time", "Caller", "Model", "Level", "Result", "Provider", "Tokens", "API list", "Actual cost", "Saved"];
    let mut prev = 0usize;
    for h in heads {
        let needle = format!(">{h}<");
        let pos = grid.find(&needle).unwrap_or_else(|| panic!("visible heading {h} present"));
        assert!(pos > prev, "heading {h} in spec order");
        prev = pos;
    }
    // No colspan rows inside a grid (contract).
    assert!(!grid.contains("colspan"), "no colspan inside grid");
}

#[test]
fn detail_headings_present() {
    let grid = grid_slice();
    // Merged Routing column (Why · Judge · How it was picked) replaced the
    // three separate detail columns; four detail columns remain.
    assert!(grid.matches("data-detail").count() >= 4, "at least four detail columns");
    for h in ["Routing", "What was tried", "Time to first reply", "Router", "Tokens in/out", "Overhead"] {
        assert!(grid.contains(h), "heading {h} present");
    }
    assert!(!grid.contains("Why this difficulty"), "empty prob_note heading gone");
    // Merged Routing cell carries the judge chain; full prob_note rides on
    // the cell for hover/tap and in the expanded detail row.
    assert!(grid.contains("row.routing_summary"), "merged routing summary rendered");
    assert!(grid.contains("row.prob_note"), "prob_note judge detail rendered");
    assert!(ACT_GROUP.contains("row.judge_summary"), "short judge_summary in group detail fragment");
    assert!(grid.contains("data-detail-text"), "full judge detail carried for hover/tap");
    assert!(grid.contains(">Routing<"), "merged routing heading present");
    assert!(!grid.contains(">Judge<"), "separate Judge heading gone");
    assert!(!grid.contains(">How it was picked<"), "separate How-it-was-picked heading gone");
}

#[test]
fn time_cell_data_sort_keeps_newest_first() {
    // 12-hour text sort misorders AM/PM: Time is numeric, no filter,
    // and data-sort is row position (newest highest).
    assert!(ACT.contains("<th data-type=\"num\">Time</th>"), "Time th numeric, no filter");
    assert!(
        ACT.contains("data-sort=\"{{ rows.len() - loop.index0 }}\""),
        "Time data-sort numeric position, newest highest"
    );
    assert!(!ACT.contains("data-sort=\"{{ row.time }}\""), "12-hour string not used for sort");
}

#[test]
fn caller_column_after_time_wired() {
    // Heading order asserted in visible_columns_in_spec_order;
    // here the th contract and the row rendering.
    assert!(
        ACT.contains("<th data-type=\"text\" data-filter=\"select\">Caller</th>"),
        "Caller th text+select"
    );
    assert!(
        ACT.contains("{% if row.caller_label != \"\" %}{{ row.caller_label }}{% else %}—{% endif %}"),
        "Caller cell renders caller_label, dash when empty"
    );
}

#[test]
fn why_and_tokens_detail_wired_provider_not_duplicated() {
    assert!(ACT_GROUP.contains("row.why"), "Why detail uses row.why");
    assert!(ACT.contains("row.tokens_label"), "Tokens in/out detail wired");
    assert!(
        !ACT.contains("act-provider"),
        "provider span removed from Model cell (Provider column has it)"
    );
}

#[test]
fn group_rows_carry_lazy_detail_href_and_no_server_detail_rows() {
    assert!(ACT.contains("data-group-href"), "group rows carry lazy detail href");
    assert!(ACT.contains("row.count"), "group rows render count badge");
    assert!(ACT.contains("row.count > 1"), "count badge only for multi-member groups");
    assert!(!grid_slice().contains("act-detail"), "grid slice has no server detail rows");
    assert!(!grid_slice().contains("colspan"), "grid slice has no colspan");
}

#[test]
fn history_and_export_in_one_closed_section() {
    assert!(ACT.contains("<summary>All history and export</summary>"), "plain-words summary");
    assert!(
        ACT.contains("<details class=\"card activity-filter disclosure\">"),
        "filter section closed (no open attribute)"
    );
    assert!(!ACT.contains("activity-filter\" open"), "filter section not open by default");
    // Server filter form and export links live inside that section.
    let start = ACT.find("<summary>All history and export</summary>").unwrap();
    let rest = &ACT[start..];
    let end = rest.find("</details>").expect("history section closes");
    let section = &rest[..end];
    assert!(section.contains("id=\"activity-filter-form\""), "server filter form inside section");
    assert!(section.contains("csv_href"), "CSV export link inside section");
    assert!(section.contains("jsonl_href"), "text-list export link inside section");
}

#[test]
fn weights_in_own_closed_plain_section_refresh_intact() {
    assert!(
        ACT.contains("<details class=\"card disclosure\">\n<summary>Sharing in groups</summary>"),
        "weights in own closed section"
    );
    // Refresh target and cadence unchanged.
    assert!(ACT.contains("id=\"activity-weights-body\""), "htmx target kept");
    assert!(ACT.contains("hx-get=\"/gui/activity/weights\""), "htmx source kept");
    assert!(ACT.contains("hx-trigger=\"every 60s\""), "60s refresh kept");
    assert!(ACT.contains("hx-swap=\"innerHTML\""), "innerHTML swap kept");
    // And it is outside the grid table.
    assert!(!grid_slice().contains("activity-weights-body"), "weights not inside grid");
}

#[test]
fn unknown_and_est_marks_kept() {
    assert!(ACT.contains("—"), "unknown values show an em dash");
    assert!(ACT.contains("est-mark"), "estimated-cost mark kept");
}

#[test]
fn cost_columns_split_list_and_actual() {
    assert!(ACT.contains("row.list_label"), "API list value wired");
    assert!(ACT.contains("row.actual_label"), "actual cost value wired");
    assert!(
        ACT.contains("{% if row.actual_est_mark %} <span class=\"est-mark\">est.</span>{% endif %}"),
        "actual estimated mark wired exactly"
    );
}

#[test]
fn auto_populated_filters_wired() {
    // Merged Routing column is typed text (why/judge/rule wordings vary);
    // the former Why / How it was picked selects are gone.
    assert!(
        ACT.contains("<th data-type=\"text\" data-filter=\"text\">Routing</th>"),
        "Routing th text filter"
    );
    assert!(
        !ACT.contains(">Why</th>") && !ACT.contains(">How it was picked</th>"),
        "separate Why / How it was picked columns gone"
    );
    // Overhead is a numeric column, no filter.
    assert!(
        ACT.contains("<th data-type=\"num\">Overhead</th>"),
        "Overhead th numeric, no filter"
    );
    // Long free text stays typed.
    assert!(
        ACT.contains("<th data-detail data-type=\"text\" data-filter=\"text\">What was tried</th>"),
        "What was tried th still text"
    );
}

const MODELS: &str = include_str!("../templates/models.html");

#[test]
fn models_filters_auto_populated() {
    assert!(
        MODELS.contains("<th data-detail data-type=\"tags\" data-filter=\"tags\">Providers</th>"),
        "Providers th tags"
    );
    assert!(
        MODELS.contains("<th data-detail data-type=\"tags\" data-filter=\"tags\">Modalities</th>"),
        "Modalities th tags (Can do renamed)"
    );
    assert!(!MODELS.contains(">Can do<"), "Can do label gone from models template");
    assert!(!MODELS.contains(">List price<"), "List price filter column removed (duplicates API list /1M)");
    assert!(
        MODELS.contains("<th data-detail data-type=\"text\" data-filter=\"date\">Last used</th>"),
        "Last used th date"
    );
    assert!(
        MODELS.contains("data-sort=\"{{ m.last_used_sort.unwrap_or(0) }}\""),
        "Last used cell epoch data-sort"
    );
}

const ROUTERS: &str = include_str!("../templates/routers.html");

#[test]
fn routers_both_remove_buttons_labelled() {
    // Model x removes one cell (line stays); line x removes the
    // whole line. Different ops, so both stay, labelled apart.
    assert!(
        ROUTERS.contains("title=\"Remove model only (line stays)\""),
        "model remove tooltip distinct"
    );
    assert!(
        ROUTERS.contains("title=\"Delete whole line (all models)\""),
        "line remove tooltip distinct"
    );
    assert!(ROUTERS.contains("line-actions"), "compact line-actions row present");
}

#[test]
fn review_fix_templates_wired() {
    // No-price sentinel: priced rows keep numeric data-sort, no-price rows
    // emit no data-sort so the display "—" governs filters (sort still can
    // use display text for this column via the template guard).
    assert!(
        MODELS.contains("{% if m.list_label != \"—\" %} data-sort=\"{{ m.list_sort_label }}\""),
        "API list data-sort only when priced (no sentinel -1)"
    );
    // Expand control sits OUTSIDE the model field (field wraps full-width
    // under it so long model names stay visible), not a lone actions row.
    assert!(
        ROUTERS.contains("class=\"model-select\"") && !ROUTERS.contains("cell-custom-btn"),
        "model drop-down kept; explicit custom-model button removed (#23)"
    );
    assert!(
        !ROUTERS.contains("cell-actions"),
        "lone cell-actions row removed"
    );
    assert!(
        !ROUTERS.contains(">bridge</span>"),
        "hardcoded bridge literal removed"
    );
    // First-column long values must stay visible/wrap, not ellipsis.
    let enhance = include_str!("../assets/enhance.css");
    assert!(
        enhance.contains("table.grid td:first-child"),
        "enhance.css pins first-column wrap"
    );
    assert!(
        enhance.contains("flex: none")
            || enhance.contains("flex-basis: auto")
            || enhance.contains("flex: 0 0 auto"),
        "cell-actions no longer forces own row"
    );
    assert!(
        !enhance.contains("section.tier-simple {"),
        "dead section.tier-* rules removed"
    );
}
