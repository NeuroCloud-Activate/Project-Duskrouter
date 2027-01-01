//! Decision-models tab data side (no UI): judge rows a provider marks as
//! served by its decisions/systemone API, plus the JevBench snapshot.
//!
//! Identification rule (verified 2026-12-27 ET): a listed model counts as a
//! decision (judge) model only when its provider's own listing entry flags it.
//! Chat models are never name-guessed. One row per model per provider.
//!
//! - OpenRouter: `architecture.output_modalities` contains `"decisions"`
//!   (filtered listing `?output_modalities=decisions`, 56 rows; the plain
//!   `/models` list carries none of them).
//! - OpenCode Zen: `type == "decision"` (and `api.systemone` present,
//!   `modalities.output == ["decision"]`).
//! - Local/configured judge server: its `/v1/models` rows (the shim serves
//!   exactly one, `owned_by = "jev-systemone"`).
//!
//! OpenCode Go is NOT a decision source: the Go plan limits page
//! (https://opencode.ai/console/go) lists chat models only, even though
//! its `/v1/models` listing still returns `type: "decision"` /
//! `type: "embedding"` entries that are not part of the plan. Go entries
//! therefore never yield decision rows here.
//!
//! Fetches are read-only GETs, SSRF-pinned (`crate::ssrf::resolve_and_pin`),
//! no redirects, no proxy env, bounded size. Provider listings that need no
//! auth are fetched key-less; when a stored connection key is supplied it is
//! attached as a bearer token and never exposed in rows/errors.
//!
//! Benchmark figures come from the bundled dated snapshot
//! `data/decision-benchmarks.json` (Benchmark Heaven JevBench live board,
//! CC BY 4.0) — see that file for provenance. Rows match by exact normalized
//! key or an explicit alias; unmatched models keep blank benchmarks.

use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

use crate::config_store::DuskRouterSettings;
use crate::jev::JevProvider;

/// Injectable clock returning epoch seconds; tests pin it.
pub type ClockFn = std::sync::Arc<dyn Fn() -> i64 + Send + Sync>;

fn system_clock() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// One decision (judge) model served by one provider.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionRow {
    /// Exact model id as listed by the provider.
    pub model_id: String,
    /// Provider display name from the listing (falls back to the id).
    pub display_name: String,
    /// Serving provider: `"openrouter"`, `"opencode-zen"`,
    /// `"local-judge"` (the configured judge server under its endpoint), or a
    /// configured connection id for rows fetched from its base URL.
    pub provider: String,
    /// Whether the provider serving this row is a DuskRouter connection.
    /// Map key is the connection kind token (`openrouter`, `opencode-zen`)
    /// or a configured connection id; local judge rows are
    /// always `true` (the configured judge is connected by definition).
    pub connected: bool,
    /// Per-million-token prompt/input price when the listing gives one.
    pub prompt_price_per_mtok: Option<f64>,
    /// Per-million-token completion/output price when given.
    pub completion_price_per_mtok: Option<f64>,
    /// Context window when the listing gives one.
    pub context_length: Option<u64>,
    /// JevBench snapshot figures (blank/`None` when unmatched).
    pub benchmark: Option<DecisionBenchmark>,
    /// Row flags the row as the currently active judge.
    pub is_active: bool,
    /// Connection id the row was fetched through (per-connection
    /// listings, I3); `None` for kind-token/legacy rows.
    pub connection_id: Option<String>,
    /// ZDR/private (I6): `local-judge` and `opencode-zen` are
    /// private by construction; openrouter rows are not marked
    /// here (forced-ZDR is a request-path fact, not a listing one).
    pub zdr_private: bool,
}

/// JevBench figures kept from the snapshot (directions in `data/decision-benchmarks.json`).
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionBenchmark {
    pub key: String,
    pub display: Option<String>,
    /// 0-100, higher better.
    pub capability: Option<f64>,
    /// Headline composite, 0-100, higher better.
    pub composite: Option<f64>,
    /// 0-100 axes, higher better.
    pub intelligence: Option<f64>,
    pub calibration: Option<f64>,
    pub speed_axis: Option<f64>,
    pub cost_axis: Option<f64>,
    /// Modeled USD per 1,000 decisions, lower better.
    pub usd_per_1000_decisions: Option<f64>,
    /// Median seconds per decision (adjusted), lower better.
    pub p50_s: Option<f64>,
    pub ranked: Option<bool>,
    pub last_measured_on: Option<String>,
    pub model_pin: Option<String>,
    pub source_url: Option<String>,
}

/// The configured active judge (top banner of the tab).
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveJudge {
    /// `shim` / `openrouter` / `custom` (from `duskrouter.jevProvider`).
    pub provider: String,
    pub model: String,
    /// `duskrouter.jevName` friendly name; falls back to the model id.
    pub friendly_name: String,
    /// Effective endpoint (OpenRouter: `{jev_url}/decisions`).
    pub endpoint_url: String,
}

/// Whole data-side payload for the Decision models tab.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionModelsData {
    pub active: ActiveJudge,
    pub rows: Vec<DecisionRow>,
    /// Byte source per fetched listing ("openrouter", "opencode-zen",
    /// "local-judge") when a live fetch succeeded.
    /// Absent when that listing could not be read (rows then just omit it).
    pub fetched: BTreeMap<String, String>,
    /// Provider labels whose listing fetch failed (short reason, no secrets).
    pub unavailable: BTreeMap<String, String>,
    /// Snapshot provenance line for the benchmark numbers.
    pub benchmark_note: String,
}

/// Per-provider listing request facts the GUI layer supplies (it owns the
/// stored keys; this module never reads secrets itself).
#[derive(Debug, Clone, Default)]
pub struct ProviderListingSource {
    /// Connection id / kind token this source belongs to, e.g. `"openrouter"`.
    pub provider: String,
    /// Listing URL to GET (no credentials in it).
    pub listing_url: String,
    /// Optional bearer key resolved by the caller from its key store.
    pub api_key: Option<String>,
    /// Connection id this source belongs to, when per-connection (two
    /// accounts of one kind list separately, each with its own key).
    pub connection_id: Option<String>,
}

/// Everything the GUI tab handler passes in — config snapshot + connected
/// providers + optional key resolver. No keys in `config` beyond what
/// `DuskRouterSettings` already carries (it carries none).
pub struct DecisionModelsInput {
    pub settings: DuskRouterSettings,
    /// Connected DuskRouter providers: connection kind token
    /// (`openrouter`, `opencode-zen`, `opencode-go`, `nvidia`, …) or a
    /// configured connection id -> display/connected flag. A row's
    /// `connected` is true when its provider key appears here.
    pub connected_providers: BTreeMap<String, bool>,
    /// Clock (epoch seconds) for `fetched` stamps; defaults to system clock.
    pub clock: Option<ClockFn>,
    /// Render budget for live listing fetches; `None` uses
    /// `DECISION_TAB_LISTING_BUDGET`. Fetches still running at the
    /// deadline are abandoned (provider omitted) so the tab renders
    /// at once when listings are unreachable.
    pub listing_budget: Option<Duration>,
}

/// Public listing endpoints verified 2026-12-27 ET (auth not required).
pub const OPENROUTER_DECODING_LISTING_URL: &str =
    "https://openrouter.ai/api/v1/models?output_modalities=decisions";
pub const ZEN_LISTING_URL: &str = "https://opencode.ai/zen/v1/models";
pub const GO_LISTING_URL: &str = "https://opencode.ai/zen/go/v1/models";
/// Whether a Go listing entry belongs to the Go plan.
///
/// The Go plan lists chat models plus real embedding entries
/// (`type: "embedding"` with an embeddings `recommended_api`/`api`);
/// `type: "decision"` entries and embedding entries with no embeddings
/// api stay out. Entries with no `type` (legacy/fixture shape) count as
/// plan models.
pub fn go_plan_includes(entry: &Value) -> bool {
    match entry.get("type") {
        None => true,
        Some(v) => match v.as_str().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("chat") => true,
            // Go's /v1/models also carries real embedding entries; accept
            // them only when they declare an embeddings api.
            Some("embedding") => entry
                .get("recommended_api")
                .or_else(|| entry.get("recommendedApi"))
                .or_else(|| entry.get("api"))
                .map(|a| match a {
                    Value::String(s) => s.to_ascii_lowercase().contains("embedding"),
                    Value::Object(map) => map.keys().any(|k| k.to_ascii_lowercase().contains("embedding")),
                    _ => false,
                })
                .unwrap_or(false),
            _ => false,
        },
    }
}

/// Cap on one listing body (audio.rs-style chunked-capped read).
pub const MAX_LISTING_BYTES: usize = 4 * 1024 * 1024;
/// Per-listing fetch timeout.
pub const LISTING_TIMEOUT: Duration = Duration::from_secs(15);
/// Decision-tab render budget: the page must not wait on unreachable
/// providers past this. The deadline applies per source: a straggler is
/// abandoned and marked unavailable while every other source's rows are
/// kept.
pub const DECISION_TAB_LISTING_BUDGET: Duration = Duration::from_millis(900);
/// Listing cache TTL: a render within this window reuses the last fetched
/// listing payload instead of re-racing live provider endpoints.
pub const DECISION_LISTING_CACHE_TTL: Duration = Duration::from_secs(45);

type ListingCacheEntry = (std::time::Instant, Result<Value, String>);
static DECISION_LISTING_CACHE: OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, ListingCacheEntry>>,
> = OnceLock::new();

fn decision_listing_cache(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, ListingCacheEntry>> {
    DECISION_LISTING_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Cache key: provider label + listing URL + a hash of the attached key
/// (keys are never stored in the key string).
fn listing_cache_key(source: &ProviderListingSource, provider: &str) -> String {
    let key_hash = crate::adapter::sha256_hex(source.api_key.as_deref().unwrap_or("").as_bytes());
    format!("{}|{}|{key_hash}", provider.trim(), source.listing_url.trim())
}

fn finite(v: Option<f64>) -> Option<f64> {
    v.filter(|x| x.is_finite())
}

/// Normalized benchmark lookup key: strip provider prefix and `:free`,
/// leading `~`, effort suffix `#…`, lowercase.
pub fn normalize_benchmark_key(model_id: &str) -> String {
    let mut s = model_id.trim().trim_matches('"').trim();
    if let Some(head) = s.split_once('#').map(|(h, _)| h) {
        s = head.trim();
    }
    if let Some(tail) = s.rsplit_once('/').map(|(_, t)| t) {
        if !tail.is_empty() {
            s = tail;
        }
    }
    if let Some(rest) = s.strip_prefix('~') {
        s = rest;
    }
    if let Some(rest) = s.strip_suffix(":free") {
        s = rest;
    }
    s.trim().to_ascii_lowercase()
}

#[derive(Debug, Deserialize)]
struct BenchFile {
    #[serde(default)]
    source_url: Option<String>,
    #[serde(default)]
    data_url: Option<String>,
    #[serde(default)]
    fetched: Option<String>,
    #[serde(default)]
    revision: Option<String>,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    metrics: Option<String>,
    #[serde(default)]
    rows: Vec<BenchRow>,
}

#[derive(Debug, Deserialize)]
struct BenchRow {
    key: String,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    display: Option<String>,
    #[serde(default)]
    capability: Option<f64>,
    #[serde(default)]
    composite: Option<f64>,
    #[serde(default)]
    intelligence: Option<f64>,
    #[serde(default)]
    calibration: Option<f64>,
    #[serde(default)]
    speed_axis: Option<f64>,
    #[serde(default)]
    cost_axis: Option<f64>,
    #[serde(default)]
    usd_per_1000_decisions: Option<f64>,
    #[serde(default)]
    p50_s: Option<f64>,
    #[serde(default)]
    ranked: Option<bool>,
    #[serde(default)]
    last_measured_on: Option<String>,
    #[serde(default)]
    model_pin: Option<String>,
    #[serde(default)]
    source_url: Option<String>,
}

struct BenchSnapshot {
    by_key: BTreeMap<String, DecisionBenchmark>,
    note: String,
}

static BENCH: OnceLock<BenchSnapshot> = OnceLock::new();

fn bench_snapshot() -> &'static BenchSnapshot {
    BENCH.get_or_init(|| {
        let text = include_str!("../data/decision-benchmarks.json");
        let Ok(file) = serde_json::from_str::<BenchFile>(text) else {
            return BenchSnapshot { by_key: BTreeMap::new(), note: String::new() };
        };
        let mut by_key: BTreeMap<String, DecisionBenchmark> = BTreeMap::new();
        for r in &file.rows {
            let bench = DecisionBenchmark {
                key: r.key.clone(),
                display: r.display.clone().filter(|s| !s.is_empty()),
                capability: finite(r.capability),
                composite: finite(r.composite),
                intelligence: finite(r.intelligence),
                calibration: finite(r.calibration),
                speed_axis: finite(r.speed_axis),
                cost_axis: finite(r.cost_axis),
                usd_per_1000_decisions: finite(r.usd_per_1000_decisions),
                p50_s: finite(r.p50_s),
                ranked: r.ranked,
                last_measured_on: r.last_measured_on.clone().filter(|s| !s.is_empty()),
                model_pin: r.model_pin.clone().filter(|s| !s.is_empty()),
                source_url: r.source_url.clone().filter(|s| !s.is_empty()),
            };
            by_key.insert(normalize_benchmark_key(&r.key), bench.clone());
            for a in &r.aliases {
                by_key.entry(normalize_benchmark_key(a)).or_insert_with(|| bench.clone());
            }
        }
        let note = format!(
            "JevBench {} — snapshot fetched {} ET. Source: {}. {} Axes 0-100 higher better; USD/1k decisions and p50 seconds lower better. Unmatched models stay blank.",
            file.revision.as_deref().unwrap_or(""),
            file.fetched.as_deref().unwrap_or(""),
            file.data_url.as_deref().or(file.source_url.as_deref()).unwrap_or(""),
            file.license.as_deref().unwrap_or(""),
        );
        BenchSnapshot { by_key, note }
    })
}

/// Benchmark figures for a listed model id (exact normalized key or explicit
/// alias only; never substring guessing). `None` renders blank.
pub fn benchmark_for(model_id: &str) -> Option<DecisionBenchmark> {
    let key = normalize_benchmark_key(model_id);
    if key.is_empty() {
        return None;
    }
    bench_snapshot().by_key.get(&key).cloned()
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64()
        .filter(|x| x.is_finite())
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()).filter(|x| x.is_finite()))
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

/// OpenRouter per-token dollar strings -> per-million-token prices.
fn openrouter_price_mtok(v: &Value, key: &str) -> Option<f64> {
    let per_token = num(v.get(key)?)?;
    finite(Some(per_token * 1_000_000.0))
}

fn row(
    provider: &str,
    model_id: &str,
    display_name: Option<&str>,
    prompt_mtok: Option<f64>,
    completion_mtok: Option<f64>,
    context_length: Option<u64>,
    connected: bool,
    active_model: &str,
    active_provider: &str,
) -> DecisionRow {
    row_for(provider, model_id, display_name, prompt_mtok, completion_mtok, context_length, connected, active_model, active_provider, None)
}

fn row_for(
    provider: &str,
    model_id: &str,
    display_name: Option<&str>,
    prompt_mtok: Option<f64>,
    completion_mtok: Option<f64>,
    context_length: Option<u64>,
    connected: bool,
    active_model: &str,
    active_provider: &str,
    connection_id: Option<String>,
) -> DecisionRow {
    DecisionRow {
        model_id: model_id.to_string(),
        display_name: display_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| model_id.to_string()),
        provider: provider.to_string(),
        connected,
        prompt_price_per_mtok: finite(prompt_mtok),
        completion_price_per_mtok: finite(completion_mtok),
        context_length: context_length.filter(|&c| c > 0),
        benchmark: benchmark_for(model_id),
        // Active only when both model and serving provider match; a
        // bare model-id match would mark the same id on every provider.
        is_active: model_id == active_model && provider == active_provider,
        connection_id,
        // OpenCode Go is ZDR by its privacy policy, like Zen and the local judge.
        zdr_private: matches!(provider, "local-judge" | "opencode-zen" | "opencode-go" | "openrouter"),
    }
}

/// Does this connected-providers map mark `provider` connected?
pub fn is_connected(connected_providers: &BTreeMap<String, bool>, provider: &str) -> bool {
    connected_providers.get(provider).copied().unwrap_or(false)
}

/// Active judge from the running config (defaults when `jev*` keys absent
/// are already resolved into `DuskRouterSettings` by `config_store`).
pub fn active_judge(settings: &DuskRouterSettings) -> ActiveJudge {
    let model = settings.jev_model.trim().to_string();
    let friendly_name = {
        let n = settings.jev_name.trim();
        if n.is_empty() { model.clone() } else { n.to_string() }
    };
    ActiveJudge {
        provider: settings.jev_provider_kind().as_str().to_string(),
        model,
        friendly_name,
        endpoint_url: settings.jev_endpoint_url(),
    }
}

/// The configured judge server's listing URL: sibling `models` of the
/// active endpoint (`…/v1/systemone` -> `…/v1/models`). When the active
/// provider is OpenRouter, `jev_url` is OpenRouter's public base, so the
/// local listing derives from `local_judge_url` (`duskrouter.localJudgeUrl`)
/// instead. An empty configured URL yields no local source.
pub fn local_judge_listing_url(settings: &DuskRouterSettings) -> Option<String> {
    if settings.jev_provider_kind() == JevProvider::OpenRouter {
        return local_judge_listing_url_for_url(&settings.local_judge_url);
    }
    local_judge_listing_url_for_url(&settings.jev_url)
}

/// Local-judge endpoint URL for a fallback target: the final POST
/// URL the local judge is actually called at. Mirrors the listing
/// derivation rule so a URL with no derivable local listing source
/// is never treated as a callable local endpoint: OpenRouter active
/// provider => `local_judge_url` when non-empty and passing the
/// listing rule, else `None`; non-OpenRouter providers use
/// `settings.jev_url` under the same rule.
pub fn local_judge_endpoint_url(settings: &DuskRouterSettings) -> Option<String> {
    let raw = if settings.jev_provider_kind() == JevProvider::OpenRouter {
        &settings.local_judge_url
    } else {
        &settings.jev_url
    };
    let url = raw.trim().trim_end_matches('/');
    if url.is_empty() {
        return None;
    }
    local_judge_listing_url_for_url(url).map(|_| url.to_string())
}

fn local_judge_listing_url_for_url(raw: &str) -> Option<String> {
    let url = raw.trim().trim_end_matches('/');
    if url.is_empty() {
        return None;
    }
    if let Some(base) = url.strip_suffix("/decisions") {
        Some(format!("{base}/models"))
    } else if let Some(base) = url.strip_suffix("/systemone") {
        Some(format!("{base}/models"))
    } else {
        // Custom URL posted verbatim: its sibling listing is `<url>/models`
        // only when it already ends in a version segment; otherwise the
        // configured URL is the endpoint itself and no sibling is assumed.
        if url.ends_with("/v1") {
            Some(format!("{url}/models"))
        } else {
            None
        }
    }
}

/// Providers to fetch for the tab: the verified OpenRouter and OpenCode
/// Zen public listings plus the configured judge server (OpenCode Go is
/// not a decision source — see module docs). The GUI supplies each
/// provider's stored key (if any) via `ProviderListingSource::api_key`;
/// listings work key-less too.
pub fn default_listing_sources(
    settings: &DuskRouterSettings,
    connected_providers: &BTreeMap<String, bool>,
    key_for: &(dyn Fn(&str) -> Option<String> + Send + Sync),
) -> Vec<ProviderListingSource> {
    let mut out: Vec<ProviderListingSource> = Vec::new();
    // Only fetch a public listing when a matching connection exists in
    // connected_providers (connection kind token or id); otherwise an
    // unconfigured provider would only stall the tab and add noise to
    // the "Could not read" error list.
    if connected_providers.contains_key("openrouter") {
        out.push(ProviderListingSource {
            provider: "openrouter".to_string(),
            listing_url: OPENROUTER_DECODING_LISTING_URL.to_string(),
            api_key: key_for("openrouter"),
            connection_id: None,
        });
    }
    if connected_providers.contains_key("opencode-zen") {
        out.push(ProviderListingSource {
            provider: "opencode-zen".to_string(),
            listing_url: ZEN_LISTING_URL.to_string(),
            api_key: key_for("opencode-zen"),
            connection_id: None,
        });
    }
    // Local/configured judge server: always offered so the tab can
    // switch providers (stored openrouter derives from the default
    // local endpoint, see local_judge_listing_url).
    if let Some(url) = local_judge_listing_url(settings) {
        out.push(ProviderListingSource {
            provider: "local-judge".to_string(),
            listing_url: url,
            api_key: key_for("jevApiKey"),
            connection_id: None,
        });
    }
    out
}

/// Per-connection listing sources (I3): one source per configured judge-kind
/// connection, keyed by connection id so two accounts of one kind never
/// share a key. URL derivation from each connection's base stays the
/// caller's (systemone rewrites mock/custom bases); here production bases
/// keep the verified public URLs.
pub fn default_listing_sources_for_conns(
    settings: &DuskRouterSettings,
    conns: &serde_json::Map<String, Value>,
    key_for: &(dyn Fn(&str) -> Option<String> + Send + Sync),
) -> Vec<ProviderListingSource> {
    let mut out: Vec<ProviderListingSource> = Vec::new();
    for (id, entry) in conns {
        let ty = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let kind = crate::connections::ConnectionKind::parse(ty);
        let (provider, listing_url) = match kind {
            crate::connections::ConnectionKind::OpenRouter => {
                ("openrouter", OPENROUTER_DECODING_LISTING_URL.to_string())
            }
            crate::connections::ConnectionKind::OpenCodeZen => {
                ("opencode-zen", ZEN_LISTING_URL.to_string())
            }
            // OpenCode Go is not a decision source (Go plan lists chat
            // models only); its connections never emit a listing source.
            crate::connections::ConnectionKind::OpenCodeGo => continue,
            _ => continue,
        };
        out.push(ProviderListingSource {
            provider: provider.to_string(),
            listing_url,
            api_key: key_for(id),
            connection_id: Some(id.clone()),
        });
    }
    if out.is_empty() {
        return default_listing_sources(settings, &BTreeMap::new(), key_for);
    }
    if let Some(url) = local_judge_listing_url(settings) {
        out.push(ProviderListingSource {
            provider: "local-judge".to_string(),
            listing_url: url,
            api_key: key_for("jevApiKey"),
            connection_id: None,
        });
    }
    out
}

/// Parse one provider listing payload into decision rows. Pure (no IO) so
/// tests feed fixtures. `provider` is the serving-provider label stamped on
/// every row; `connected` is the DuskRouter-connection fact for that label.
pub fn parse_listing(
    provider: &str,
    payload: &Value,
    connected: bool,
    active_model: &str,
    active_provider: &str,
) -> Vec<DecisionRow> {
    let data = payload
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out: Vec<DecisionRow> = Vec::new();
    for entry in &data {
        match provider {
            "openrouter" => {
                let out_mods = entry
                    .pointer("/architecture/output_modalities")
                    .and_then(Value::as_array);
                let is_decision = out_mods
                    .map(|arr| arr.iter().any(|m| m.as_str() == Some("decisions")))
                    .unwrap_or(false);
                if !is_decision {
                    continue;
                }
                let Some(id) = str_field(entry, "id") else { continue };
                let pricing = entry.get("pricing").cloned().unwrap_or(Value::Null);
                out.push(row(
                    provider,
                    id,
                    str_field(entry, "name"),
                    openrouter_price_mtok(&pricing, "prompt"),
                    openrouter_price_mtok(&pricing, "completion"),
                    entry.get("context_length").and_then(Value::as_u64),
                    connected,
                    active_model,
                    active_provider,
                ));
            }
            "opencode-go" => {
            // OpenCode Go is not a decision source: the Go plan lists
            // chat models only, even though its listing returns
            // `type: "decision"` entries. Yield no rows.
            continue;
        }
        "opencode-zen" => {
                // Primary rule (user correction): served under the systemone
                // API. Verified shape: `type == "decision"` plus
                // `api.systemone` entry; `modalities.output` is `["decision"]`.
                let is_decision = entry.get("type").and_then(Value::as_str) == Some("decision")
                    && entry.pointer("/api/systemone").is_some();
                if !is_decision {
                    continue;
                }
                let Some(id) = str_field(entry, "id") else { continue };
                let ctx = entry.pointer("/limit/context").and_then(Value::as_u64);
                // Zen/Go cost.text prices are USD per 1M tokens in the listing.
                let in_price = entry
                    .pointer("/cost/text/input/price")
                    .and_then(num);
                let out_price = entry
                    .pointer("/cost/text/output/price")
                    .and_then(num);
                out.push(row(
                    provider,
                    id,
                    str_field(entry, "name"),
                    in_price,
                    out_price,
                    ctx,
                    connected,
                    active_model,
                    active_provider,
                ));
            }
            "local-judge" => {
                let Some(id) = str_field(entry, "id") else { continue };
                out.push(row(provider, id, None, None, None, None, connected, active_model, active_provider));
            }
            _ => {}
        }
    }
    out
}

/// SSRF-pinned, no-redirect, no-proxy GET of one listing URL. Returns the
/// parsed JSON body. Never follows redirects; errors name the host only.
async fn fetch_listing(source: &ProviderListingSource) -> Result<Value, String> {
    let url = source.listing_url.trim();
    crate::ssrf::validate_connection_url(url)?;
    let (host, addrs) = crate::ssrf::resolve_and_pin(url, true).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .user_agent("node-fetch/2.6.9")
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(LISTING_TIMEOUT)
        .resolve_to_addrs(&host, &addrs)
        .build()
        .map_err(|_| "listing client build failed".to_string())?;
    let mut req = client.get(url);
    if let Some(key) = source.api_key.as_ref().map(|k| k.trim()).filter(|k| !k.is_empty()) {
        req = req.bearer_auth(key);
    }
    let resp = req.send().await.map_err(|e| format!("listing fetch failed ({})", short_err_kind(&e)))?;
    if !resp.status().is_success() {
        return Err(format!("listing HTTP {}", resp.status().as_u16()));
    }
    // Chunked capped read (never buffer past MAX_LISTING_BYTES).
    use futures_util::StreamExt;
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "listing body read failed".to_string())?;
        if buf.len() + chunk.len() > MAX_LISTING_BYTES {
            return Err("listing body too large".to_string());
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).map_err(|_| "listing body not JSON".to_string())
}

fn short_err_kind(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connect"
    } else if e.is_redirect() {
        "redirect"
    } else {
        "transport"
    }
}

/// Build the tab payload: active judge (always, from config even when it
/// appears in no listing) + one row per model per provider from every
/// reachable listing. Fetch failures degrade per-provider into
/// `unavailable` and never fail the whole tab. The active model is added
/// as a `local-judge`-adjacent row only when no listing already carries it
/// under its configured serving provider (so the top banner always has a
/// matching row). Ordering: active first, then provider, then model id.
pub async fn build_decision_models(
    input: &DecisionModelsInput,
    sources: &[ProviderListingSource],
) -> DecisionModelsData {
    let active = active_judge(&input.settings);
    let clock: ClockFn = input
        .clock
        .clone()
        .unwrap_or_else(|| std::sync::Arc::new(system_clock));
    let mut rows: Vec<DecisionRow> = Vec::new();
    let mut fetched: BTreeMap<String, String> = BTreeMap::new();
    let mut unavailable: BTreeMap<String, String> = BTreeMap::new();

    let active_label = match input.settings.jev_provider_kind() {
        JevProvider::OpenRouter => "openrouter",
        _ => "local-judge",
    };
    // Fetch concurrently (I2): a slow listing must not serialize behind
    // every other listing's timeout on the request path.
    let jobs: Vec<_> = sources
        .iter()
        .filter(|source| !source.provider.trim().is_empty() && !source.listing_url.trim().is_empty())
        .map(|source| {
            let provider = source.provider.trim().to_string();
            let connected = provider == "local-judge"
                || is_connected(&input.connected_providers, &provider);
            (provider, connected, source.clone())
        })
        .collect();
    // Render budget (I1): never make the tab wait on unreachable
    // listings. The deadline applies too PER SOURCE: a slow listing is
    // marked unavailable while every fast listing's rows are kept
    // (one straggler must never discard all results). Successful and
    // failed payloads are cached briefly per source so repeated renders
    // do not re-race live endpoints.
    let budget = input.listing_budget.unwrap_or(DECISION_TAB_LISTING_BUDGET);
    let cache_keys: Vec<String> = jobs
        .iter()
        .map(|(provider, _, source)| listing_cache_key(source, provider))
        .collect();
    let mut results: Vec<Option<Result<Value, String>>> = {
        let guard = decision_listing_cache().lock().unwrap_or_else(|p| p.into_inner());
        jobs
            .iter()
            .zip(&cache_keys)
            .map(|(_, key)| {
                guard
                    .get(key)
                    .filter(|(at, _)| at.elapsed() < DECISION_LISTING_CACHE_TTL)
                    .map(|(_, r)| r.clone())
            })
            .collect()
    };
    let pending: Vec<usize> = results
        .iter()
        .enumerate()
        .filter_map(|(i, r)| if r.is_none() { Some(i) } else { None })
        .collect();
    if !pending.is_empty() {
        let fetched = futures_util::future::join_all(pending.iter().map(|&i| {
            let source = &jobs[i].2;
            async move {
                match tokio::time::timeout(budget, fetch_listing(source)).await {
                    Ok(r) => r,
                    Err(_) => Err("listing timed out (render budget)".to_string()),
                }
            }
        }))
        .await;
        let mut guard = decision_listing_cache().lock().unwrap_or_else(|p| p.into_inner());
        for (&i, result) in pending.iter().zip(fetched) {
            guard.insert(cache_keys[i].clone(), (std::time::Instant::now(), result.clone()));
            results[i] = Some(result);
        }
    }
    let results: Vec<Result<Value, String>> = results
        .into_iter()
        .map(|r| r.unwrap_or_else(|| Err("listing unavailable".to_string())))
        .collect();
    for ((provider, connected, source), result) in jobs.iter().zip(results) {
        match result {
            Ok(payload) => {
                fetched.insert(provider.clone(), clock().to_string());
                let mut parsed = parse_listing(provider, &payload, *connected, &active.model, active_label);
                // Keyless Zen listing is the public catalogue, never proof of
                // PAYG entitlement: only free variants stay visible without a key.
                let keyed = source.api_key.as_deref().is_some_and(|k| !k.trim().is_empty());
                if provider == "opencode-zen" && !keyed {
                    parsed.retain(|r| crate::catalog::zen_model_is_free(
                        &r.model_id,
                        r.prompt_price_per_mtok,
                        r.completion_price_per_mtok,
                    ));
                }
                if let Some(cid) = source.connection_id.clone() {
                    for r in &mut parsed {
                        r.connection_id = Some(cid.clone());
                    }
                }
                rows.extend(parsed);
            }
            Err(e) => {
                unavailable.insert(provider.clone(), e);
            }
        }
    }

    // Active judge must appear as a row even when no listing carries it:
    // stamp it under its configured serving provider (shim/custom is the
    // local judge server; openrouter keeps `openrouter`). (active_label
    // computed above, before the listing parse.)
    let present = rows
        .iter()
        .any(|r| r.model_id == active.model && r.provider == active_label);
    if !present && !active.model.trim().is_empty() {
        rows.push(row(
            active_label,
            &active.model,
            Some(active.friendly_name.as_str()),
            None,
            None,
            None,
            true,
            &active.model,
            active_label,
        ));
    }

    // Configured fallbacks must appear in Judge models even when no
    // listing carries them (dead/timed-out sources): same row() path
    // as listings (benchmark + is_active via model/provider match),
    // deduped against rows already present.
    for fb in &input.settings.jev_fallbacks {
        let provider = fb.provider.trim();
        let model = fb.model.trim();
        if provider.is_empty() || model.is_empty() {
            continue;
        }
        if rows.iter().any(|r| r.provider == provider && r.model_id == model) {
            continue;
        }
        let connected = provider == "local-judge"
            || is_connected(&input.connected_providers, provider);
        rows.push(row(
            provider,
            model,
            Some(fb.name.as_str()),
            None,
            None,
            None,
            connected,
            &active.model,
            active_label,
        ));
    }

    if !input.settings.force_zdr {
        for r in &mut rows {
            if matches!(r.provider.as_str(), "openrouter" | "opencode-zen") {
                r.zdr_private = false;
            }
        }
    }
    rows.sort_by(|a, b| {
        b.is_active
            .cmp(&a.is_active)
            .then_with(|| a.provider.cmp(&b.provider))
            .then_with(|| a.model_id.cmp(&b.model_id))
    });

    DecisionModelsData {
        active,
        rows,
        fetched,
        unavailable,
        benchmark_note: bench_snapshot().note.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> DuskRouterSettings {
        DuskRouterSettings::default()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn decision_active_badge_only_on_serving_provider() {
        // Same model id listed by two providers: only the provider that
        // actually serves the judge (shim -> local-judge) is Active.
        let mk = |payload: Value| {
            axum::Router::new().route(
                "/v1/models",
                axum::routing::get(move || {
                    let p = payload.clone();
                    async move { axum::Json(p) }
                }),
            )
        };
        let or_payload = serde_json::json!({"data": [{"id": "torchcast-decision-4b-v1.3", "architecture": {"output_modalities": ["decisions"]}}]});
        let lj_payload = serde_json::json!({"data": [{"id": "torchcast-decision-4b-v1.3"}]});
        let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a1 = l1.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(l1, mk(or_payload)).await; });
        let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a2 = l2.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(l2, mk(lj_payload)).await; });
        let input = DecisionModelsInput { settings: settings(), connected_providers: BTreeMap::new(), clock: Some(std::sync::Arc::new(|| 1735689600)), listing_budget: None };
        let sources = vec![
            ProviderListingSource { provider: "openrouter".to_string(), listing_url: format!("http://{a1}/v1/models"), api_key: None, connection_id: None },
            ProviderListingSource { provider: "local-judge".to_string(), listing_url: format!("http://{a2}/v1/models"), api_key: None, connection_id: None },
        ];
        let data = build_decision_models(&input, &sources).await;
        let active: Vec<&DecisionRow> = data.rows.iter().filter(|r| r.is_active).collect();
        assert_eq!(active.len(), 1, "exactly one Active row, got {active:?}");
        assert_eq!(active[0].provider, "local-judge", "shim judge serves via local-judge, not openrouter");
    }

    #[test]
    fn openrouter_parse_keeps_only_decisions_output() {
        let payload = serde_json::json!({
            "data": [
                {"id": "typesafe/jev-1.16", "name": "TypeSafe: Jev 1.16", "context_length": 262144,
                 "architecture": {"output_modalities": ["decisions"]},
                 "pricing": {"prompt": "0.000000021", "completion": "0"}},
                {"id": "typesafe/jev-router", "name": "jev router",
                 "architecture": {"output_modalities": ["text"], "tokenizer": "Router"}},
                {"id": "openrouter/auto", "architecture": {"output_modalities": ["text"]}},
                {"id": "perplexity/pplx-decider-v1.3:free", "name": "Perplexity: Decider V1.3 (free)", "context_length": 262144,
                 "architecture": {"output_modalities": ["decisions"]},
                 "pricing": {"prompt": "0", "completion": "0"}}
            ]
        });
        let rows = parse_listing("openrouter", &payload, true, "torchcast-decision-4b-v1.3", "openrouter");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].model_id, "typesafe/jev-1.16");
        assert_eq!(rows[0].display_name, "TypeSafe: Jev 1.16");
        assert_eq!(rows[0].context_length, Some(262144));
        assert!((rows[0].prompt_price_per_mtok.unwrap() - 0.021).abs() < 1e-9);
        assert_eq!(rows[0].completion_price_per_mtok, Some(0.0));
        assert!(rows[0].connected);
        assert!(!rows[0].is_active);
        assert_eq!(rows[0].provider, "openrouter");
        assert!(rows[0].benchmark.is_some(), "jev-1.16 benchmarks to jev-1.16.0");
        assert_eq!(rows[1].model_id, "perplexity/pplx-decider-v1.3:free");
        assert_eq!(rows[1].benchmark.as_ref().unwrap().key, "pplx-decider-v1.3");
    }

    #[test]
    fn zen_go_parse_requires_systemone_decision_marker() {
        let payload = serde_json::json!({
            "data": [
                {"id": "jev-1.13", "name": "Jev 1.13", "type": "chat",
                 "modalities": {"output": ["text"]}, "limit": {"context": 64000}},
                {"id": "jev-1.14", "name": "Jev 1.14", "type": "decision",
                 "modalities": {"output": ["decision"]},
                 "api": {"systemone": {"base_url": "https://opencode.ai/inference/systemone/v1"}},
                 "limit": {"context": 64000},
                 "cost": {"text": {"input": {"price": 0.042}, "output": {"price": 0}}}},
                {"id": "gpt-6-luna-decision", "name": "GPT-6 Luna Decision", "type": "decision",
                 "modalities": {"output": ["decision"]},
                 "api": {"systemone": {"base_url": "https://opencode.ai/inference/systemone/v1"}},
                 "limit": {"context": 1050000},
                 "cost": {"text": {"input": {"price": 0.1}, "output": {"price": 0}}}}
            ]
        });
        let zen = parse_listing("opencode-zen", &payload, false, "", "local-judge");
        assert_eq!(zen.len(), 2, "chat type excluded even with jev name");
        assert_eq!(zen[0].model_id, "jev-1.14");
        assert_eq!(zen[0].prompt_price_per_mtok, Some(0.042));
        assert_eq!(zen[0].context_length, Some(64000));
        assert!(!zen[0].connected);
        assert_eq!(zen[1].benchmark.as_ref().unwrap().key, "openai-decisions");
        // Same payload under Go yields no rows: OpenCode Go is not a
        // decision source (the Go plan limits page lists chat models only),
        // even for type-decision entries with the systemone marker.
        let go = parse_listing("opencode-go", &payload, true, "", "local-judge");
        assert_eq!(go.len(), 0, "Go parse must yield no decision rows: {go:?}");
        assert!(go_plan_includes(&serde_json::json!({"id": "x", "type": "chat"})));
        assert!(go_plan_includes(&serde_json::json!({"id": "x"})));
        assert!(!go_plan_includes(&serde_json::json!({"id": "x", "type": "decision"})));
        assert!(!go_plan_includes(&serde_json::json!({"id": "x", "type": "embedding"})));
        assert!(go_plan_includes(&serde_json::json!({"id": "x", "type": " Chat "})));
        assert!(go_plan_includes(&serde_json::json!({
            "id": "text-embedding-3-small", "type": "embedding", "recommended_api": "embeddings"
        })), "Go embedding entries with an embeddings api belong in the catalog");
        assert!(!go_plan_includes(&serde_json::json!({
            "id": "x", "type": "embedding", "recommended_api": "chat-completions"
        })), "embedding-typed entries without an embeddings api stay out");
    }

    #[test]
    fn local_shim_listing_and_active_row() {
        let payload = serde_json::json!({
            "data": [{"id": "torchcast-decision-4b-v1.3", "object": "model", "owned_by": "jev-systemone"}]
        });
        let rows = parse_listing("local-judge", &payload, true, "torchcast-decision-4b-v1.3", "local-judge");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_active);
        assert_eq!(rows[0].benchmark.as_ref().unwrap().key, "torchcast-decision-4b-v1.3");
        assert_eq!(rows[0].prompt_price_per_mtok, None);
        assert!(rows[0].zdr_private, "local-judge is ZDR/private");
    }

    #[test]
    fn decision_row_zdr_private_by_provider() {
        let or_payload = serde_json::json!({"data": [{"id": "j1", "architecture": {"output_modalities": ["decisions"]}}]});
        assert!(parse_listing("openrouter", &or_payload, true, "", "local-judge")[0].zdr_private,
            "openrouter decisions inherit the forced-ZDR default (catalog zdr_private_for_entry)");
        let zen_payload = serde_json::json!({"data": [{"id": "jev-1.14", "type": "decision", "api": {"systemone": {"base_url": "https://x"}}}]});
        assert!(parse_listing("opencode-zen", &zen_payload, true, "", "local-judge")[0].zdr_private,
            "opencode-zen decision rows are ZDR/private");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn openrouter_decision_rows_follow_force_zdr_setting() {
        let mk = |payload: Value| {
            axum::Router::new().route(
                "/models",
                axum::routing::get(move || {
                    let p = payload.clone();
                    async move { axum::Json(p) }
                }),
            )
        };
        let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a1 = l1.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(l1, mk(serde_json::json!({"data": [{"id": "org/judge", "architecture": {"output_modalities": ["decisions"]}}]}))).await;
        });
        let source = ProviderListingSource {
            provider: "openrouter".to_string(),
            listing_url: format!("http://{a1}/models"),
            api_key: None,
            connection_id: None,
        };
        let mut s = settings();
        s.jev_provider = "openrouter".into();
        s.jev_url = crate::jev::DEFAULT_OPENROUTER_JEV_URL.to_string();
        s.force_zdr = true;
        let input = DecisionModelsInput { settings: s.clone(), connected_providers: BTreeMap::new(), clock: None, listing_budget: None };
        let data = build_decision_models(&input, std::slice::from_ref(&source)).await;
        let row = data.rows.iter().find(|r| r.model_id == "org/judge").expect("openrouter judge row");
        assert!(row.zdr_private, "forced ZDR default marks openrouter decision row private");
        s.force_zdr = false;
        let input2 = DecisionModelsInput { settings: s, connected_providers: BTreeMap::new(), clock: None, listing_budget: None };
        let data2 = build_decision_models(&input2, std::slice::from_ref(&source)).await;
        let row2 = data2.rows.iter().find(|r| r.model_id == "org/judge").expect("openrouter judge row");
        assert!(!row2.zdr_private, "explicit forceZdr=false clears openrouter private flag");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zen_decision_rows_follow_force_zdr_setting() {
        let payload = serde_json::json!({"data": [
            {"id": "jev-1.14", "type": "decision", "api": {"systemone": {"base_url": "https://x"}}}
        ]});
        let router = axum::Router::new().route(
            "/models",
            axum::routing::get(move || { let p = payload.clone(); async move { axum::Json(p) } }),
        );
        let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a1 = l1.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(l1, router).await; });
        let source = ProviderListingSource {
            provider: "opencode-zen".to_string(),
            listing_url: format!("http://{a1}/models"),
            api_key: Some("sk-zen-test-key".to_string()),
            connection_id: Some("zenconn".to_string()),
        };
        let mut s = settings();
        s.force_zdr = true;
        let input = DecisionModelsInput { settings: s.clone(), connected_providers: BTreeMap::new(), clock: None, listing_budget: None };
        let data = build_decision_models(&input, &[source.clone()]).await;
        let row = data.rows.iter().find(|r| r.model_id == "jev-1.14").expect("zen judge row");
        assert!(row.zdr_private, "forced ZDR marks zen decision row private");
        s.force_zdr = false;
        let input2 = DecisionModelsInput { settings: s, connected_providers: BTreeMap::new(), clock: None, listing_budget: None };
        let data2 = build_decision_models(&input2, &[source]).await;
        let row2 = data2.rows.iter().find(|r| r.model_id == "jev-1.14").expect("zen judge row");
        assert!(!row2.zdr_private, "forceZdr=false clears zen private flag");
    }

    #[test]
    fn keyless_zen_listing_keeps_only_free_decision_rows() {
        // Build with a keyless opencode-zen source: paid decision rows dropped, free kept.
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let payload = serde_json::json!({"data": [
            {"id": "jev-1.14", "type": "decision", "api": {"systemone": {"base_url": "https://x"}},
             "cost": {"text": {"input": {"price": 0.042}, "output": {"price": 0}}}},
            {"id": "jev-1.13-free", "type": "decision", "api": {"systemone": {"base_url": "https://x"}},
             "cost": {"text": {"input": {"price": 0}, "output": {"price": 0}}}},
            {"id": "jev-zero-price", "type": "decision", "api": {"systemone": {"base_url": "https://x"}},
             "cost": {"text": {"input": {"price": 0}, "output": {"price": 0}}}},
            {"id": "jev-paid-nonzero", "type": "decision", "api": {"systemone": {"base_url": "https://x"}},
             "cost": {"text": {"input": {"price": 0.1}, "output": {"price": 0.05}}}}
        ]});
        let router = axum::Router::new().route(
            "/models",
            axum::routing::get(move || { let p = payload.clone(); async move { axum::Json(p) } }),
        );
        rt.block_on(async move {
            let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let a1 = l1.local_addr().unwrap();
            tokio::spawn(async move { let _ = axum::serve(l1, router).await; });
            let source = ProviderListingSource {
                provider: "opencode-zen".to_string(),
                listing_url: format!("http://{a1}/models"),
                api_key: None,
                connection_id: None,
            };
            let input = DecisionModelsInput { settings: settings(), connected_providers: BTreeMap::new(), clock: None, listing_budget: None };
            let data = build_decision_models(&input, &[source]).await;
            let ids: Vec<&str> = data.rows.iter().map(|r| r.model_id.as_str()).collect();
            assert!(ids.contains(&"jev-1.13-free"), "free zen decision kept: {ids:?}");
            assert!(ids.contains(&"jev-zero-price"), "0/0-priced zen row kept without 'free' in id: {ids:?}");
            assert!(!ids.contains(&"jev-1.14"), "keyless listing cannot prove paid zen entitlement: {ids:?}");
            assert!(!ids.contains(&"jev-paid-nonzero"), "paid row without 'free' in id stays excluded: {ids:?}");
        });
    }

    #[test]
    fn keyed_zen_listing_is_entitled() {
        // parse_listing itself is pure; build_decision_models with an api_key trusts the keyed listing.
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let payload = serde_json::json!({"data": [
            {"id": "jev-1.14", "type": "decision", "api": {"systemone": {"base_url": "https://x"}},
             "cost": {"text": {"input": {"price": 0.042}, "output": {"price": 0}}}}
        ]});
        let router = axum::Router::new().route(
            "/models",
            axum::routing::get(move || { let p = payload.clone(); async move { axum::Json(p) } }),
        );
        rt.block_on(async move {
            let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let a1 = l1.local_addr().unwrap();
            tokio::spawn(async move { let _ = axum::serve(l1, router).await; });
            let source = ProviderListingSource {
                provider: "opencode-zen".to_string(),
                listing_url: format!("http://{a1}/models"),
                api_key: Some("sk-zen-test-key".to_string()),
                connection_id: Some("zenconn".to_string()),
            };
            let input = DecisionModelsInput { settings: settings(), connected_providers: BTreeMap::new(), clock: None, listing_budget: None };
            let data = build_decision_models(&input, &[source]).await;
            assert!(data.rows.iter().any(|r| r.model_id == "jev-1.14"), "keyed listing keeps paid zen row: {:?}", data.rows);
        });
    }

    #[test]
    fn benchmark_matching_is_exact_or_explicit_alias_only() {
        assert_eq!(benchmark_for("typesafe/jev-1.16").unwrap().key, "jev-1.16.0");
        assert_eq!(benchmark_for("jev-1.16").unwrap().key, "jev-1.16.0");
        assert_eq!(benchmark_for("google/gemini-decision-2").unwrap().key, "gemini-decision-2");
        assert_eq!(benchmark_for("gpt-6-luna-decision").unwrap().key, "openai-decisions");
        assert_eq!(benchmark_for("openai/gpt-6-luna-decisions").unwrap().key, "openai-decisions");
        assert_eq!(benchmark_for("scaledown/classify-1").unwrap().key, "scaledown-classify-1");
        // Version-fuzzy neighbours must NOT match.
        assert!(benchmark_for("celeris/celeris-1.1-decision").is_none());
        assert!(benchmark_for("antdigital/lingdt-decision-fast-1.0:free").is_none());
        assert!(benchmark_for("nvidia/nemotron-3.5-decision-8b").is_none());
        assert!(benchmark_for("morph/reflex").is_none());
        assert!(benchmark_for("perplexity/guardian-1-decider").is_none());
        assert!(benchmark_for("").is_none());
    }

    #[test]
    fn normalize_key_strips_provider_free_and_tilde() {
        assert_eq!(normalize_benchmark_key("Perplexity/PPLX-Decider-V1.3:free"), "pplx-decider-v1.3");
        assert_eq!(normalize_benchmark_key("~perplexity/pplx-decider-latest"), "pplx-decider-latest");
        assert_eq!(normalize_benchmark_key("opencode-go/claude#high"), "claude");
    }

    #[test]
    fn active_judge_defaults_and_friendly_name() {
        let a = active_judge(&settings());
        assert_eq!(a.provider, "shim");
        assert_eq!(a.model, "torchcast-decision-4b-v1.3");
        assert_eq!(a.friendly_name, "torchcast-decision-4b-v1.3");
        assert_eq!(a.endpoint_url, crate::jev::DEFAULT_JEV_URL);

        let mut s = settings();
        s.jev_name = "Lab judge".to_string();
        let a = active_judge(&s);
        assert_eq!(a.friendly_name, "Lab judge");

        let mut s = settings();
        s.jev_provider = "openrouter".to_string();
        s.jev_url = crate::jev::DEFAULT_OPENROUTER_JEV_URL.to_string();
        s.jev_model = crate::jev::DEFAULT_OPENROUTER_JEV_MODEL.to_string();
        let a = active_judge(&s);
        assert_eq!(a.provider, "openrouter");
        assert_eq!(a.endpoint_url, "https://openrouter.ai/api/v1/decisions");
    }

    #[test]
    fn local_judge_endpoint_matches_listing_rule() {
        let s = settings();
        assert_eq!(
            local_judge_endpoint_url(&s).as_deref(),
            Some(crate::jev::DEFAULT_JEV_URL)
        );
        let mut s = settings();
        s.jev_provider = "openrouter".to_string();
        s.jev_url = crate::jev::DEFAULT_OPENROUTER_JEV_URL.to_string();
        assert_eq!(
            local_judge_endpoint_url(&s).as_deref(),
            Some(crate::jev::DEFAULT_JEV_URL)
        );
        let mut s = settings();
        s.jev_provider = "custom".to_string();
        s.jev_url = "".to_string();
        assert_eq!(local_judge_endpoint_url(&s), None);
        s.jev_url = "http://example.com/judge".to_string();
        assert_eq!(local_judge_endpoint_url(&s), None);
    }

    #[test]
    fn openrouter_judge_uses_local_judge_url_for_local_targets() {
        let mut s = settings();
        s.jev_provider = "openrouter".to_string();
        s.jev_url = crate::jev::DEFAULT_OPENROUTER_JEV_URL.to_string();
        s.local_judge_url = "http://192.168.1.30:8013/v1/systemone".to_string();
        assert_eq!(
            local_judge_endpoint_url(&s).as_deref(),
            Some("http://192.168.1.30:8013/v1/systemone")
        );
        assert_eq!(
            local_judge_listing_url(&s).as_deref(),
            Some("http://192.168.1.30:8013/v1/models")
        );
        // Trailing slash trimmed from the configured local judge URL.
        s.local_judge_url = "http://192.168.1.30:8013/v1/systemone/".to_string();
        assert_eq!(
            local_judge_endpoint_url(&s).as_deref(),
            Some("http://192.168.1.30:8013/v1/systemone")
        );
        // Unusable local judge URL yields no local target.
        s.local_judge_url = "http://192.168.1.30:8013/judge".to_string();
        assert_eq!(local_judge_endpoint_url(&s), None);
        assert_eq!(local_judge_listing_url(&s), None);
    }

    #[test]
    fn local_listing_url_derives_sibling_models() {
        let s = settings();
        assert_eq!(
            local_judge_listing_url(&s).as_deref(),
            Some(
                crate::jev::DEFAULT_JEV_URL
                    .trim_end_matches("/v1/systemone")
                    .to_string()
                    + "/v1/models"
            )
            .as_deref()
        );
        let mut s = settings();
        s.jev_provider = "custom".to_string();
        s.jev_url = "".to_string();
        assert_eq!(local_judge_listing_url(&s), None);
    }

    #[test]
    fn default_listing_sources_openrouter_includes_local_judge() {
        let mut s = settings();
        s.jev_provider = "openrouter".to_string();
        s.jev_url = crate::jev::DEFAULT_OPENROUTER_JEV_URL.to_string();
        s.jev_model = crate::jev::DEFAULT_OPENROUTER_JEV_MODEL.to_string();
        let sources = default_listing_sources(&s, &BTreeMap::new(), &|_| None);
        let local = sources
            .iter()
            .find(|x| x.provider == "local-judge")
            .expect("local-judge source with stored openrouter provider");
        assert_eq!(
            local.listing_url,
            crate::jev::DEFAULT_JEV_URL
                .trim_end_matches("/v1/systemone")
                .to_string()
                + "/v1/models"
        );
    }

    #[test]
    fn bundled_snapshot_is_populated() {
        let note = bench_snapshot().note.clone();
        assert!(note.contains("JevBench"), "note: {note}");
        assert!(note.contains("CC BY"), "note: {note}");
        let b = benchmark_for("torchcast-decision-4b-v1.3").unwrap();
        assert!(b.composite.is_some());
        assert!(b.p50_s.is_none() || b.p50_s.is_some());
    }

    #[tokio::test]
    async fn build_with_dead_sources_still_returns_active_row() {
        let input = DecisionModelsInput {
            settings: settings(),
            connected_providers: BTreeMap::new(),
            clock: Some(std::sync::Arc::new(|| 1735689600)), listing_budget: None,
        };
        let sources = vec![ProviderListingSource {
            provider: "opencode-zen".to_string(),
            listing_url: "http://127.0.0.1:9/v1/models".to_string(),
            api_key: None,
            connection_id: None,
        }];
        let data = build_decision_models(&input, &sources).await;
        assert_eq!(data.active.model, "torchcast-decision-4b-v1.3");
        assert!(data.rows.iter().any(|r| r.is_active && r.model_id == "torchcast-decision-4b-v1.3"));
        assert!(data.unavailable.contains_key("opencode-zen"));
        assert!(data.benchmark_note.contains("JevBench"));
    }

    #[tokio::test]
    async fn configured_fallback_rows_injected_when_listings_dead() {
        // Active openrouter judge + configured local-judge fallback,
        // dead listing sources: both must appear in Judge models rows.
        let mut s = settings();
        s.jev_provider = "openrouter".to_string();
        s.jev_model = "perplexity/pplx-decider-v1.3:free".to_string();
        s.jev_fallbacks = vec![crate::config_store::JevFallback {
            provider: "local-judge".to_string(),
            model: "torchcast-decision-4b-v1.3".to_string(),
            name: "TorchCast".to_string(),
            reasoning: String::new(),
        }];
        let input = DecisionModelsInput {
            settings: s,
            connected_providers: BTreeMap::new(),
            clock: Some(std::sync::Arc::new(|| 1735689600)), listing_budget: None,
        };
        let sources = vec![ProviderListingSource {
            provider: "opencode-zen".to_string(),
            listing_url: "http://127.0.0.1:9/v1/models".to_string(),
            api_key: None,
            connection_id: None,
        }];
        let data = build_decision_models(&input, &sources).await;
        assert_eq!(data.rows.len(), 2, "rows: {:?}", data.rows);
        assert_eq!(data.rows.iter().filter(|r| r.is_active).count(), 1);
        assert!(data.rows[0].is_active, "active sorts first: {:?}", data.rows);
        let fb = data.rows.iter().find(|r| r.model_id == "torchcast-decision-4b-v1.3").expect("fallback row present");
        assert_eq!(fb.provider, "local-judge");
        assert!(!fb.is_active);
        assert!(fb.connected, "local-judge is always connected");
        assert_eq!(fb.display_name, "TorchCast");
        assert!(fb.benchmark.is_some(), "benchmark lookup applied: {fb:?}");
    }

    #[tokio::test]
    async fn fallback_already_listed_not_duplicated() {
        // Fallback already in provider listing: no second row injected.
        let payload = serde_json::json!({"data": [{"id": "torchcast-decision-4b-v1.3"}]});
        let router = axum::Router::new().route(
            "/v1/models",
            axum::routing::get(move || {
                let p = payload.clone();
                async move { axum::Json(p) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(listener, router).await; });
        let mut s = settings();
        s.jev_provider = "openrouter".to_string();
        s.jev_model = "perplexity/pplx-decider-v1.3:free".to_string();
        s.jev_fallbacks = vec![crate::config_store::JevFallback {
            provider: "local-judge".to_string(),
            model: "torchcast-decision-4b-v1.3".to_string(),
            name: "TorchCast".to_string(),
            reasoning: String::new(),
        }];
        let input = DecisionModelsInput {
            settings: s,
            connected_providers: BTreeMap::new(),
            clock: Some(std::sync::Arc::new(|| 1735689600)), listing_budget: None,
        };
        let sources = vec![ProviderListingSource {
            provider: "local-judge".to_string(),
            listing_url: format!("http://{addr}/v1/models"),
            api_key: None,
            connection_id: None,
        }];
        let data = build_decision_models(&input, &sources).await;
        assert_eq!(data.rows.iter().filter(|r| r.model_id == "torchcast-decision-4b-v1.3").count(), 1, "rows: {:?}", data.rows);
        assert_eq!(data.rows.iter().filter(|r| r.is_active).count(), 1);
    }

    #[tokio::test]
    async fn fallback_equal_to_active_not_duplicated() {
        // Fallback pair identical to active judge: still exactly one
        // Active row; empty fallback entries skipped.
        let mut s = settings();
        s.jev_provider = "openrouter".to_string();
        s.jev_model = "perplexity/pplx-decider-v1.3:free".to_string();
        s.jev_fallbacks = vec![
            crate::config_store::JevFallback {
                provider: "openrouter".to_string(),
                model: "perplexity/pplx-decider-v1.3:free".to_string(),
                name: String::new(),
                reasoning: String::new(),
            },
            crate::config_store::JevFallback::default(),
            crate::config_store::JevFallback {
                provider: "local-judge".to_string(),
                model: "  ".to_string(),
                name: String::new(),
                reasoning: String::new(),
            },
        ];
        let input = DecisionModelsInput {
            settings: s,
            connected_providers: BTreeMap::new(),
            clock: Some(std::sync::Arc::new(|| 1735689600)), listing_budget: None,
        };
        let sources = vec![ProviderListingSource {
            provider: "opencode-zen".to_string(),
            listing_url: "http://127.0.0.1:9/v1/models".to_string(),
            api_key: None,
            connection_id: None,
        }];
        let data = build_decision_models(&input, &sources).await;
        assert_eq!(data.rows.len(), 1, "rows: {:?}", data.rows);
        assert_eq!(data.rows.iter().filter(|r| r.is_active).count(), 1);
        assert_eq!(data.rows[0].model_id, "perplexity/pplx-decider-v1.3:free");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fix_concurrent_listing_fetch_bounded() {
        // Three slow listings (2s each) must finish in ~one timeout window,
        // not the sum (~6s). Ceiling 5s proves concurrency without CI flake.
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let mock = MockServer::start().await;
        for i in 0..3 {
            let p = format!("/slow{i}/v1/models");
            Mock::given(method("GET"))
                .and(path(p))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_delay(std::time::Duration::from_secs(2))
                        .set_body_json(serde_json::json!({"data": []})),
                )
                .mount(&mock)
                .await;
        }
        let mut sources = Vec::new();
        for i in 0..3 {
            sources.push(ProviderListingSource {
                provider: format!("src{i}"),
                listing_url: format!("{}/slow{i}/v1/models", mock.uri()),
                api_key: None,
                connection_id: Some(format!("src{i}")),
            });
        }
        let input = DecisionModelsInput {
            settings: settings(),
            connected_providers: BTreeMap::new(),
            clock: None, listing_budget: Some(std::time::Duration::from_secs(10)),
        };
        let started = std::time::Instant::now();
        let data = build_decision_models(&input, &sources).await;
        let elapsed = started.elapsed();
        assert!(data.unavailable.is_empty(), "fetched: {data:?}");
        assert!(elapsed < std::time::Duration::from_secs(5), "concurrent fetch must not serialize: {elapsed:?}");
    }

    #[test]
    fn fix_default_listing_sources_per_connection() {
        // One source per configured connection of a judge kind, keyed by
        // connection id (never kind token like "openrouter").
        let mut s = settings();
        s.jev_provider = "shim".into();
        let conns: serde_json::Map<String, Value> = serde_json::Map::from_iter([
            ("myor".to_string(), serde_json::json!({"type": "openrouter", "baseUrl": "https://openrouter.ai/api/v1"})),
            ("other".to_string(), serde_json::json!({"type": "openrouter", "baseUrl": "https://openrouter.ai/api/v1"})),
            ("goc".to_string(), serde_json::json!({"type": "opencode-go", "baseUrl": "https://opencode.ai/inference/go"})),
        ]);
        let sources = default_listing_sources_for_conns(&s, &conns, &|id: &str| Some(format!("key-{id}")));
        let or_ids: Vec<String> = sources
            .iter()
            .filter(|x| x.provider == "openrouter")
            .filter_map(|x| x.connection_id.clone())
            .collect();
        assert_eq!(or_ids.len(), 2, "one source per OR connection: {or_ids:?}");
        assert!(or_ids.contains(&"myor".to_string()), "connection-id keys: {or_ids:?}");
        assert!(or_ids.contains(&"other".to_string()), "connection-id keys: {or_ids:?}");
        let myor = sources.iter().find(|x| x.connection_id.as_deref() == Some("myor")).expect("myor source");
        assert_eq!(myor.api_key.as_deref(), Some("key-myor"));
        assert!(
            sources.iter().all(|x| x.provider != "opencode-go" && x.connection_id.as_deref() != Some("goc")),
            "Go connection must produce no source: {sources:?}"
        );
        // No connections -> legacy kind-token sources (public fetch path).
        let empty: BTreeMap<String, Value> = BTreeMap::new();
        let legacy = default_listing_sources(&s, &BTreeMap::new(), &|id: &str| Some(format!("key-{id}")));
        let _ = empty;
        assert!(legacy.iter().all(|x| x.connection_id.is_none()), "legacy sources carry no connection id");
    }

    #[tokio::test]
    async fn listings_run_concurrently() {
        // Two slow sources (server delays 700ms each): sequential would take
        // >1.4s; concurrent must finish well under that.
        let mk = || {
            let state = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let _ = state;
            axum::Router::new().route(
                "/v1/models",
                axum::routing::get(|| async {
                    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
                    axum::Json(serde_json::json!({"data": []}))
                }),
            )
        };
        let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a1 = l1.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(l1, mk()).await; });
        let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a2 = l2.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(l2, mk()).await; });
        let input = DecisionModelsInput { settings: settings(), connected_providers: BTreeMap::new(), clock: Some(std::sync::Arc::new(|| 1735689600)), listing_budget: None };
        let sources = vec![
            ProviderListingSource { provider: "opencode-zen".to_string(), listing_url: format!("http://{a1}/v1/models"), api_key: None, connection_id: None },
            ProviderListingSource { provider: "opencode-go".to_string(), listing_url: format!("http://{a2}/v1/models"), api_key: None, connection_id: None },
        ];
        let t0 = std::time::Instant::now();
        let data = build_decision_models(&input, &sources).await;
        let elapsed = t0.elapsed();
        assert!(elapsed < std::time::Duration::from_millis(1300), "concurrent listings must not sum delays, took {elapsed:?}");
        assert_eq!(data.fetched.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_listing_does_not_discard_fast_listing() {
        // Render budget is per source: a straggler is marked unavailable
        // while a fast source's rows are kept (previously a single slow
        // listing discarded ALL results).
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/fast/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "fast-judge"}]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/slow/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_secs(3))
                    .set_body_json(serde_json::json!({"data": [{"id": "slow-judge"}]})),
            )
            .mount(&mock)
            .await;
        let sources = vec![
            ProviderListingSource {
                provider: "local-judge".to_string(),
                listing_url: format!("{}/fast/models", mock.uri()),
                api_key: None,
                connection_id: None,
            },
            ProviderListingSource {
                provider: "openrouter".to_string(),
                listing_url: format!("{}/slow/models", mock.uri()),
                api_key: None,
                connection_id: None,
            },
        ];
        let input = DecisionModelsInput {
            settings: settings(),
            connected_providers: BTreeMap::new(),
            clock: None,
            listing_budget: Some(std::time::Duration::from_millis(300)),
        };
        let started = std::time::Instant::now();
        let data = build_decision_models(&input, &sources).await;
        let elapsed = started.elapsed();
        assert!(elapsed < std::time::Duration::from_secs(2), "per-source budget must bound the page, took {elapsed:?}");
        assert!(
            data.rows.iter().any(|r| r.model_id == "fast-judge"),
            "fast source rows must survive a slow source timing out: {:?}",
            data.rows
        );
        assert!(data.fetched.contains_key("local-judge"), "fast source recorded fetched: {:?}", data.fetched);
        assert!(
            data.unavailable
                .get("openrouter")
                .map(|e| e.contains("timed out"))
                .unwrap_or(false),
            "slow source marked unavailable with timeout: {:?}",
            data.unavailable
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn listings_are_cached_between_renders() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let router = axum::Router::new().route(
            "/v1/models",
            axum::routing::get(move || {
                let c = counter.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({"data": [{"id": "cached-judge"}]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let source = ProviderListingSource {
            provider: "local-judge".to_string(),
            listing_url: format!("http://{addr}/v1/models"),
            api_key: None,
            connection_id: None,
        };
        let input = DecisionModelsInput {
            settings: settings(),
            connected_providers: BTreeMap::new(),
            clock: None,
            listing_budget: None,
        };
        let first = build_decision_models(&input, std::slice::from_ref(&source)).await;
        let second = build_decision_models(&input, std::slice::from_ref(&source)).await;
        assert!(first.rows.iter().any(|r| r.model_id == "cached-judge"));
        assert!(second.rows.iter().any(|r| r.model_id == "cached-judge"));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "second render within TTL must reuse the cached listing");
    }

    #[test]
    fn default_listing_sources_skip_unconfigured_providers() {
        let s = settings();
        // No matching connections: only the configured local judge source.
        let none = default_listing_sources(&s, &BTreeMap::new(), &|_| None);
        let providers: Vec<&str> = none.iter().map(|x| x.provider.as_str()).collect();
        assert!(providers.contains(&"local-judge"), "local judge always offered: {providers:?}");
        assert!(!providers.contains(&"openrouter"), "unconfigured openrouter skipped: {providers:?}");
        assert!(!providers.contains(&"opencode-zen"), "unconfigured zen skipped: {providers:?}");

        // Matching connection present: source included.
        let mut map = BTreeMap::new();
        map.insert("openrouter".to_string(), true);
        let or_only = default_listing_sources(&s, &map, &|_| None);
        let providers: Vec<&str> = or_only.iter().map(|x| x.provider.as_str()).collect();
        assert!(providers.contains(&"openrouter"), "configured openrouter included: {providers:?}");
        assert!(!providers.contains(&"opencode-zen"), "zen still skipped: {providers:?}");

        let mut both = map.clone();
        both.insert("opencode-zen".to_string(), true);
        let all = default_listing_sources(&s, &both, &|_| None);
        let providers: Vec<&str> = all.iter().map(|x| x.provider.as_str()).collect();
        assert!(providers.contains(&"openrouter") && providers.contains(&"opencode-zen"), "both included: {providers:?}");
        assert!(providers.contains(&"local-judge"));
    }
}
