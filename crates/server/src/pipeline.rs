//! Plan Task 9 (shared pipeline seams) + Task 18 prep: session context,
//! router resolution, passthrough fields, candidate/budget hooks.
//!
//! Owns the small types Task 9/10 need from the pipeline without waiting
//! for the Task 16 brain adapter / Task 17 failover walker / Task 18
//! session store: [`SessionContext`] (spec §7.2), router-key resolution
//! (spec §7.2/R1), OpenAI passthrough field preparation (spec §7.9), an
//! ordered candidate provider hook, and the per-key budget hook (Task 22
//! fills the real spend table; see [`BudgetChecker`]).
//!
//! Purpose classification, session keying/store, and settlement live in
//! Task 18 (`pipeline.rs` + `sessions.rs`); they build on
//! [`SessionContext`] from here.

use autorouter_core_impl::config::{
    parse_config_value, parse_ref_value, slugify_router_id, Config, TIER_NAMES,
};
/// Re-exported so sibling modules/tests can name the resolved-router cfg
/// type through the pipeline surface (B15 connections tests).
pub use autorouter_core_impl::config::RouterCfg;
use autorouter_core_impl::ModelRef;
use axum::http::HeaderMap;
use serde_json::{json, Value};

use crate::upstream::{Candidate, Dialect};

/// Max affinity / `prompt_cache_key` length (spec §7.2, §7.9).
pub const MAX_AFFINITY_CHARS: usize = 64;

/// Verified DuskRouter client key (Task 22 `auth.rs`/`keys.rs` fill the
/// real store; the proxy verifier returns this shape).
#[derive(Debug, Clone, PartialEq)]
pub struct KeyGrant {
    /// Virtual-key id when known (master key: `None`).
    pub key_id: Option<String>,
    /// Profile grants `chat` (`/v1/*`) – spec §6.2/§18.
    pub can_chat: bool,
    /// Optional per-key model allowlist (router names / direct refs /
    /// grouped names). Empty = every model (unchanged behaviour).
    pub allowed_models: Vec<String>,
}

impl KeyGrant {
    /// Master/static/no-profile grant: every model allowed.
    pub fn unrestricted(key_id: Option<String>, can_chat: bool) -> Self {
        Self { key_id, can_chat, allowed_models: Vec::new() }
    }

    /// True when this grant carries no model restriction.
    pub fn is_unrestricted(&self) -> bool {
        self.allowed_models.is_empty()
    }
}

/// Per-key budget gate (Task 22 owns `key_spend` + period accounting).
///
/// `Err(reset_after_s)` means over budget: the proxy answers
/// `402` + `Retry-After: <reset_after_s>` (seconds to the next period
/// reset, America/New_York — see [`seconds_until_period_reset`]). The
/// default checker is uncapped (spec §6.4 "no budget = uncapped").
pub trait BudgetChecker: Send + Sync {
    fn check_budget(&self, grant: &KeyGrant) -> Result<(), u64>;
}

/// Budget checker that never refuses (no budget configured).
#[derive(Debug, Default)]
pub struct NoopBudgetChecker;

impl BudgetChecker for NoopBudgetChecker {
    fn check_budget(&self, _grant: &KeyGrant) -> Result<(), u64> {
        Ok(())
    }
}

/// Seconds from `now_ms` (epoch ms) to the next `daily` or `monthly`
/// budget-period reset in `America/New_York` (decisions §18/§24).
/// Injected clock — tests never sleep. Falls back to UTC when the zone
/// database entry is unavailable.
pub fn seconds_until_period_reset(period: &str, now_ms: u64) -> u64 {
    use chrono::TimeZone as _;
    let tz: chrono_tz::Tz = "America/New_York"
        .parse()
        .unwrap_or(chrono_tz::Tz::UTC);
    let now_utc = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now_ms as i64)
        .unwrap_or_else(|| chrono::Utc::now());
    let now_local = now_utc.with_timezone(&tz);
    let next_local = if period.eq_ignore_ascii_case("monthly") {
        let (year, month) = next_month(now_local.format("%Y").to_string().parse::<i32>().unwrap_or(1970),
                                       now_local.format("%m").to_string().parse::<u32>().unwrap_or(1));
        tz.with_ymd_and_hms(year, month, 1, 0, 0, 0)
            .single()
            .unwrap_or_else(|| now_local + chrono::Duration::days(30))
    } else {
        let tomorrow = now_local.date_naive() + chrono::Duration::days(1);
        tz.with_ymd_and_hms(tomorrow.format("%Y").to_string().parse::<i32>().unwrap_or(1970),
                            tomorrow.format("%m").to_string().parse::<u32>().unwrap_or(1),
                            tomorrow.format("%d").to_string().parse::<u32>().unwrap_or(1),
                            0, 0, 0)
            .single()
            .unwrap_or_else(|| now_local + chrono::Duration::days(1))
    };
    let secs = (next_local - now_local).num_seconds();
    u64::try_from(secs).ok().filter(|s| *s > 0).unwrap_or(1)
}

fn next_month(year: i32, month: u32) -> (i32, u32) {
    if month >= 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    }
}

/// Request session context (spec §7.2). `x-opencode-session-id` is the
/// primary state key; when absent, Claude Code's
/// `x-claude-code-session-id` keys the persistent session instead
/// (affinity headers only feed cache keys).
#[derive(Debug, Clone)]
pub struct SessionContext {
    pub session_id: Option<String>,
    pub affinity: Option<String>,
    pub is_child: bool,
    /// Slice 1 (§5.1): relayed-but-unstored parent header value
    /// (`x-opencode-parent-session-id`, else `x-parent-session-id`).
    /// `None` = lead. Affinity is never a substitute (§38).
    pub parent_session_id: Option<String>,
    /// Slice 1 (A5.1): persisted task counter for this session at
    /// request start (0/None = none opened yet). The trial counter
    /// keys draws by (session, turn_index) so repeated identical asks
    /// ("ok") each draw; the engine stamps it from `SessionMeta`
    /// before `adapter.step`. `None` falls back to the ask hash.
    pub turn_index: Option<i64>,
    pub router_key: String,
    pub router_cfg: RouterCfg,
    /// Inbound OpenCode identity headers captured at ingress. Security
    /// decision: these values are internal-only — upstream derivation
    /// (`connections::go_session_header`) seeds opaque ids from the
    /// parsed session/affinity and raw values never leave DuskRouter.
    /// `(name, value)` pairs in canonical order, present headers only.
    pub relay_headers: Vec<(String, String)>,
    /// Outbound aliases for this request's harness ids, precomputed by the
    /// caller that owns the alias store (proxy ingress). Empty when no
    /// caller supplied a store; consumers then fall back to verbatim raw
    /// values (internal callers, judge/AI paths).
    pub aliases: crate::session_alias::SessionAliases,
}

/// OpenCode identity headers captured at ingress (internal only —
/// never relayed upstream raw; see `connections`).
pub const RELAY_HEADER_NAMES: [&str; 14] = [
    "x-opencode-session",
    "x-opencode-session-id",
    "x-opencode-parent-session-id",
    "x-parent-session-id",
    "x-session-affinity",
    "x-session-id",
    "x-opencode-project",
    "x-opencode-client",
    "user-agent",
    "traceparent",
    "b3",
    "x-claude-code-session-id",
    "x-claude-code-agent-id",
    "x-claude-code-parent-agent-id",
];

impl Default for SessionContext {
    fn default() -> Self {
        let cfg = parse_config_value(&json!({})).unwrap_or_default();
        Self {
            session_id: None,
            affinity: None,
            is_child: false,
            parent_session_id: None,
            turn_index: None,
            router_key: "auto".to_string(),
            router_cfg: cfg.default_router,
            relay_headers: Vec::new(),
            aliases: crate::session_alias::SessionAliases::default(),
        }
    }
}

impl SessionContext {
    /// Builds the context from request headers (spec §7.2): session id
    /// only from `x-opencode-session-id`, affinity from
    /// `x-session-affinity` | `x-session-id` | `x-opencode-session`
    /// clamped to 64 chars, parent headers only set `is_child`.
    pub fn from_headers(headers: &HeaderMap, router_key: String, router_cfg: RouterCfg) -> Self {
        let header_str = |name: &str| -> Option<String> {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        // Claude Code sends x-claude-code-session-id on every request
        // (plus agent ids for subagents); used as the state key only
        // when the OpenCode session header is absent, so pins and
        // escalation persist across Claude Code turns.
        let session_id = header_str("x-opencode-session-id")
            .or_else(|| header_str("x-claude-code-session-id"));
        let affinity = header_str("x-session-affinity")
            .or_else(|| header_str("x-session-id"))
            .or_else(|| header_str("x-opencode-session"))
            .or_else(|| header_str("x-claude-code-session-id"))
            .map(|s| clamp_chars(&s, MAX_AFFINITY_CHARS));
        let claude_agent_id = header_str("x-claude-code-agent-id");
        let claude_parent_agent_id = header_str("x-claude-code-parent-agent-id");
        let parent_session_id = header_str("x-opencode-parent-session-id")
            .or_else(|| header_str("x-parent-session-id"))
            .or_else(|| claude_parent_agent_id);
        let is_child = parent_session_id.is_some() || claude_agent_id.is_some();
        // Capture the ingress identity set (presence-only, internal use).
        let relay_headers: Vec<(String, String)> = RELAY_HEADER_NAMES
            .iter()
            .filter_map(|name| header_str(name).map(|v| (name.to_string(), v)))
            .collect();
        Self {
            session_id,
            affinity,
            is_child,
            parent_session_id,
            turn_index: None,
            router_key,
            router_cfg,
            relay_headers,
            aliases: crate::session_alias::SessionAliases::default(),
        }
    }

    /// Attaches the outbound aliases for this request's harness ids:
    /// session ↔ parent ↔ Claude. Only IDs that are actually present on
    /// this context get aliased (headerless/internal contexts stay empty).
    pub fn with_aliases(
        mut self,
        store: &crate::session_alias::SessionAliasStore,
    ) -> Self {
        // Affinity is a session_raw candidate: affinity-only clients
        // (x-opencode-session only) carry their ses_ id there, and it
        // must alias like a session id or it leaks verbatim upstream.
        let session_raw = self
            .session_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.affinity.clone().filter(|s| !s.trim().is_empty()));
        let parent_raw = self.parent_session_id.clone();
        let claude_raw = session_raw.clone();
        // Claude subagent surface: the agent id rides relay_headers;
        // register it so the free relay aliases it (UUID shape).
        let agent_raw = self
            .relay_headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("x-claude-code-agent-id"))
            .map(|(_, v)| v.clone())
            .filter(|s| !s.trim().is_empty());
        let mut aliases = crate::session_alias::SessionAliases::default();
        if let Some(raw) = &session_raw {
            if !raw.trim().is_empty() {
                aliases.session = Some(store.alias_for(raw));
                aliases.session_raw = Some(raw.clone());
            }
        }
        if let Some(raw) = &parent_raw {
            if !raw.trim().is_empty() {
                aliases.parent = Some(store.alias_for(raw));
                aliases.parent_raw = Some(raw.clone());
            }
        }
        if let Some(raw) = &claude_raw {
            if !raw.trim().is_empty() {
                aliases.claude = Some(store.claude_alias_for(raw));
                aliases.claude_raw = Some(raw.clone());
            }
        }
        if let Some(raw) = &parent_raw {
            if !raw.trim().is_empty() {
                aliases.parent_claude = Some(store.claude_alias_for(raw));
                aliases.parent_claude_raw = Some(raw.clone());
            }
        }
        if let Some(raw) = &agent_raw {
            aliases.agent = Some(store.claude_alias_for(raw));
            aliases.agent_raw = Some(raw.clone());
        }
        self.aliases = aliases;
        self
    }

    /// Inbound User-Agent captured at ingress (internal; never relayed).
    pub fn user_agent(&self) -> Option<&str> {
        self.relay_headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("user-agent"))
            .map(|(_, v)| v.as_str())
    }

    /// Affinity for cache keys: explicit affinity, else session id (§7.2).
    pub fn cache_affinity(&self) -> Option<String> {
        self.affinity
            .clone()
            .or_else(|| self.session_id.clone())
            .map(|s| clamp_chars(&s, MAX_AFFINITY_CHARS))
            .filter(|s| !s.is_empty())
    }
}

/// Clamps to at most `max` Unicode chars (never splits a char).
pub fn clamp_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Router resolved from the request `model` (spec §7.2/R1).
#[derive(Debug, Clone)]
pub struct ResolvedRouter {
    /// `"auto"`, a named-router map key, or a role id.
    pub router_key: String,
    pub router_cfg: RouterCfg,
    /// Role ladder refs when `model` is a root `routes` role id.
    pub role_refs: Option<Vec<ModelRef>>,
    /// Direct `<conn>/<model>` pick (spec §1.4): the proxy must skip
    /// JEV/adapter/trial/aux entirely and walk catalog candidates.
    pub is_direct: bool,
    /// Grouped-name pick (normalized key called directly): balances
    /// + fails over across group members like a router tier. `None`
    /// for every other resolution (legacy refs unchanged).
    pub grouped_key: Option<String>,
}

/// Strips the `#variant` suffix (`conn/model#max` → `conn/model`).
/// The variant selects effort only; the model identity is unchanged.
pub fn strip_variant_suffix(model: &str) -> &str {
    match model.rfind('#') {
        Some(i) if i > 0 => &model[..i],
        _ => model,
    }
}

/// One shared per-key model gate (12-28). Every `/v1/*` route that can
/// reach a model — chat/responses/messages, audio, systemone — goes
/// through this check against the *resolved* request, and
/// [`filter_candidates_for_key`] applies the same rule to every
/// candidate a router/group/failover walk could reach. Empty
/// allowlist = every model (unchanged behaviour).
///
/// Matching (after trimming + stripping the picker `duskrouter/`
/// prefix and any `#variant` suffix):
/// - a ticked router name (slug, map key, role id, or `Auto`) allows
///   the request when it resolves to that router — and, for
///   candidates, any model in that router's own tiers/shareGroups;
/// - a ticked direct ref (`conn/model`) allows that exact model on
///   that connection (legacy `claude-headless` alias counts as
///   `claude-bridge`), including `#variant` spellings;
/// - a ticked grouped name allows its group; for candidates, a ticked
///   member ref also allows that member inside its group. A different
///   model never passes via a grouped tick.
pub fn key_allows_request(
    grant: &KeyGrant,
    config: &Value,
    requested_model: &str,
    resolved: &ResolvedRouter,
) -> bool {
    if grant.is_unrestricted() {
        return true;
    }
    let allowed: Vec<String> = grant
        .allowed_models
        .iter()
        .map(|a| strip_variant_suffix(strip_duskrouter_prefix(a.trim())).trim().to_string())
        .filter(|a| !a.is_empty())
        .collect();
    if allowed.is_empty() {
        return true;
    }
    let requested = strip_variant_suffix(strip_duskrouter_prefix(requested_model.trim())).trim();
    // Ticked router (request resolves to that router).
    for a in &allowed {
        if crate::grouping::group_id_for_key(a) == crate::grouping::group_id_for_key(requested) {
            // Exact name tick (router slug / role / Auto / grouped name).
            if !resolved.is_direct {
                return true;
            }
            if let Some(key) = &resolved.grouped_key {
                if a == key {
                    return true;
                }
            }
        }
        if !resolved.is_direct && a.eq_ignore_ascii_case(&resolved.router_key) {
            return true;
        }
        if !resolved.is_direct && slugify_router_id(a) == slugify_router_id(&resolved.router_key) {
            return true;
        }
        if !resolved.is_direct && a.eq_ignore_ascii_case(&resolved.router_cfg.id) {
            return true;
        }
    }
    // Direct pick: ticked exact ref, or ticked group containing it.
    if resolved.is_direct {
        if let Some(refs) = &resolved.role_refs {
            for r in refs {
                let this = format!("{}/{}", r.provider, r.model);
                if allowed.iter().any(|a| a.eq_ignore_ascii_case(&this) || a.eq_ignore_ascii_case(&r.model)) {
                    return true;
                }
                if let Some(key) = &resolved.grouped_key {
                    if allowed.iter().any(|a| a == key) {
                        return true;
                    }
                    return false;
                }
            }
        }
        return false;
    }
    // Router request: ticked when any allowed entry names a model in
    // this router's tiers? No — a ticked model does NOT tick its
    // router (only ticking the router itself does). Role ladders are
    // router-like: role_refs carry the refs, router_key is the role.
    if resolved.role_refs.is_some() {
        return allowed.iter().any(|a| a.eq_ignore_ascii_case(&resolved.router_key));
    }
    false
}

/// `Result` form of [`key_allows_request`] (message for the 403 body).
pub fn check_request_model(
    grant: &KeyGrant,
    config: &Value,
    requested_model: &str,
    resolved: &ResolvedRouter,
) -> Result<(), String> {
    if key_allows_request(grant, config, requested_model, resolved) {
        Ok(())
    } else {
        Err(model_not_allowed_message(requested_model))
    }
}

/// Candidate-level belt for [`key_allows_request`]: keep only
/// candidates this key may use. A ticked router keeps its tier /
/// shareGroup models (any provider); a ticked direct ref keeps that
/// exact (conn, model); a ticked group keeps its members (a ticked
/// member ref narrows the group to that member). Empty = keep all.
pub fn filter_candidates_for_key(
    grant: &KeyGrant,
    config: &Value,
    resolved: &ResolvedRouter,
    candidates: Vec<crate::upstream::Candidate>,
) -> Vec<crate::upstream::Candidate> {
    if grant.is_unrestricted() {
        return candidates;
    }
    let allowed: Vec<String> = grant
        .allowed_models
        .iter()
        .map(|a| strip_variant_suffix(strip_duskrouter_prefix(a.trim())).trim().to_string())
        .filter(|a| !a.is_empty())
        .collect();
    if allowed.is_empty() {
        return candidates;
    }
    let router_refs: Vec<ModelRef> = resolved
        .router_cfg
        .tiers
        .iter()
        .flatten()
        .cloned()
        .chain(resolved.router_cfg.share_groups.iter().flatten().flatten().cloned())
        .collect();
    let role_refs: Vec<ModelRef> = resolved.role_refs.clone().unwrap_or_default();
    let in_router = |c: &crate::upstream::Candidate| -> bool {
        router_refs.iter().any(|r| r.provider == c.r.provider && r.model == c.r.model)
            || role_refs.iter().any(|r| r.provider == c.r.provider && r.model == c.r.model)
    };
    let router_ticked = !resolved.is_direct
        && allowed.iter().any(|a| {
            a.eq_ignore_ascii_case(&resolved.router_key)
                || a.eq_ignore_ascii_case(&resolved.router_cfg.id)
                || slugify_router_id(a) == slugify_router_id(&resolved.router_key)
                || {
                    // Ticked by the name the client used (slug/role).
                    crate::grouping::group_id_for_key(a)
                        == crate::grouping::group_id_for_key(&resolved.router_key)
                }
        });
    let grouped_key = resolved.grouped_key.clone();
    candidates
        .into_iter()
        .filter(|c| {
            // Ticked router: its own tier models, any provider.
            if router_ticked && in_router(c) {
                return true;
            }
            // Ticked exact direct ref (case-insensitive conn/model).
            let this = format!("{}/{}", c.r.provider, c.r.model);
            if allowed.iter().any(|a| a.eq_ignore_ascii_case(&this)) {
                return true;
            }
            // Grouped pick: ticked group name keeps every member;
            // a ticked member ref (checked above) narrows to it. A
            // different model never passes via the group tick.
            if let Some(key) = &grouped_key {
                if allowed.iter().any(|a| a == key) {
                    return true;
                }
                // Member of the resolved group ticked by bare model id.
                if allowed.iter().any(|a| a.eq_ignore_ascii_case(&c.r.model)) {
                    return true;
                }
            }
            false
        })
        .collect()
}

/// Error for a refused model (403, clear, never retried).
pub const MODEL_NOT_ALLOWED_CODE: &str = "model_not_allowed";

pub fn model_not_allowed_message(requested: &str) -> String {
    format!("this API key may not use model `{requested}`")
}

/// Strips the optional picker prefix (`duskrouter/Auto` → `Auto`, R1).
pub fn strip_duskrouter_prefix(model: &str) -> &str {
    match model.split_once('/') {
        Some((prefix, rest)) if prefix.eq_ignore_ascii_case("duskrouter") && !rest.is_empty() => rest,
        _ => model,
    }
}

/// Parses the core `Config` from a merged config document's `auto`
/// block. Missing block → core defaults (empty ladders).
pub fn parse_auto_config(merged: &Value) -> Config {
    let auto = merged.get("auto").cloned().unwrap_or_else(|| json!({}));
    parse_config_value(&auto).unwrap_or_default()
}

/// Configured JEV-fallback tier from the merged doc
/// (`duskrouter.jevFallbackTier`: `"Simple"` | `"Medium"` | `"Complex"` |
/// `"Maximum"`; configuration keys stay upper-case internally, so
/// `"SIMPLE"`/`"REASONING"` spellings are accepted too). Read live per
/// request (spec §36) so a GUI save applies without restarting the
/// engine; missing/unknown values (and a judge outage with no pin)
/// default to `Medium`, not `Simple`. Explicit `"Simple"` still works.
/// An unjudged verdict must not step a pinned session down: callers
/// hold the warm pin (see `apply_jev_fallback`).
pub fn jev_fallback_tier(merged: &Value) -> crate::jev::Tier {
    use crate::jev::Tier;
    let raw = merged
        .get("duskrouter")
        .and_then(|v| v.get("jevFallbackTier"))
        .and_then(Value::as_str)
        .unwrap_or("Medium")
        .trim()
        .to_ascii_lowercase();
    match raw.as_str() {
        "simple" => Tier::Simple,
        "complex" => Tier::Complex,
        "maximum" | "reasoning" => Tier::Reasoning,
        _ => Tier::Medium,
    }
}

/// Apply the configured JEV-fallback tier to a failed verdict
/// (Heuristic/Disabled with no tier): `tier` takes the live-config
/// fallback, `choice` stays the upper-case config key name. Server and
/// Coalesced verdicts (and tier-less Disabled checks) are untouched,
/// and the source is never rewritten — the adapter still sees a
/// non-server verdict and lets the core heuristic run (spec §36).
pub fn apply_jev_fallback(
    verdict: &mut crate::jev::TierVerdict,
    merged: &Value,
    pin_tier: Option<&str>,
) {
    if verdict.tier.is_some() {
        return;
    }
    if !matches!(
        verdict.source,
        crate::jev::JevSource::Heuristic | crate::jev::JevSource::Disabled
    ) {
        return;
    }
    // Finding 9: a judge outage must hold the warm pin's tier instead
    // of applying the fallback when the fallback is higher (outage
    // bump + provider-cache loss). The D3 source gate above is
    // unchanged — the adapter still only steps Server/Coalesced
    // verdicts; this only changes WHICH tier the failed verdict
    // carries. No warm pin (None/unparseable): configured fallback.
    if let Some(held) = pin_tier
        .and_then(|p| canonical_tier_name(Some(p)))
        .and_then(|c| crate::jev::Tier::from_label(&c))
        .or_else(|| pin_tier.and_then(crate::jev::Tier::from_label))
    {
        verdict.tier = Some(held);
        verdict.choice = Some(held.as_str().to_string());
        return;
    }
    let tier = jev_fallback_tier(merged);
    verdict.tier = Some(tier);
    verdict.choice = Some(tier.as_str().to_string());
}

/// Fallback tier for one router: the router's own
/// `auto.routers.<key>.jev.fallbackTier` (or the default router's
/// top-level `auto.jev.fallbackTier`) when it parses to a tier, else
/// the global `duskrouter.jevFallbackTier`.
pub fn jev_fallback_tier_for(merged: &Value, router_key: Option<&str>) -> crate::jev::Tier {
    use crate::jev::Tier;
    let raw = router_key.and_then(|key| {
        let escaped = key.replace('~', "~0").replace('/', "~1");
        merged
            .pointer(&format!("/auto/routers/{escaped}/jev/fallbackTier"))
            .and_then(Value::as_str)
    });
    let raw = match raw {
        Some(s) if !s.trim().is_empty() => Some(s),
        _ => merged
            .pointer("/auto/jev/fallbackTier")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty()),
    };
    match raw {
        Some(s)
            if let Some(canon) = canonical_tier_name(Some(s)) =>
        {
            Tier::from_label(&canon).unwrap_or_else(|| jev_fallback_tier(merged))
        }
        _ => jev_fallback_tier(merged),
    }
}

/// [`apply_jev_fallback`] with a per-router fallback override
/// (`router_key` → `auto.routers.<key>.jev.fallbackTier`).
pub fn apply_jev_fallback_for(
    verdict: &mut crate::jev::TierVerdict,
    merged: &Value,
    pin_tier: Option<&str>,
    router_key: Option<&str>,
) {
    if verdict.tier.is_some() {
        return;
    }
    if !matches!(
        verdict.source,
        crate::jev::JevSource::Heuristic | crate::jev::JevSource::Disabled
    ) {
        return;
    }
    if let Some(held) = pin_tier
        .and_then(|p| canonical_tier_name(Some(p)))
        .and_then(|c| crate::jev::Tier::from_label(&c))
        .or_else(|| pin_tier.and_then(crate::jev::Tier::from_label))
    {
        verdict.tier = Some(held);
        verdict.choice = Some(held.as_str().to_string());
        return;
    }
    let tier = jev_fallback_tier_for(merged, router_key);
    verdict.tier = Some(tier);
    verdict.choice = Some(tier.as_str().to_string());
}

/// Enabled root `routes` roles: keys with a non-empty ref array (§10.1).
pub fn enabled_role_ids(merged: &Value) -> Vec<String> {
    let Some(routes) = merged.get("routes").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = routes
        .iter()
        .filter(|(_k, v)| v.as_array().map_or(false, |a| !a.is_empty()))
        .map(|(k, _v)| k.clone())
        .collect();
    ids.sort();
    ids
}

/// Picker ids for `GET /v1/models`: named-router slugs, enabled roles
/// (spec §9.1; the default router is internal and no longer a picker
/// entry — only the named routers are). Deterministic order,
/// de-duplicated.
pub fn picker_model_ids(merged: &Value) -> Vec<String> {
    let cfg = parse_auto_config(merged);
    let mut ids: Vec<String> = Vec::new();
    let mut slugs: Vec<String> = cfg.routers.values().map(|r| r.id.clone()).collect();
    slugs.sort();
    for slug in slugs {
        if !ids.contains(&slug) {
            ids.push(slug);
        }
    }
    for role in enabled_role_ids(merged) {
        if !ids.contains(&role) {
            ids.push(role);
        }
    }
    ids
}

/// True when `id` is a picker model id (named-router slug or enabled role).
pub fn is_picker_model_id(merged: &Value, id: &str) -> bool {
    picker_model_ids(merged).contains(&id.to_string())
}

/// Resolves the request `model` to a router (spec §7.2): slug (or map
/// key) → named router; root role id → role ladder; anything else
/// (including `"auto"` — the default router is internal, not a picker
/// entry) is `400 no_capacity` (§7.2). The default router
/// still serves role ladders and direct picks internally below.
pub fn resolve_router(merged: &Value, requested_model: &str) -> Result<ResolvedRouter, String> {
    let model = strip_duskrouter_prefix(requested_model.trim());
    let cfg = parse_auto_config(merged);
    if model.is_empty() {
        return Err("model is required".to_string());
    }
    // NOTE: no `"auto"` short-circuit — the default router is internal
    // (role ladders + direct picks below carry its config), never a
    // picker entry. `"auto"` falls through to the unknown-model error.
    // Named router by slug id or map key (§7.2 "slug→key by id").
    let slug = slugify_router_id(model);
    for router in cfg.routers.values() {
        if router.id == slug || router.key == model {
            return Ok(ResolvedRouter {
                router_key: router.key.clone(),
                router_cfg: router.clone(),
                role_refs: None,
                is_direct: false,
                grouped_key: None,
            });
        }
    }
    // Role id from root `routes` (never JEV, §12.3).
    if let Some(route_refs) = merged
        .get("routes")
        .and_then(|r| r.get(model))
        .and_then(Value::as_array)
    {
        let refs: Vec<ModelRef> = route_refs.iter().filter_map(parse_ref_value).collect();
        if !refs.is_empty() {
            return Ok(ResolvedRouter {
                router_key: model.to_string(),
                router_cfg: cfg.default_router.clone(),
                role_refs: Some(refs),
                is_direct: false,
                grouped_key: None,
            });
        }
    }
    // Direct branch LAST (spec §1.4): strict `<conn>/<model>` parse;
    // `#variant` is dropped (default effort). Catalog eligibility is
    // re-checked in the proxy where the catalog lives — a config-only
    // hit here must never bypass that gate.
    if direct_models_enabled(merged) {
        // Legacy alias (core parse_ref alias): an old `claude-headless/*`
        // direct pick resolves onto the sidecar connection.
        if let Ok(mut parsed) = autorouter_core_impl::parse_ref(model) {
            if parsed.provider == "claude-headless" {
                parsed.provider = "claude-bridge".to_string();
            }
            let conn_exists = merged
                .get("duskrouter")
                .and_then(|d| d.get("connections"))
                .and_then(Value::as_object)
                .is_some_and(|conns| {
                    conns
                        .get(&parsed.provider)
                        .is_some_and(crate::config_store::connection_enabled)
                });
            if conn_exists {
                return Ok(ResolvedRouter {
                    router_key: "auto".to_string(),
                    router_cfg: cfg.default_router.clone(),
                    role_refs: Some(vec![ModelRef {
                        provider: parsed.provider,
                        model: parsed.model,
                        variant: None,
                        cost_per_1k: None,
                    }]),
                    is_direct: true,
                    grouped_key: None,
                });
            }
        }
        // Grouped name LAST (after exact conn/model): a bare
        // normalized key (e.g. `shared-model`) resolves direct over
        // its group members. Catalog eligibility/group membership
        // re-checked in proxy (config-only never gates).
        if crate::grouping::grouping_of(merged).auto_group {
            let key = crate::config_store::normalized_model_key(model);
            // Legit grouped names are bare normalized keys (or a
            // `vendor/model` whose LAST segment is the key). Reject
            // empties and `#` variants here (direct branch owns #).
            let looks_grouped = !key.is_empty()
                && !model.contains('#')
                && !model.ends_with('/')
                && (!model.contains('/') || crate::grouping::grouping_of(merged).join_models.contains_key(&key));
            if looks_grouped && !crate::grouping::model_split(&crate::grouping::grouping_of(merged), &key) {
                let g = crate::grouping::grouping_of(merged);
                // Any configured connection could serve it; proxy
                // expands from catalog. First member is a placeholder
                // ref the proxy replaces wholesale for grouped picks.
                let first_conn = merged
                    .get("duskrouter")
                    .and_then(|d| d.get("connections"))
                    .and_then(Value::as_object)
                    .and_then(|o| {
                        o.iter()
                            .find(|(_, v)| crate::config_store::connection_enabled(v))
                            .map(|(k, _)| k.clone())
                    })
                    .unwrap_or_default();
                if !first_conn.is_empty() || !g.join_models.is_empty() {
                    // Only claim grouped when a join override exists
                    // or the key has no slash (bare name) — a bare key
                    // with a slash means `vendor/model` someone typed;
                    // normalize it too so `anthropic/shared-model`
                    // reaches the same group. Proxy verifies ≥2
                    // catalog members before serving grouped.
                    return Ok(ResolvedRouter {
                        router_key: "auto".to_string(),
                        router_cfg: cfg.default_router.clone(),
                        role_refs: Some(vec![ModelRef {
                            provider: first_conn,
                            model: model.to_string(),
                            variant: None,
                            cost_per_1k: None,
                        }]),
                        is_direct: true,
                        grouped_key: Some(key),
                    });
                }
            }
        }
    }
    Err(format!("unknown model `{requested_model}`"))
}

/// `duskrouter.exposeDirectModels` (spec §1.5): absent ⇒ on
/// (config-referenced scope only), explicit `false` ⇒ off.
pub fn direct_models_enabled(merged: &Value) -> bool {
    merged
        .get("duskrouter")
        .and_then(|d| d.get("exposeDirectModels"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn refs_match(a: &ModelRef, b: &ModelRef) -> bool {
    a.provider == b.provider
        && a.model == b.model
        && autorouter_core_impl::canon_variant(&a.variant)
            == autorouter_core_impl::canon_variant(&b.variant)
}

/// Tier name containing `target` in `cfg` (core `TIER_NAMES` order).
pub fn tier_of_ref(cfg: &RouterCfg, target: &ModelRef) -> Option<&'static str> {
    tier_of_ref_preferred(cfg, target, None)
}

/// Tier `target` was actually picked from: the preferred (judged /
/// brain) tier when that ladder contains `target`; otherwise the
/// first ladder (SIMPLE→REASONING) containing it. A model heading
/// several ladders labels SIMPLE by first-match even on a COMPLEX
/// verdict — the preferred tier keeps the record honest, and the
/// fallback is keep-today's-lookup last resort (failover outside
/// the preferred ladder, unknown refs).
pub fn tier_of_ref_preferred(
    cfg: &RouterCfg,
    target: &ModelRef,
    preferred: Option<&str>,
) -> Option<&'static str> {
    if let Some(idx) = preferred
        .and_then(|p| autorouter_core_impl::config::tier_index(p))
    {
        if cfg
            .tiers
            .get(idx)
            .is_some_and(|ladder| ladder.iter().any(|m| tier_ref_matches(m, target)))
        {
            return Some(TIER_NAMES[idx]);
        }
    }
    cfg.tiers.iter().enumerate().find_map(|(idx, ladder)| {
        ladder
            .iter()
            .any(|m| tier_ref_matches(m, target))
            .then_some(TIER_NAMES[idx])
    })
}

/// Tier-ladder match for `tier_of_ref_preferred`: exact ref equality, plus a
/// bare grouped config ref (empty provider, stored on named-router ladders)
/// matching a served ref by model + canonical variant regardless of the
/// provider the group expanded to (#32).
fn tier_ref_matches(config_ref: &ModelRef, target: &ModelRef) -> bool {
    refs_match(config_ref, target)
        || (config_ref.provider.is_empty()
            && config_ref.model == target.model
            && autorouter_core_impl::canon_variant(&config_ref.variant)
                == autorouter_core_impl::canon_variant(&target.variant))
}

/// Canonical upper-case tier name (`"complex"` → `"COMPLEX"`), `None`
/// for blank/unknown. Used to carry a preferred tier through
/// `adapter::CommitMeta` into the pin label.
pub fn canonical_tier_name(tier: Option<&str>) -> Option<String> {
    // M1: the GUI displays the top tier as "Maximum"; accept that
    // label everywhere a tier name is read back.
    if tier.is_some_and(|t| t.trim().eq_ignore_ascii_case("maximum")) {
        return Some("REASONING".to_string());
    }
    let t = tier?.trim();
    if t.is_empty() {
        return None;
    }
    autorouter_core_impl::config::tier_index(t).map(|i| TIER_NAMES[i].to_string())
}

/// Applies the Task 9 passthrough fields for one upstream attempt
/// (spec §7.9): rewrites `model` to the upstream id, keeps
/// `prompt_cache_key` verbatim else injects affinity (≤64 chars,
/// OpenAI dialect only), and forces `stream_options.include_usage`
/// on every OpenAI-dialect request (preserving other options).
pub fn prepare_openai_body(body: &mut Value, target: &Candidate, ctx: &SessionContext) {
    let native = target.native_dialect();
    // #21: a non-default tier/ref variant (`model#effort`) overrides any
    // harness/device reasoning effort on the outbound body; absent or
    // `default` leaves the client body untouched.
    let effort_override = autorouter_core_impl::canon_variant(&target.r.variant)
        .map(|v| crate::anthropic::map_effort(v, target, None));
    // Anthropic /v1/messages passthrough: model rewrite plus the variant
    // effort override (plus the caller's max_tokens already in the body,
    // only clamped later). Never inject OpenAI chat fields.
    if native == Dialect::AnthropicMessages {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("model".to_string(), json!(target.r.model));
        }
        if let Some(v) = autorouter_core_impl::canon_variant(&target.r.variant) {
            crate::anthropic::apply_native_effort_override(body, target, v);
        }
        return;
    }
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    obj.insert("model".to_string(), json!(target.r.model));
    // Responses-native targets receive the client's /v1/responses body
    // verbatim (model rewrite above only) — no chat-only fields ever
    // injected (decisions §28 passthrough). A variant effort still wins
    // over the client's `reasoning.effort` while preserving siblings.
    if obj.contains_key("input")
        && native == Dialect::Responses
        && !obj.contains_key("messages")
    {
        if let Some(mapped) = &effort_override {
            let mut reasoning = obj
                .get("reasoning")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            reasoning.insert("effort".into(), json!(mapped));
            obj.insert("reasoning".into(), Value::Object(reasoning));
            obj.remove("reasoning_effort");
        }
        return;
    }
    // Gemini OpenAI-compat: model rewrite only — no prompt_cache_key /
    // stream_options injection of our own. Client-sent
    // stream_options.include_usage is left untouched: Google's own
    // OpenAI-compat streaming example passes it (verified
    // 2026-12-27, ai.google.dev/gemini-api/docs/openai extra_body
    // streaming example), so docs do not say it is unsupported.
    if crate::connections::ConnectionKind::parse(
        target.meta.get("connectionType").and_then(Value::as_str).unwrap_or(""),
    ) == crate::connections::ConnectionKind::Gemini
    {
        if let Some(mapped) = &effort_override {
            // Google's OpenAI-compat endpoint accepts low/medium/high only.
            let effort = if mapped == "xhigh" { "high" } else { mapped.as_str() };
            obj.insert("reasoning_effort".to_string(), json!(effort));
        }
        return;
    }
    if target.dialect == Dialect::OpenAiChat && native == Dialect::OpenAiChat {
        if let Some(mapped) = &effort_override {
            obj.insert("reasoning_effort".to_string(), json!(mapped));
            if let Some(r) = obj.get_mut("reasoning").and_then(Value::as_object_mut) {
                if r.contains_key("effort") {
                    r.insert("effort".to_string(), json!(mapped));
                }
            }
        }
        let has_cache_key = obj
            .get("prompt_cache_key")
            .and_then(Value::as_str)
            .map_or(false, |s| !s.is_empty());
        if !has_cache_key {
            // Fresh cache keys are reserved to this conversation's alias
            // (never the raw harness id); a key the client already sent is
            // left to the body walker, which aliases any ses_ token in it.
            let key = ctx
                .aliases
                .session
                .clone()
                .or_else(|| ctx.cache_affinity());
            if let Some(affinity) = key {
                obj.insert("prompt_cache_key".to_string(), json!(affinity));
            }
        }
        let stream_options = obj
            .entry("stream_options".to_string())
            .or_insert_with(|| json!({}));
        if let Some(opts) = stream_options.as_object_mut() {
            opts.insert("include_usage".to_string(), json!(true));
        } else {
            obj.insert(
                "stream_options".to_string(),
                json!({"include_usage": true}),
            );
        }
    }
}

/// Ordered candidate provider hook. The default implementation walks
/// config ladders; Task 16/17 (brain pick + failover) replaces it.
pub trait CandidateProvider: Send + Sync {
    /// Ordered candidates for `model_id` (brain pick first, ladder
    /// order after — spec §7.7). `Err` → `400 no_capacity`.
    fn candidates_for(
        &self,
        ctx: &SessionContext,
        model_id: &str,
        config: &Value,
    ) -> Result<Vec<Candidate>, String>;
}

/// Closures satisfy [`CandidateProvider`] (tests / Task 17 walker).
impl<F> CandidateProvider for F
where
    F: Fn(&SessionContext, &str, &Value) -> Result<Vec<Candidate>, String> + Send + Sync,
{
    fn candidates_for(
        &self,
        ctx: &SessionContext,
        model_id: &str,
        config: &Value,
    ) -> Result<Vec<Candidate>, String> {
        self(ctx, model_id, config)
    }
}

/// True when the inbound request carries an OpenCode session
/// identity: an aliased session, a parsed session/affinity id, or a
/// session-bearing relay header (incl. any `ses_` token). A bare
/// device sending none of these has nothing for the free-tier relay
/// to alias, so free Go/Zen candidates are skipped for it (paid
/// Go/Zen need no inbound session — `go_session_header` derives one).
pub(crate) fn has_opencode_session_identity(ctx: &SessionContext) -> bool {
    if ctx
        .aliases
        .session
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        return true;
    }
    if ctx.cache_affinity().is_some() {
        return true;
    }
    ctx.relay_headers.iter().any(|(name, value)| {
        let value = value.trim();
        if value.is_empty() {
            return false;
        }
        if value.contains("ses_") {
            return true;
        }
        let lower = name.to_ascii_lowercase();
        lower != "user-agent"
            && (lower.contains("session")
                || lower.contains("parent")
                || lower.contains("agent"))
    })
}

/// True for a free (`free` in the model id) ref on an OpenCode
/// Go/Zen connection (config type wins; id prefix when unconfigured).
pub(crate) fn is_free_go_zen_ref(config: &Value, r: &ModelRef) -> bool {
    if !r.model.to_ascii_lowercase().contains("free") {
        return false;
    }
    match config
        .pointer("/duskrouter/connections")
        .and_then(|c| c.get(&r.provider))
    {
        Some(entry) => crate::connections::connection_entry_is_opencode(&r.provider, entry),
        None => {
            autorouter_core_impl::allowance::opencode_kind(&r.provider, None).is_opencode()
        }
    }
}

/// Default provider: role-route order for roles, flattened tier ladders
/// (SIMPLE→REASONING) for routers. Dialect/limits come from the
/// `duskrouter` settings; Task 16/19/20 refine via catalog metadata.
#[derive(Debug, Default)]
pub struct ConfigCandidateProvider;

impl CandidateProvider for ConfigCandidateProvider {
    fn candidates_for(
        &self,
        ctx: &SessionContext,
        model_id: &str,
        config: &Value,
    ) -> Result<Vec<Candidate>, String> {
        let resolved = resolve_router(config, model_id)?;
        let refs: Vec<ModelRef> = match &resolved.role_refs {
            Some(refs) => refs.clone(),
            None => resolved
                .router_cfg
                .tiers
                .iter()
                .flatten()
                .cloned()
                .collect(),
        };
        let mut refs = refs;
        // Slice 5 (§5.9): append the trial candidate so the failover
        // walk can serve it when the adapter substitutes (brain pick
        // reorders it to head). Idempotent: a candidate already in a
        // ladder is never duplicated. Finding 1: only sub-agent turns
        // may carry it — on a lead or shadow turn a fully-failed ladder
        // would silently serve the trial model, row unmarked.
        {
            let cfg = parse_auto_config(config);
            let rcfg = if resolved.router_key == "auto" || resolved.router_key.is_empty() {
                &cfg.default_router
            } else {
                cfg.routers.get(&resolved.router_key).unwrap_or(&cfg.default_router)
            };
            let is_child_turn = ctx.is_child
                || ctx.parent_session_id.as_deref().is_some_and(|s| !s.trim().is_empty());
            let mode_shadow = rcfg.mode == autorouter_core_impl::config::Mode::Shadow;
            if rcfg.trial_enabled && is_child_turn && !mode_shadow {
                if let Some(cand) = rcfg.trial_candidate.clone() {
                    let dup = refs.iter().any(|r| {
                        r.provider == cand.provider
                            && r.model == cand.model
                            && autorouter_core_impl::canon_variant(&r.variant)
                                == autorouter_core_impl::canon_variant(&cand.variant)
                    });
                    if !dup {
                        refs.push(cand);
                    }
                }
            }
        }
        // Disabled connections serve nothing: drop their refs here
        // (bare grouped refs carry no provider and stay; expansion
        // only reaches enabled catalogued connections).
        refs.retain(|r| {
            config
                .get("duskrouter")
                .and_then(|d| d.get("connections"))
                .and_then(|c| c.get(&r.provider))
                .map(crate::config_store::connection_enabled)
                .unwrap_or(true)
        });
        // Bare device (no session identity): free Go/Zen models need
        // a harness session for the aliased relay, so skip them and
        // serve paid tiers instead. With identity they stay.
        if !has_opencode_session_identity(ctx) {
            refs.retain(|r| !is_free_go_zen_ref(config, r));
        }
        Ok(refs
            .into_iter()
            .map(|r| {
                let mut c = candidate_from_config(config, r.clone());
                if c.supports_vision.is_none() {
                    c.supports_vision = crate::catalog::config_supports(r.provider.as_str(), r.model.as_str(), config, "vision");
                }
                if c.supports_document.is_none() {
                    c.supports_document = crate::catalog::config_supports(r.provider.as_str(), r.model.as_str(), config, "document");
                }
                if c.supports_audio.is_none() {
                    c.supports_audio = crate::catalog::config_supports(r.provider.as_str(), r.model.as_str(), config, "audio");
                }
                if c.supports_video.is_none() {
                    c.supports_video = crate::catalog::config_supports(r.provider.as_str(), r.model.as_str(), config, "video");
                }
                c
            })
            .collect())
    }
}

/// Extracts a catalog native-API id string from an `api` value: a plain
/// string, or an object map (first non-empty string key wins).
fn api_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Object(map) => map
            .keys()
            .find(|k| !k.trim().is_empty())
            .map(|k| k.trim().to_string()),
        _ => None,
    }
}

/// Optional per-router send-budget override (`auto.routers.<key>
/// .maxFailoverAttempts`, issue 20); `None` = use the global
/// `duskrouter.maxFailoverAttempts` default.
pub fn router_max_failover_attempts(merged: &Value, router_key: &str) -> Option<u32> {
    if router_key.is_empty() {
        return None;
    }
    let escaped = router_key.replace('~', "~0").replace('/', "~1");
    let entry = merged.pointer(&format!("/auto/routers/{escaped}"))?;
    let raw = entry
        .get("maxFailoverAttempts")
        .or_else(|| entry.get("max_failover_attempts"))
        .and_then(Value::as_u64)?;
    Some((raw as u32).clamp(1, 7))
}

/// Effective fallback cooldown for a router (`RouterCfg.cooldown_ms`
/// honors `auto.routers.<key>.cooldownMs`; issue 20); 0 maps back to
/// the 240 s default.
pub fn router_cooldown_ms(
    cfg: &autorouter_core_impl::config::Config,
    router_key: &str,
) -> u64 {
    let rcfg = if router_key.is_empty() || router_key == "auto" {
        &cfg.default_router
    } else {
        cfg.routers
            .get(router_key)
            .unwrap_or(&cfg.default_router)
    };
    if rcfg.cooldown_ms == 0 {
        crate::failover::DEFAULT_COOLDOWN_MS
    } else {
        rcfg.cooldown_ms
    }
}

/// Catalog `api` for one ref from config (decisions §28). Looks under
/// `duskrouter.models["provider/model"]` (`api`, then `recommended_api`),
/// then the connection's `models[model]` entry. `None` when unknown.
pub fn catalog_api_for(config: &Value, r: &ModelRef) -> Option<String> {
    let dr = config.get("duskrouter")?;
    let canon = format!("{}/{}", r.provider, r.model);
    for key in ["api", "recommended_api"] {
        if let Some(v) = dr
            .get("models")
            .and_then(|m| m.get(&canon))
            .and_then(|e| e.get(key))
        {
            if let Some(api) = api_string(v) {
                return Some(api);
            }
        }
    }
    let entry = dr
        .get("connections")?
        .get(&r.provider)?
        .get("models")?
        .get(&r.model)?;
    for key in ["api", "recommended_api"] {
        if let Some(v) = entry.get(key) {
            if let Some(api) = api_string(v) {
                return Some(api);
            }
        }
    }
    None
}

/// Native-API eligibility (decisions §28): a target is eligible only
/// when the client's dialect matches the target's native API. The one
/// sanctioned translation is an OpenAI-dialect client body to an
/// Anthropic-native target (spec §7.9); every other pair must be exact.
/// `generateContent` natives have no client dialect today, so they are
/// never eligible (until a Gemini client dialect exists).
pub fn native_api_matches(client: Dialect, target: &Candidate) -> bool {
    // I4 defense in depth: judge (systemone) models are never chat
    // candidates, even when the catalog lacks the row (config-ladder
    // fallback builds candidates with no catalog api stamp).
    // Embedding models (`api="embeddings"`) serve only /v1/embeddings,
    // never chat: native_dialect() falls back to the dialect field
    // for them, so reject by api here (HIGH: declared/discovered
    // embedding rows must not enter chat tiers/pickers).
    if target
        .api
        .as_deref()
        .map(|a| a.trim().eq_ignore_ascii_case("systemone"))
        .unwrap_or(false)
        || target
            .meta
            .get("api")
            .and_then(Value::as_str)
            .map(|a| a.trim().eq_ignore_ascii_case("systemone"))
            .unwrap_or(false)
        || target.meta.get("systemone").and_then(Value::as_bool) == Some(true)
        || target
            .api
            .as_deref()
            .map(|a| a.to_ascii_lowercase().contains("embedding"))
            .unwrap_or(false)
        || target
            .meta
            .get("api")
            .and_then(Value::as_str)
            .map(|a| a.to_ascii_lowercase().contains("embedding"))
            .unwrap_or(false)
    {
        return false;
    }
    let native = target.native_dialect();
    if let Some(api) = target.api.as_deref() {
        let lower = api.to_ascii_lowercase();
        if lower.contains("generatecontent") || lower.contains("gemini") {
            return false;
        }
    }
    client == native
        || (client == Dialect::OpenAiChat && native == Dialect::AnthropicMessages)
        // Go translates chat<->responses server-side ("every text model
        // also works through the other APIs"): a chat client may use a
        // responses-native model on a Go connection, sent as chat.
        // Responses clients keep exact-match (chat-native via responses
        // would need a client-body rewrite this router never does).
        || (client == Dialect::OpenAiChat && native == Dialect::Responses && crate::connections::ConnectionKind::parse(&target.meta.get("connectionType").and_then(Value::as_str).unwrap_or("")).is_go())
}

/// True when a chat client may serve a responses-native target on a
/// Go connection (server-side translation, no body rewrite; the send
/// dialect downgrades to chat in `proxy`/`upstream`).
pub fn go_chat_serves_responses_native(target: &Candidate) -> bool {
    target.native_dialect() == Dialect::Responses
        && crate::connections::ConnectionKind::parse(
            target.meta.get("connectionType").and_then(Value::as_str).unwrap_or(""),
        )
        .is_go()
}

/// Effective send dialect for one target (spec §7.7/§28): native API
/// wins, except a chat client on a Go connection may serve a
/// responses-native target through the chat endpoint (Go translates
/// chat<->responses server-side; no body rewrite). The decision is
/// made from the *inbound* dialect — attributable only — never from
/// body shape (Anthropic `messages` bodies would misfire it).
pub fn send_dialect_for(client: Dialect, target: &Candidate) -> Dialect {
    if client == Dialect::OpenAiChat && go_chat_serves_responses_native(target) {
        Dialect::OpenAiChat
    } else {
        target.native_dialect()
    }
}

/// Builds a [`Candidate`] from config settings + connection dialect.
pub fn candidate_from_config(config: &Value, r: ModelRef) -> Candidate {
    let dr = config.get("duskrouter");
    let context_limit = dr
        .and_then(|d| d.get("contextLimit"))
        .and_then(Value::as_u64)
        .unwrap_or(256_000);
    let output_limit = dr
        .and_then(|d| d.get("outputLimit"))
        .and_then(Value::as_u64)
        .unwrap_or(32_768);
    let conn_type = dr
        .and_then(|d| d.get("connections"))
        .and_then(|c| c.get(&r.provider))
        .and_then(|c| c.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    // Catalog native API (decisions §28): `duskrouter.models["provider/model"]`
    // may carry `api` (string or object map) / `recommended_api`; the
    // connection's model entry may too. Absent -> dialect fallback.
    let api = catalog_api_for(config, &r);
    // Stamp connectionType like catalog candidates do, so Go-connection
    // gates (chat->Go responses-native) see config-defined candidates too.
    let mut meta = serde_json::Map::new();
    if !conn_type.is_empty() {
        meta.insert(
            "connectionType".to_string(),
            Value::String(conn_type.to_string()),
        );
    }
    Candidate {
        supports_vision: crate::catalog::config_supports(r.provider.as_str(), r.model.as_str(), config, "vision"),
        supports_document: crate::catalog::config_supports(r.provider.as_str(), r.model.as_str(), config, "document"),
        supports_audio: crate::catalog::config_supports(r.provider.as_str(), r.model.as_str(), config, "audio"),
        supports_video: crate::catalog::config_supports(r.provider.as_str(), r.model.as_str(), config, "video"),
        r,
        context_window: context_limit.max(1),
        max_output_tokens: output_limit.max(1),
        supports_reasoning: false,
        supports_effort_param: false,
        dialect: if conn_type.eq_ignore_ascii_case("anthropic")
            || conn_type.eq_ignore_ascii_case("claude-bridge")
            || conn_type.eq_ignore_ascii_case("claude-token")
        {
            Dialect::AnthropicMessages
        } else {
            Dialect::OpenAiChat
        },
        api,
        meta,
    }
}

// ---------------------------------------------------------------------------
// Task 18: purpose classification, request analysis, settlement (§7.1/§7.3/§7.4/§8.3)
// ---------------------------------------------------------------------------

/// `Purpose` / `RequestAnalysis` / `ToolResultSig` are defined once in
/// `crate::adapter` (§7.3, B11) and re-exported here so the plan Task 18
/// surface (`crate::pipeline::Purpose` etc.) is the same type.
pub use crate::adapter::{Purpose, RequestAnalysis, ToolResultSig};

use crate::context_fit;
use crate::jev::conversation_parts;
use crate::pricing::PriceBook;
use crate::redact::Redactor;
use crate::sessions::SessionMeta;
use crate::store::{DecisionRow, Store, StoreError};

/// Default `duskrouter.titlePatterns` (spec §10.1 example).
pub const DEFAULT_TITLE_PATTERNS: [&str; 1] = ["^You name conversations"];
/// Default `duskrouter.compactionPatterns` substrings (spec §10.1).
pub const DEFAULT_COMPACTION_PATTERNS: [&str; 4] = [
    "## Objective",
    "## Next Move",
    "Do not continue task or call tools",
    "Return only",
];
/// Default `duskrouter.toolFailurePatterns` (spec §10.1; exit integers are
/// capture group 1 and post-checked `!= 0`, §7.4 — Rust regex has no lookahead).
pub const DEFAULT_TOOL_FAILURE_PATTERNS: [&str; 4] = [
    r#""resultType"\s*:\s*"error""#,
    r#""is_error"\s*:\s*true"#,
    r"exited (?:with )?code\s+(-?\d+)",
    r"exit code:\s*(-?\d+)",
];

/// Editable purpose signatures (spec §7.1/§10.2), compiled once and reused
/// per request. Build via [`PurposePatterns::from_config`] from the merged
/// config document, or mutate the bools for tests.
#[derive(Debug, Clone)]
pub struct PurposePatterns {
    pub title: Vec<regex::Regex>,
    pub auxiliary: Vec<regex::Regex>,
    pub compaction: Vec<String>,
    pub tool_failure: Vec<regex::Regex>,
    /// `duskrouter.broadToolFailurePatterns` (default OFF, §7.4/U2).
    pub broad_tool_failure: bool,
    /// `duskrouter.repickAfterCompaction` (default on, per-router override).
    pub repick_after_compaction: bool,
}

fn compile_all(patterns: &[String]) -> Vec<regex::Regex> {
    patterns
        .iter()
        .filter_map(|p| regex::Regex::new(p).ok())
        .collect()
}

fn pattern_strings(dr: Option<&Value>, key: &str, fallback: &[&str]) -> Vec<String> {
    match dr.and_then(|d| d.get(key)).and_then(Value::as_array) {
        Some(items) => items
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        None => fallback.iter().map(|s| s.to_string()).collect(),
    }
}

impl Default for PurposePatterns {
    fn default() -> Self {
        Self {
            title: compile_all(&DEFAULT_TITLE_PATTERNS.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
            auxiliary: Vec::new(),
            compaction: DEFAULT_COMPACTION_PATTERNS.iter().map(|s| s.to_string()).collect(),
            tool_failure: compile_all(&DEFAULT_TOOL_FAILURE_PATTERNS.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
            broad_tool_failure: false,
            repick_after_compaction: true,
        }
    }
}

impl PurposePatterns {
    /// Reads `duskrouter.*` pattern keys from a merged config document;
    /// absent keys keep the spec §10.1 defaults. `repickAfterCompaction`
    /// honors a per-router override at `duskrouter.routers.<key>`.
    pub fn from_config(merged: &Value, router_key: &str) -> Self {
        let dr = merged.get("duskrouter");
        let mut out = Self {
            title: compile_all(&pattern_strings(dr, "titlePatterns", &DEFAULT_TITLE_PATTERNS)),
            auxiliary: compile_all(&pattern_strings(dr, "auxiliaryPatterns", &[])),
            compaction: pattern_strings(dr, "compactionPatterns", &DEFAULT_COMPACTION_PATTERNS),
            tool_failure: compile_all(&pattern_strings(dr, "toolFailurePatterns", &DEFAULT_TOOL_FAILURE_PATTERNS)),
            broad_tool_failure: dr
                .and_then(|d| d.get("broadToolFailurePatterns"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            repick_after_compaction: true,
        };
        let router_override = dr
            .and_then(|d| d.get("routers"))
            .and_then(|r| r.get(router_key))
            .and_then(|r| r.get("repickAfterCompaction"))
            .and_then(Value::as_bool);
        out.repick_after_compaction = router_override
            .or_else(|| {
                dr.and_then(|d| d.get("repickAfterCompaction"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(true);
        out
    }
}

/// `duskrouter.imageTokenEstimate` from a merged config (default 2000, §7.8).
pub fn image_token_estimate(merged: &Value) -> u64 {
    merged
        .get("duskrouter")
        .and_then(|d| d.get("imageTokenEstimate"))
        .and_then(Value::as_u64)
        .filter(|v| *v <= 100_000)
        .unwrap_or(context_fit::DEFAULT_IMAGE_TOKEN_ESTIMATE)
}

// -- body text extraction (OpenAI chat primary; Anthropic/Responses shapes) --

fn part_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(part_text)
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(obj) => {
            let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
            match ty {
                "tool_result" => obj
                    .get("content")
                    .map(part_text)
                    .or_else(|| obj.get("text").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_default(),
                "tool_use" | "function_call" => String::new(),
                _ => obj
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| obj.get("content").map(part_text))
                    .unwrap_or_default(),
            }
        }
        _ => String::new(),
    }
}

fn body_messages(body: &Value) -> Vec<Value> {
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        return msgs.clone();
    }
    if let Some(input) = body.get("input").and_then(Value::as_array) {
        return input.clone();
    }
    Vec::new()
}

fn msg_role(m: &Value) -> String {
    m.as_object()
        .and_then(|o| o.get("role"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn msg_text(m: &Value) -> String {
    m.as_object()
        .and_then(|o| o.get("content"))
        .map(part_text)
        .unwrap_or_default()
}

fn system_texts(body: &Value, msgs: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(sys) = body.get("system") {
        let t = part_text(sys);
        if !t.is_empty() {
            out.push(t);
        }
    }
    for m in msgs {
        if msg_role(m) == "system" {
            let t = msg_text(m);
            if !t.is_empty() {
                out.push(t);
            }
        }
    }
    out
}

fn tools_absent(body: &Value) -> bool {
    let absent = |key: &str| match body.get(key) {
        None | Some(Value::Null) => true,
        Some(Value::Array(items)) => items.is_empty(),
        Some(_) => false,
    };
    absent("tools") && absent("functions")
}

fn last_user_text(msgs: &[Value]) -> String {
    msgs.iter()
        .rev()
        .find(|m| msg_role(m) == "user")
        .map(msg_text)
        .unwrap_or_default()
}

fn pattern_hit(patterns: &[regex::Regex], system_joined: &str, last_user: &str) -> bool {
    patterns.iter().any(|re| {
        if re.as_str().starts_with('^') {
            // Anchored patterns run against joined system text only (§10.2).
            re.is_match(system_joined)
        } else {
            re.is_match(&format!("{system_joined}\n{last_user}"))
        }
    })
}

/// SHA-256 (hex) of the `<conversation-checkpoint>` block, when present
/// (§7.1 row 3). The unseen-hash comparison drives `force_fresh`.
pub fn checkpoint_hash(body: &Value) -> Option<String> {
    let msgs = body_messages(body);
    let mut joined = system_texts(body, &msgs).join("\n");
    for m in &msgs {
        let t = msg_text(m);
        if !t.is_empty() {
            if !joined.is_empty() {
                joined.push('\n');
            }
            joined.push_str(&t);
        }
    }
    let start = joined.find("<conversation-checkpoint>")? + "<conversation-checkpoint>".len();
    let rest = &joined[start..];
    let inner = match rest.find("</conversation-checkpoint>") {
        Some(end) => &rest[..end],
        None => rest,
    };
    Some(crate::adapter::sha256_hex(inner.as_bytes()))
}

/// Last user text inside `<recent-context>` (the post-compaction ask,
/// §7.1 row 3): `<user>…</user>` content when tagged, else the last
/// non-empty text line with tags stripped.
pub fn extract_recent_context_ask(body: &Value) -> Option<String> {
    let msgs = body_messages(body);
    let mut joined = String::new();
    for m in &msgs {
        let t = msg_text(m);
        if !t.is_empty() {
            if !joined.is_empty() {
                joined.push('\n');
            }
            joined.push_str(&t);
        }
    }
    let start = joined.find("<recent-context>")? + "<recent-context>".len();
    let rest = &joined[start..];
    let block = match rest.find("</recent-context>") {
        Some(end) => &rest[..end],
        None => rest,
    };
    if let Some(ustart) = block.rfind("<user>") {
        let after = &block[ustart + "<user>".len()..];
        let text = match after.find("</user>") {
            Some(end) => &after[..end],
            None => after,
        }
        .trim()
        .to_string();
        if !text.is_empty() {
            return Some(text);
        }
    }
    let tag_re = regex::Regex::new(r"<[^>]+>").expect("static tag regex");
    let stripped = tag_re.replace_all(block, " ");
    stripped
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .last()
        .map(str::to_string)
}

fn is_tool_loop(msgs: &[Value]) -> bool {
    // B47: only the TRAILING exchange counts as in-flight tool work. The
    // old scan matched any tool result anywhere in history, so every
    // request after the first tool call in a long session classified
    // ToolLoop and a fresh user turn could never be judged. A trailing
    // user turn (even with a tool-call history behind it) is a new turn.
    fn trailing_is_tool(m: &Value) -> bool {
        if msg_role(m) == "tool" {
            return true;
        }
        if m.as_object()
            .and_then(|o| o.get("type"))
            .and_then(Value::as_str)
            == Some("function_call_output")
        {
            return true;
        }
        m.get("content")
            .and_then(Value::as_array)
            .map(|parts| {
                parts.iter().any(|p| {
                    matches!(
                        p.as_object()
                            .and_then(|o| o.get("type"))
                            .and_then(Value::as_str),
                        Some("tool_result" | "function_call_output")
                    )
                })
            })
            .unwrap_or(false)
    }
    // Walk back past trailing system-only messages: the first
    // non-system message decides. Tool result / function output there
    // means the model is being re-invoked mid-tool-loop; a real user
    // turn (or assistant text) there means a fresh turn boundary.
    for m in msgs.iter().rev() {
        if msg_role(m) == "system" {
            continue;
        }
        return trailing_is_tool(m);
    }
    false
}

/// Classifies one request body (spec §7.1) with the default patterns.
/// Priority: `Title > Compaction > PostCompaction > ToolLoop > Primary`.
/// Blank asks and unknown short system+user bodies (no `tools`) land in
/// the `Title` non-primary bucket: forward the pin, never JEV (§7.1
/// blank row / U1 conservative rule).
pub fn classify_purpose(body: &Value) -> Purpose {
    classify_purpose_with(body, &PurposePatterns::default())
}

/// [`classify_purpose`] with caller-supplied patterns (cached compile).
pub fn classify_purpose_with(body: &Value, patterns: &PurposePatterns) -> Purpose {
    let msgs = body_messages(body);
    let systems = system_texts(body, &msgs);
    let system_joined = systems.join("\n");
    let last_user = last_user_text(&msgs);
    let no_tools = tools_absent(body);
    let has_system_msg = msgs.iter().any(|m| msg_role(m) == "system");
    let effective_count = msgs.len()
        + usize::from(
            body.get("system").is_some_and(|s| !s.is_null()) && !has_system_msg,
        );

    if no_tools {
        // Row 1: title — built-in signatures always apply (§10.2).
        let builtin_system = effective_count <= 2
            && system_joined.contains("You name conversations");
        let user_joined: String = msgs
            .iter()
            .filter(|m| msg_role(m) == "user")
            .map(msg_text)
            .collect::<Vec<_>>()
            .join("\n");
        let builtin_wrap = user_joined.contains("<message>")
            && (user_joined.contains("Reply with only the title")
                || user_joined.contains("Reply with only title"));
        if builtin_system
            || builtin_wrap
            || pattern_hit(&patterns.title, &system_joined, &last_user)
            || pattern_hit(&patterns.auxiliary, &system_joined, &last_user)
        {
            return Purpose::Title;
        }
        // Row 2: compaction markers in system texts or the last message.
        let last_text = msgs.last().map(msg_text).unwrap_or_default();
        if patterns.compaction.iter().any(|marker| {
            !marker.is_empty()
                && (systems.iter().any(|s| s.contains(marker)) || last_text.contains(marker))
        }) {
            return Purpose::Compaction;
        }
    }

    // Row 3: post-compaction checkpoint present.
    if checkpoint_hash(body).is_some() {
        return Purpose::PostCompaction;
    }

    // Row 4: tool loop — new tool results, last non-system is `tool`.
    if is_tool_loop(&msgs) {
        return Purpose::ToolLoop;
    }

    // U1: unknown short system+user with no tools and no known marker is
    // treated non-primary (forward pin, no JEV) rather than a new ask.
    if no_tools
        && effective_count <= 2
        && !systems.is_empty()
        && !last_user.trim().is_empty()
        && system_joined.chars().count() + last_user.chars().count() <= 600
    {
        return Purpose::Title;
    }

    // Blank ask: pin else first fit, no JEV/write (§7.1 blank row).
    if !msgs.is_empty()
        && msgs.iter().any(|m| msg_role(m) == "user")
        && last_user.trim().is_empty()
    {
        return Purpose::Title;
    }

    Purpose::Primary
}

/// Conservative tool-failure test (§7.4): configured regexes with the
/// exit-code integer post-checked `!= 0`; `Error:`-style broad patterns
/// only when `broadToolFailurePatterns` is on (default off, U2).
/// Slice 2 (FR3-G5): coarse task type from tool names, priority
/// top-down first match wins: `edit` > `test` > `explore` > `explain`.
/// File-mutating tools are edit; bash/shell (test/build commands) are
/// test; read/search/read-only are explore; anything else (or no
/// tools) is explain.
pub fn coarse_task_type(tool_names: &[String]) -> &'static str {
    let has = |list: &[&str]| {
        tool_names.iter().any(|t| {
            let l = t.to_ascii_lowercase();
            list.iter().any(|n| l.contains(n))
        })
    };
    if has(&["edit", "apply_patch", "create", "write", "delete", "move", "rename", "patch"]) {
        return "edit";
    }
    if has(&["bash", "shell", "terminal", "exec", "command"]) {
        return "test";
    }
    if has(&["read", "grep", "find", "search", "glob", "list", "view"]) {
        return "explore";
    }
    "explain"
}

/// Slice 2 (§5.2): objective end-state clean derivation (end state,
/// not first try). Returns `(clean, basis)` where `clean` is
/// `Some(1)` clean, `Some(0)` not clean, `None` unable to tell.
/// - passing final test rerun -> clean (false-claim veto is judge/slice 4)
/// - failing final test rerun -> not clean regardless of prose
/// - fail-then-fixed (last outcome pass) -> clean; failed attempts
///   still counted in episode cost, not the verdict
/// - interrupted/errored end (status not ok) -> not clean
/// - model-bucket send failure with errored end -> not clean
/// - no objective signal at all (no test ran, no failure, serving
///   completed) -> `(None, "unknown")` (judge territory, slice 4)
/// Provider-bucket sends never count against the model (§5.2): they
/// add cost but are excluded from the clean-rate denominator, and an
/// all-provider-failure episode with no completion is `unknown`.
pub fn derive_clean(
    last_test_outcome: &str,
    tool_fail_count: i64,
    ended_ok: bool,
    model_send_failures: i64,
    provider_send_failures: i64,
) -> (Option<u8>, &'static str) {
    let _ = provider_send_failures; // provider-bucket never against model (§5.2)
    if last_test_outcome == "fail" {
        return (Some(0), "objective");
    }
    if !ended_ok {
        return (Some(0), "objective");
    }
    if last_test_outcome == "pass" {
        return (Some(1), "objective");
    }
    if model_send_failures > 0 {
        return (Some(0), "objective");
    }
    if tool_fail_count > 0 {
        // Non-test tool failure with ok end and no test evidence:
        // unresolved failure signal, objective.
        return (Some(0), "objective");
    }
    (None, "unknown")
}

/// Judged-outcome thresholds on the 0..=100 rollup judge score
/// (quality `combined_score * 100`), from judge-calibration-report.md:
/// combined >= 0.90 -> clean, <= 0.30 -> not clean, else unknown.
/// Held-out: pass 8/8, fail 11/12, a third undecided; small sample,
/// not certified. The production clean-valid-tool-call bypass in
/// `quality.rs` stays upstream of this (bare tool calls are not
/// penalized by a low judge term).
pub const JUDGED_CLEAN_MIN_SCORE: i64 = 90;
pub const JUDGED_NOT_CLEAN_MAX_SCORE: i64 = 30;

/// Judged fallback for an objectively-unknown episode: confident
/// scores resolve to clean/not-clean with basis `"judged"`, middle
/// scores stay unknown. Objective results never reach this (callers
/// only consult it when `derive_clean` returned `None`).
pub fn derive_clean_from_judge(judge_score: Option<i64>) -> (Option<u8>, &'static str) {
    match judge_score {
        Some(s) if s >= JUDGED_CLEAN_MIN_SCORE => (Some(1), "judged"),
        Some(s) if s <= JUDGED_NOT_CLEAN_MAX_SCORE => (Some(0), "judged"),
        _ => (None, "unknown"),
    }
}

/// B2 classifier over one deduped tool hit. Returns
/// `(is_test_command, outcome)` where outcome is `pass`/`fail`/`expected`.
/// Test detection: bash/shell-looking tools only. Pass = test command
/// exits 0 (not failed). Expected = TDD-red (failing test before any
/// fix attempt this turn: args contain `red`/`initial`/`before` or the
/// text names a new failing test with no prior edit) and grep/find
/// no-match diagnostics.
pub fn classify_tool_hit(tool: &str, args_json: &str, text: &str, failed: bool) -> (bool, &'static str) {
    let tool_l = tool.to_ascii_lowercase();
    let args_l = args_json.to_ascii_lowercase();
    let text_l = text.to_ascii_lowercase();
    let is_shell = matches!(
        tool_l.as_str(),
        "bash" | "shell" | "exec" | "run" | "command" | "terminal" | "powershell"
    ) || tool_l.ends_with("bash")
        || tool_l.ends_with("shell");
    let is_test_tool = tool_l.contains("test") || tool_l.contains("pytest");
    let cmd_has_test = is_shell
        && (args_l.contains("cargo test")
            || args_l.contains("cargo build")
            || args_l.contains("pytest")
            || args_l.contains("py.test")
            || args_l.contains("npm test")
            || args_l.contains("go test")
            || args_l.contains("make test")
            || args_l.contains("test")
            || args_l.contains("build"));
    let is_test = cmd_has_test || is_test_tool;
    if is_test {
        if !failed {
            return (true, "pass");
        }
        // TDD red: failing before any fix attempt this turn.
        if args_l.contains("red")
            || args_l.contains("initial")
            || args_l.contains("before")
            || text_l.contains("new test")
            || text_l.contains("failing test")
        {
            return (true, "expected");
        }
        return (true, "fail");
    }
    if failed {
        // grep/find no-match and exploratory probes are diagnostic.
        let no_match = (tool_l.contains("grep")
            || tool_l.contains("find")
            || tool_l.contains("search")
            || args_l.contains("grep")
            || args_l.contains("find"))
            && (text_l.contains("no match")
                || text_l.contains("not found")
                || text_l.contains("no results"));
        if no_match {
            return (false, "expected");
        }
        return (false, "fail");
    }
    (false, "pass")
}

/// Real error kind derivable from a failed tool result's text, else
/// `None`. Mirrors core `error_kind` derivation (timeout / not_found /
/// permission / nonzero exit); never invents a generic kind — bare
/// failures stay bare so graded repeats do not merge on "failed".
pub fn derive_error_kind(text: &str) -> Option<String> {
    let t = text.to_ascii_lowercase();
    if t.contains("timeout") || t.contains("timed out") {
        Some("timeout".to_string())
    } else if t.contains("not found") || t.contains("no such file") || t.contains("no such") {
        Some("not_found".to_string())
    } else if t.contains("permission") || t.contains("access denied") {
        Some("permission".to_string())
    } else {
        // Nonzero exit code in result text ("exit code: 1", "exit 2").
        let bytes = t.as_bytes();
        let mut i = 0;
        while i + 4 < bytes.len() {
            if t[i..].starts_with("exit") {
                let rest = &t[i + 4..];
                let num: String = rest.trim_start_matches([' ', ':', '=', '-', '_']).chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(n) = num.parse::<i64>() {
                    if n != 0 {
                        return Some("exit_nonzero".to_string());
                    }
                }
            }
            i += 1;
        }
        None
    }
}

fn tool_text_failed(text: &str, patterns: &PurposePatterns, explicit_error: bool) -> bool {
    if explicit_error {
        return true;
    }
    for re in &patterns.tool_failure {
        if let Some(caps) = re.captures(text) {
            match caps.get(1).and_then(|g| g.as_str().parse::<i64>().ok()) {
                Some(0) => continue, // exit code 0 is not a failure
                _ => return true,
            }
        }
    }
    if patterns.broad_tool_failure && (text.contains("Error:") || text.contains("error:")) {
        return true;
    }
    false
}

fn compact_json(args: &str) -> String {
    match serde_json::from_str::<Value>(args) {
        Ok(v) => v.to_string(),
        Err(_) => args.trim().to_string(),
    }
}

struct ToolHit {
    call_id: String,
    tool: String,
    args_json: String,
    signature: String,
    failed: bool,
    text: String,
    expected_failure: bool,
    error_kind: Option<String>,
}

fn extract_tool_results(
    msgs: &[Value],
    prior: Option<&SessionMeta>,
    patterns: &PurposePatterns,
) -> Vec<ToolHit> {
    // Assistant tool calls by id (OpenAI `tool_calls`, Anthropic `tool_use`).
    let mut calls: std::collections::HashMap<String, (String, String)> = Default::default();
    for m in msgs {
        if let Some(arr) = m.get("tool_calls").and_then(Value::as_array) {
            for c in arr {
                let id = c.get("id").and_then(Value::as_str).unwrap_or("");
                let name = c
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let args = c
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !id.is_empty() {
                    calls.insert(id.to_string(), (name.to_string(), args.to_string()));
                }
            }
        }
        if let Some(arr) = m.get("content").and_then(Value::as_array) {
            for p in arr {
                if p.as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    == Some("tool_use")
                {
                    let id = p.get("id").and_then(Value::as_str).unwrap_or("");
                    let name = p.get("name").and_then(Value::as_str).unwrap_or("");
                    let args = p
                        .get("input")
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "{}".to_string());
                    if !id.is_empty() {
                        calls.insert(id.to_string(), (name.to_string(), args));
                    }
                }
            }
        }
    }

    let seen: std::collections::HashSet<&str> = prior
        .map(|p| p.seen_tool_call_ids.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let redactor = Redactor::default();
    let mut out: Vec<ToolHit> = Vec::new();
    let mut emitted: std::collections::HashSet<String> = Default::default();

    let mut push = |call_id: &str, tool: &str, text: &str, explicit: bool, sig_field: Option<&str>| {
        if !call_id.is_empty() && (seen.contains(call_id) || !emitted.insert(call_id.to_string())) {
            return; // dedupe by tool_call_id (§7.4 ring lives in SessionMeta)
        }
        let (known_tool, known_args) = calls
            .get(call_id)
            .cloned()
            .unwrap_or((String::new(), "{}".to_string()));
        let tool = if tool.is_empty() { known_tool } else { tool.to_string() };
        let args_json = if known_args.is_empty() { "{}".to_string() } else { known_args };
        let signature = sig_field
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{}:{}", tool, compact_json(&args_json)));
        let _ = &redactor;
        let failed = tool_text_failed(text, patterns, explicit);
        // Single source: classify_tool_hit decides expected-ness.
        // Expected failures carry no error kind (core ignores them).
        let (_, outcome) = classify_tool_hit(&tool, &args_json, text, failed);
        let expected_failure = failed && outcome == "expected";
        let error_kind = if failed && !expected_failure {
            derive_error_kind(text)
        } else {
            None
        };
        out.push(ToolHit {
            call_id: call_id.to_string(),
            tool,
            args_json,
            signature,
            failed,
            text: text.to_string(),
            expected_failure,
            error_kind,
        });
    };

    for m in msgs {
        let role = msg_role(m);
        let obj = m.as_object();
        let sig_field = obj.and_then(|o| {
            ["callSignature", "signature", "callKey", "argsKey"]
                .iter()
                .find_map(|k| o.get(*k).and_then(Value::as_str))
        });
        if role == "tool" {
            let call_id = obj
                .and_then(|o| {
                    o.get("tool_call_id")
                        .or_else(|| o.get("call_id"))
                        .or_else(|| o.get("id"))
                })
                .and_then(Value::as_str)
                .unwrap_or("");
            let name = obj.and_then(|o| o.get("name")).and_then(Value::as_str).unwrap_or("");
            push(call_id, name, &msg_text(m), false, sig_field);
            continue;
        }
        if m.as_object()
            .and_then(|o| o.get("type"))
            .and_then(Value::as_str)
            == Some("function_call_output")
        {
            let call_id = obj
                .and_then(|o| o.get("call_id").or_else(|| o.get("id")))
                .and_then(Value::as_str)
                .unwrap_or("");
            push(call_id, "", &msg_text(m), false, sig_field);
            continue;
        }
        if let Some(parts) = m.get("content").and_then(Value::as_array) {
            for p in parts {
                if p.as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    == Some("tool_result")
                {
                    let call_id = p
                        .as_object()
                        .and_then(|o| o.get("tool_use_id").or_else(|| o.get("id")))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let explicit = p
                        .as_object()
                        .and_then(|o| o.get("is_error"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let text = part_text(p);
                    push(call_id, "", &text, explicit, sig_field);
                }
            }
        }
    }
    out
}

/// Builds the full [`RequestAnalysis`] for one body (§7.3): purpose,
/// JEV tier context (per-message `sanitize_text` inside
/// `jev::conversation_parts`; post-compaction priors are non-checkpoint
/// only with the ask from `<recent-context>`), prefix-hit token estimate
/// (§7.8), `force_fresh` (§7.4), and new tool-result signatures with
/// redacted failure evidence (<=500 chars each, <=2000 total, §7.4).
pub fn analyze_request(
    body: &Value,
    prior: Option<&SessionMeta>,
    patterns: &PurposePatterns,
    image_token_estimate: u64,
) -> RequestAnalysis {
    let purpose = classify_purpose_with(body, patterns);
    let msgs = body_messages(body);
    let hash = checkpoint_hash(body);

    let tier_ctx = if purpose == Purpose::PostCompaction {
        let filtered: Vec<Value> = msgs
            .iter()
            .filter(|m| !msg_text(m).contains("<conversation-checkpoint>"))
            .cloned()
            .collect();
        let mut ctx = conversation_parts(&filtered);
        if let Some(ask) = extract_recent_context_ask(body) {
            // Priors = every non-checkpoint user turn (sanitized inside
            // conversation_parts inputs); the recent-context ask wins.
            let joined = if ctx.prior.is_empty() {
                std::mem::take(&mut ctx.ask)
            } else {
                let prior = format!("{}\n\n{}", ctx.prior, ctx.ask);
                ctx.prior_chars = prior.chars().count();
                std::mem::take(&mut ctx.ask);
                prior
            };
            ctx.prior = joined.chars().take(8000).collect();
            ctx.prior_chars = ctx.prior.chars().count();
            ctx.ask = crate::redact::sanitize_text(&ask);
        }
        ctx
    } else {
        conversation_parts(&msgs)
    };

    let force_fresh = match purpose {
        Purpose::PostCompaction => {
            patterns.repick_after_compaction
                && match prior {
                    None => true, // unseen (no stored state)
                    Some(meta) => {
                        meta.needs_repick
                            || meta.last_checkpoint_hash.as_deref() != hash.as_deref()
                    }
                }
        }
        Purpose::Primary => prior.map(|m| m.needs_repick).unwrap_or(false),
        _ => false,
    };

    // B47 boundary evidence: at a Primary turn boundary the tool results
    // of the just-completed turn (before the trailing user message) are
    // the struggle evidence for the combined judge call. `extract_tool_
    // results` only surfaces *new* (unseened) results, which is empty on
    // a boundary request, so scan the completed turn explicitly here.
    // The dedupe ring is untouched (settlement notes ids as before).
    let boundary_evidence = if purpose == Purpose::Primary {
        let last_user_idx = msgs
            .iter()
            .rposition(|m| msg_role(m) == "user" && !msg_text(m).trim().is_empty());
        let completed: Vec<Value> = match last_user_idx {
            Some(i) => msgs[..i].to_vec(),
            None => Vec::new(),
        };
        let hits = extract_tool_results(&completed, None, patterns);
        let redactor = Redactor::default();
        let mut ev = String::new();
        for hit in &hits {
            // Step-up review I2: expected (TDD-red) failures never
            // enter boundary evidence — the counts beside this
            // already exclude them; evidence must too, or the JEV
            // boundary bump fires on red tests.
            if hit.failed && !hit.expected_failure {
                let snippet: String = redactor
                    .scrub(&hit.text)
                    .chars()
                    .take(500)
                    .collect();
                if !ev.is_empty() {
                    ev.push('\n');
                }
                ev.push_str(&snippet);
            }
        }
        if ev.chars().count() > 2000 {
            ev = ev.chars().take(2000).collect();
        }
        ev
    } else {
        String::new()
    };

    let hits = extract_tool_results(&msgs, prior, patterns);
    let redactor = Redactor::default();
    let mut evidence = String::new();
    let mut new_tool_results: Vec<ToolResultSig> = Vec::new();
    for hit in &hits {
        // Expected failures excluded from evidence (step-up I2):
        // they still count in the expected accumulator below.
        if hit.failed && !hit.expected_failure {
            let snippet: String = redactor
                .scrub(&hit.text)
                .chars()
                .take(500)
                .collect();
            if !evidence.is_empty() {
                evidence.push('\n');
            }
            evidence.push_str(&snippet);
        }
        new_tool_results.push(ToolResultSig {
            call_id: hit.call_id.clone(),
            tool: hit.tool.clone(),
            args_json: hit.args_json.clone(),
            signature: hit.signature.clone(),
            failed: hit.failed,
            expected_failure: hit.expected_failure,
            error_kind: hit.error_kind.clone(),
        });
    }
    // B2: pending-turn accumulators seed from the prior turn's state and
    // fold this request's deduped hits through the classifier. Early
    // TDD-red failures stay `expected` until the first successful fix.
    let mut tool_fail_count: i64 = prior.map(|m| m.pending_tool_fail_count).unwrap_or(0);
    let mut tool_fail_expected_count: i64 =
        prior.map(|m| m.pending_tool_fail_expected_count).unwrap_or(0);
    let mut last_test_outcome: String = prior
        .map(|m| m.pending_last_test_outcome.clone())
        .unwrap_or_default();
    if last_test_outcome.is_empty() {
        last_test_outcome = "none".to_string();
    }
    let mut fix_seen = tool_fail_expected_count > 0;
    for hit in &hits {
        let (is_test, outcome) = classify_tool_hit(&hit.tool, &hit.args_json, &hit.text, hit.failed);
        match outcome {
            "pass" if is_test => {
                last_test_outcome = "pass".to_string();
                fix_seen = true;
            }
            "expected" => {
                tool_fail_expected_count += 1;
                if is_test {
                    if !fix_seen {
                        last_test_outcome = "fail".to_string();
                    }
                }
            }
            "fail" => {
                if is_test {
                    last_test_outcome = "fail".to_string();
                    tool_fail_count += 1;
                } else {
                    tool_fail_count += 1;
                }
            }
            _ => {}
        }
    }
    if evidence.chars().count() > 2000 {
        evidence = evidence.chars().take(2000).collect();
    }
    // Boundary: prefer completed-turn failure evidence for the struggle
    // question (new-result evidence is empty there by construction).
    if evidence.is_empty() && !boundary_evidence.is_empty() {
        evidence = boundary_evidence;
    }

    // I2: ask-image weight = images in the ask (latest user) message
    // only, at the per-image estimate — never the whole body.
    let last_user = msgs.iter().rev().find(|m| msg_role(m) == "user");
    let ask_image_tokens = last_user
        .map(|m| {
            context_fit::count_images(&json!({ "messages": [m] }))
                .saturating_mul(image_token_estimate)
        })
        .unwrap_or(0);
    let prior_snapshot = prior.map(SessionMeta::snapshot);
    RequestAnalysis {
        purpose,
        tier_ctx,
        evidence,
        estimated_input_tokens: context_fit::estimate_input_tokens_with(
            body,
            prior_snapshot.as_ref(),
            image_token_estimate,
        ),
        tools: body
            .get("tools")
            .or_else(|| body.get("functions"))
            .cloned(),
        stream: body.get("stream").and_then(Value::as_bool).unwrap_or(false),
        max_tokens: context_fit::requested_output_tokens(body),
        checkpoint_hash: hash,
        new_tool_results,
        force_fresh,
        tool_fail_count: tool_fail_count.max(0) as u64,
        tool_fail_expected_count: tool_fail_expected_count.max(0) as u64,
        last_test_outcome,
        task_type: {
            let mut names: Vec<String> = hits.iter().map(|h| h.tool.clone()).collect();
            if names.iter().all(|n| n.is_empty()) {
                names = body
                    .get("tools")
                    .or_else(|| body.get("functions"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|t| {
                                t.pointer("/function/name")
                                    .and_then(Value::as_str)
                                    .or_else(|| t.get("name").and_then(Value::as_str))
                                    .map(str::to_string)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
            }
            coarse_task_type(&names).to_string()
        },
        ask_image_tokens,
    }
}

/// B47 (judge cost control): a prompt-event verdict counts as a completed
/// judgment only when it came from the server (Server/Coalesced) with a
/// tier. Heuristic/Disabled verdicts (judge failed, timed out, or never
/// called) are NOT recorded, so the same input may be judged again next
/// request and the session keeps its current model meanwhile.
pub fn judge_succeeded(verdict: &crate::jev::TierVerdict) -> bool {
    matches!(
        verdict.source,
        crate::jev::JevSource::Server | crate::jev::JevSource::Coalesced
    ) && verdict.tier.is_some()
}

/// B47: canonical hash of the sanitized ask (`tier_ctx.ask`, already
/// through `sanitize_text` inside `jev::conversation_parts`). OpenCode
/// synthetic user-role reminders (system-reminder blocks) sanitize away,
/// so harness noise alone never changes the hash.
pub fn ask_hash(ana: &RequestAnalysis) -> String {
    crate::adapter::sha256_hex(ana.tier_ctx.ask.as_bytes())
}

/// B47 confidence screen: true when the algorithmic tier for this ask is
/// certain enough to trust without a (paid) judge call. Screen cost is
/// zero POSTs; the core heuristic still runs inside the brain step.
/// Patterns (checked in order):
/// 1. Explicit escalate-reasoning keyword (core `keyword_override`) — REASONING certain.
/// 2. Short what-is/who-is/when-did question (core `heuristic_tier_idx`
///    Simple bucket) with no code word, above the ambiguous token band.
/// 3. Very long ask (> 8,000 estimated tokens): scale alone is certain
///    (heavy context is never a Simple ask).
///
/// Everything else is genuinely ambiguous and goes to the judge. Post-
/// compaction repicks keep their §7.4 force-fresh judging (`needs_jev`
/// already gates there); Title/Compaction/ToolLoop never reach here.
fn heuristic_confident(ana: &RequestAnalysis) -> bool {
    let ask = ana.tier_ctx.ask.to_ascii_lowercase();
    let tokens: Vec<&str> = ask
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|t| !t.is_empty())
        .collect();
    let has = |w: &str| tokens.iter().any(|t| *t == w);
    if ask.contains("escalate to reasoning")
        || ask.contains("escalate reasoning")
        || has("escalate_reasoning")
    {
        return true;
    }
    let code_word = [
        "implement", "refactor", "debug", "fix", "bug", "test", "function", "class",
        "endpoint", "migration", "compile", "typecheck",
    ]
    .iter()
    .any(|w| has(w));
    let reasoning_word = [
        "prove", "theorem", "derive", "invariant", "complexity", "algorithm", "proof",
        "optimise", "optimize", "consensus",
    ]
    .iter()
    .any(|w| has(w));
    let what_is = (has("what") && has("is")) || (has("who") && has("is")) || (has("when") && has("did"));
    if what_is && !code_word && !reasoning_word {
        return true;
    }
    // I2 (spec section 38): the 8k screen applies to the ASK alone
    // (chars/4 plus ask images), never the whole-body/session
    // estimate — a long session's short new ask must still reach the
    // judge. `heuristic_confident` sees only the analysis, so ask
    // image weight rides on `ask_image_tokens` (set in
    // `analyze_request`); direct literal constructions default 0.
    if ana.tier_ctx.ask.chars().count().div_ceil(4) as u64 + ana.ask_image_tokens > 8_000 {
        return true;
    }
    false
}

/// B47 turn-boundary judge gate. The judge (paid external call) runs ONLY
/// when ALL of the following hold:
/// - the latest non-system message is a real user turn boundary (role
///   `user` with text; tool results and OpenAI Responses null-text
///   `input` items are never a boundary), and
/// - the body is Primary, or PostCompaction with `force_fresh` (keeps its
///   current fresh-repick judging), and
/// - the sanitized ask hash differs from the last judged hash for this
///   session (in-memory `SessionMeta::last_judged_ask_hash`; a failed
///   judge never records it, so the same input may be judged again), and
/// - the heuristic screen does not already know the tier confidently.
///
/// Otherwise ZERO judge calls and the session keeps its current model
/// (the adapter's unjudged pin path; a None verdict never heuristic-
/// re-picks). ToolLoop/Title/Compaction purposes never judge here.
/// `body` is required because the boundary check reads the raw trailing
/// message (Responses `input` items carry no role/text to classify).
/// C2 exemption predicate: explicit escalate-reasoning wording, or
/// a >8,000-token ask (the two heuristic-screen shortcuts that
/// silently held a warm pin). Ordinary short asks are false.
fn escalated_or_huge(ana: &RequestAnalysis) -> bool {
    let ask = ana.tier_ctx.ask.to_ascii_lowercase();
    if ask.contains("escalate reasoning")
        || ask.contains("escalate_reasoning")
        || ask.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|t| t == "escalate_reasoning")
    {
        return true;
    }
    ana.tier_ctx.ask.chars().count().div_ceil(4) as u64 + ana.ask_image_tokens > 8_000
}

/// C2: pin-aware judge gate. Same boundary rules as
/// [`needs_judge_at_boundary`], but an escalated (>8k-token, or
/// explicit escalate-reasoning) ask on a warm pin below REASONING
/// reaches the judge so it can move tiers — the heuristic screen
/// must not masquerade as confidence that a warm SIMPLE pin holds.
/// Cold sessions (no pin) and REASONING pins keep the screen's skip;
/// ordinary short asks on a warm pin still hold.
pub fn needs_judge_with_pin(
    body: &Value,
    ana: &RequestAnalysis,
    prior: Option<&SessionMeta>,
    pin_tier: Option<&str>,
) -> bool {
    if needs_judge_at_boundary(body, ana, prior) {
        return true;
    }
    // Screen skipped the judge. Exempt only when a pin exists below
    // the ceiling AND the ask is escalated/huge: re-run the boundary
    // rules without the screen so it can still judge (hash/purpose
    // gates inside still apply).
    let Some(pin) = pin_tier else { return false };
    if pin.trim().eq_ignore_ascii_case("REASONING") || pin.trim().eq_ignore_ascii_case("Maximum") {
        return false;
    }
    if !escalated_or_huge(ana) {
        return false;
    }
    needs_judge_ignoring_screen(body, ana, prior)
}

fn needs_judge_ignoring_screen(
    body: &Value,
    ana: &RequestAnalysis,
    prior: Option<&SessionMeta>,
) -> bool {
    let msgs = body_messages(body);
    let Some(last) = msgs.iter().rev().find(|m| msg_role(m) != "system") else {
        return false;
    };
    if msg_role(last) != "user" || msg_text(last).trim().is_empty() {
        return false;
    }
    let eligible = matches!(ana.purpose, Purpose::Primary)
        || (ana.purpose == Purpose::PostCompaction && ana.force_fresh);
    if !eligible {
        return false;
    }
    let hash = ask_hash(ana);
    !prior
        .and_then(|m| m.last_judged_ask_hash.as_deref())
        .is_some_and(|h| h == hash)
}

/// C1: order the failover walk by the judged tier. When a judge
/// verdict succeeded, the head (brain pick) leads, then that tier's
/// ladder in config order, then every other tier's members in their
/// existing flattened order. Unjudged walks (no tier) are returned
/// unchanged. Candidates not in any ladder keep relative order last.
/// Modality-aware walk order for a router request: stay in the
/// chosen tier if a capable model is there, else move up tiers in
/// order (never down to a lower tier that was judged too small a
/// task — capability beats tier preference upward only). Within a
/// tier, known-capable models lead, unknown follow, known-incapable
/// are skipped. `chosen` (judged/pinned tier name) anchors the
/// search; when none is known, tiers are walked SIMPLE→REASONING.
pub fn order_candidates_for_modalities(
    candidates: Vec<Candidate>,
    cfg: &RouterCfg,
    chosen_tier: Option<&str>,
    req: &crate::context_fit::ModalityReq,
) -> Vec<Candidate> {
    if req.is_text_only() {
        return candidates;
    }
    let start = chosen_tier
        .and_then(|t| canonical_tier_name(Some(t)))
        .and_then(|n| autorouter_core_impl::config::tier_index(&n))
        .unwrap_or(0);
    let rank = |c: &Candidate| crate::context_fit::candidate_modality_rank(
        &crate::context_fit::Candidate {
            context_window: c.context_window,
            max_output_tokens: c.max_output_tokens,
            supports_vision: c.supports_vision,
            supports_document: c.supports_document,
            supports_audio: c.supports_audio,
            supports_video: c.supports_video,
        },
        req,
    );
    let in_tier = |c: &Candidate, idx: usize| -> bool {
        cfg.tiers
            .get(idx)
            .is_some_and(|ladder| ladder.iter().any(|m| refs_match(m, &c.r)))
    };
    // Item 5: known-capable first across ALL tiers (chosen, higher,
    // lower), then unknown in the same tier order. The old
    // upward-only tier-of buried a known-capable lower tier behind
    // unknowns, and the attempt limit stopped before reaching it.
    let tier_rank = |idx: usize| -> usize {
        if idx == start {
            0
        } else if idx > start {
            idx - start
        } else {
            // Below chosen: after every higher tier, nearest first.
            (cfg.tiers.len() - start) + (start - idx)
        }
    };
    let tier_of = |c: &Candidate| -> usize {
        (0..cfg.tiers.len())
            .find(|&i| in_tier(c, i))
            .unwrap_or(cfg.tiers.len())
    };
    let mut kept: Vec<Candidate> = candidates
        .into_iter()
        .filter(|c| rank(c) < 2)
        .collect();
    kept.sort_by_key(|c| (rank(c), tier_rank(tier_of(c))));
    kept
}

/// Guardrail-escalation order (2026-12-26): when a provider is
/// guardrail-benched (its safeguard refused the task), candidates
/// from other providers come first — same tier before higher tiers —
/// and the benched provider's candidates sort last (never dropped:
/// if nothing else can serve, the clear-error path still names
/// them). Stable within each group (original walk order preserved);
/// empty `benched` leaves the order unchanged. A pinned
/// conversation whose provider is benched therefore moves to
/// another provider at the same tier when one is available.
pub fn prefer_other_provider_same_tier(
    candidates: Vec<Candidate>,
    cfg: &RouterCfg,
    benched: &[String],
) -> Vec<Candidate> {
    if benched.is_empty() {
        return candidates;
    }
    fn tier_idx(cfg: &RouterCfg, r: &ModelRef) -> usize {
        cfg.tiers
            .iter()
            .position(|ladder| ladder.iter().any(|m| refs_match(m, r)))
            .unwrap_or(usize::MAX)
    }
    let mut keyed: Vec<(usize, Candidate)> = candidates
        .into_iter()
        .map(|c| {
            let benched_group = usize::from(benched.contains(&c.r.provider));
            let tier = tier_idx(cfg, &c.r);
            // MAX-tier (in no ladder) sorts after every real tier but
            // is still grouped by provider bench.
            let key = benched_group * 1000 + tier.min(999);
            (key, c)
        })
        .collect();
    // Stable sort: original relative order stands within each group.
    keyed.sort_by_key(|(key, _)| *key);
    keyed.into_iter().map(|(_, c)| c).collect()
}

pub fn reorder_for_judged_tier(
    candidates: Vec<Candidate>,
    cfg: &RouterCfg,
    tier: Option<&str>,
    head: Option<ModelRef>,
) -> Vec<Candidate> {
    let Some(tier_name) = tier.and_then(|t| canonical_tier_name(Some(t))) else {
        return move_head_to_front(candidates, head);
    };
    let Some(idx) = autorouter_core_impl::config::tier_index(&tier_name) else {
        return move_head_to_front(candidates, head);
    };
    let Some(ladder) = cfg.tiers.get(idx) else {
        return move_head_to_front(candidates, head);
    };
    let mut out: Vec<Candidate> = Vec::with_capacity(candidates.len());
    let mut used: Vec<bool> = vec![false; candidates.len()];
    // Head first, then the judged ladder in order.
    let mut push_matching = |want: &ModelRef, out: &mut Vec<Candidate>, used: &mut Vec<bool>| {
        for (i, c) in candidates.iter().enumerate() {
            if !used[i] && refs_match(&c.r, want) {
                used[i] = true;
                out.push(c.clone());
            }
        }
    };
    if let Some(h) = &head {
        push_matching(h, &mut out, &mut used);
    }
    for m in ladder.iter() {
        push_matching(m, &mut out, &mut used);
    }
    for (i, c) in candidates.into_iter().enumerate() {
        if !used[i] {
            out.push(c);
        }
    }
    out
}

/// Dynamic Weighting unchecked-provider guard for the failover
/// walk: every candidate whose model also appears on an unchecked
/// provider with a spent plan is dropped (except the unchecked
/// rows themselves, kept as the limit-error/last-resort serve —
/// the direct walk turns that head into a clear limit error).
/// Different models keep their order. `exhausted` is the set of
/// providers whose fresh meter is spent (server supplies it).
/// The brain may already have reordered the walk (its weighted
/// pick can put the buy-elsewhere copy first), so the guard keys
/// on the whole list, not just the head.
/// I7 failover-walk tail: stable-partition non-head candidates so
/// last-resort providers serve after primaries (original order
/// preserved within each partition; never dropped — a sole
/// last-resort candidate still serves). The head (core pick,
/// judged-tier head, or warm pin) and the warm-pin candidate are
/// never demoted: warm prompt-cache affinity outranks the flag.
pub fn last_resort_tail(
    candidates: Vec<Candidate>,
    last_resort: &[String],
    warm_pin: Option<&ModelRef>,
) -> Vec<Candidate> {
    if last_resort.is_empty() || candidates.len() < 2 {
        return candidates;
    }
    let is_pin = |c: &Candidate| warm_pin.is_some_and(|p| refs_match(&c.r, p));
    let mut head: Option<Candidate> = None;
    let mut rest: Vec<Candidate> = Vec::with_capacity(candidates.len());
    for c in candidates {
        if head.is_none() {
            head = Some(c);
        } else {
            rest.push(c);
        }
    }
    let Some(head) = head else { return rest };
    // Warm pin anywhere in the tail keeps the front of the walk.
    if let Some(pos) = rest.iter().position(|c| is_pin(c)) {
        let pinned = rest.remove(pos);
        let mut out = vec![pinned];
        out.push(head);
        out.extend(rest);
        return out;
    }
    let mut primaries: Vec<Candidate> = Vec::new();
    let mut last: Vec<Candidate> = Vec::new();
    for c in rest {
        if last_resort.contains(&c.r.provider) {
            last.push(c);
        } else {
            primaries.push(c);
        }
    }
    let mut out = vec![head];
    out.extend(primaries);
    out.extend(last);
    out
}

pub fn own_plan_guard(
    candidates: Vec<Candidate>,
    unchecked: &[String],
    exhausted: &std::collections::HashSet<String>,
) -> Vec<Candidate> {
    if unchecked.is_empty() || exhausted.is_empty() {
        return candidates;
    }
    let spent_unchecked: Vec<String> = candidates
        .iter()
        .filter(|c| unchecked.contains(&c.r.provider) && exhausted.contains(&c.r.provider))
        .map(|c| c.r.model.clone())
        .collect();
    if spent_unchecked.is_empty() {
        return candidates;
    }
    candidates
        .into_iter()
        .filter(|c| {
            !spent_unchecked.contains(&c.r.model) || unchecked.contains(&c.r.provider)
        })
        .collect()
}

fn move_head_to_front(mut candidates: Vec<Candidate>, head: Option<ModelRef>) -> Vec<Candidate> {
    if let Some(h) = head {
        if let Some(pos) = candidates.iter().position(|c| refs_match(&c.r, &h)) {
            let pick = candidates.remove(pos);
            candidates.insert(0, pick);
        }
    }
    candidates
}

pub fn needs_judge_at_boundary(
    body: &Value,
    ana: &RequestAnalysis,
    prior: Option<&SessionMeta>,
) -> bool {
    let msgs = body_messages(body);
    let Some(last) = msgs.iter().rev().find(|m| msg_role(m) != "system") else {
        return false;
    };
    if msg_role(last) != "user" || msg_text(last).trim().is_empty() {
        return false;
    }
    let eligible = matches!(ana.purpose, Purpose::Primary)
        || (ana.purpose == Purpose::PostCompaction && ana.force_fresh);
    if !eligible {
        return false;
    }
    // Not-clean predecessor: never silently hold the same tier.
    // Bypass both the identical-ask hash gate and the confident
    // screen so this boundary re-judges (item 2).
    if prior.is_some_and(|m| m.previous_turn_clean() == Some(false)) {
        return true;
    }
    let hash = ask_hash(ana);
    if prior
        .and_then(|m| m.last_judged_ask_hash.as_deref())
        .is_some_and(|h| h == hash)
    {
        return false;
    }
    !heuristic_confident(ana)
}

/// Not-clean floor: previous turn closed not-clean (objective
/// inputs only, expected TDD-red failures excluded upstream) ->
/// next boundary verdict one tier above `base`, capped at
/// REASONING. No Jev call needed; algorithms decide, Jev supports.
/// Clean/unknown predecessor floors nothing, so a new unrelated
/// ask after a clean turn never inherits it.
fn floored_tier(base: crate::jev::Tier, prior: Option<&SessionMeta>) -> crate::jev::Tier {
    use crate::jev::Tier;
    if !matches!(prior.and_then(|m| m.previous_turn_clean()), Some(false)) {
        return base;
    }
    match base {
        Tier::Simple => Tier::Medium,
        Tier::Medium => Tier::Complex,
        Tier::Complex | Tier::Reasoning => Tier::Reasoning,
    }
}

/// B47 pin-keep verdict for a boundary-gated ask that skipped the judge.
/// Returns Some(..) only for Primary/PostCompaction bodies whose
/// non-system tail is a user turn: the pinned tier (from `pin_tier`)
/// carried as a Heuristic verdict with a tier, so settlement records
/// the pin tier honestly without any judge call and without triggering
/// a heuristic re-pick. Engine-skipped asks (judge disabled/failed,
/// no pin) returnNone and keep today's core-heuristic step. This is
/// the ONLY new proxy hook besides the struggle bump/note: the engine
/// sets `verdict = pinned_verdict(..).unwrap_or(verdict)` right after
/// the `needs_jev` block, before `adapter.step`.
pub fn pinned_verdict(
    body: &Value,
    ana: &RequestAnalysis,
    pin_tier: Option<&str>,
    prior: Option<&SessionMeta>,
) -> Option<crate::jev::TierVerdict> {
    use crate::jev::{JevSource, Tier, TierVerdict};
    if !matches!(ana.purpose, Purpose::Primary | Purpose::PostCompaction) {
        return None;
    }
    let msgs = body_messages(body);
    let last = msgs.iter().rev().find(|m| msg_role(m) != "system")?;
    if msg_role(last) != "user" || msg_text(last).trim().is_empty() {
        return None;
    }
    // M1: route through canonical_tier_name so the displayed
    // "Maximum" label resolves to REASONING instead of being rejected.
    let held = pin_tier
        .and_then(|p| canonical_tier_name(Some(p)))
        .and_then(|c| Tier::from_label(&c))
        .or_else(|| pin_tier.and_then(Tier::from_label))?;
    // Item 1 floor: not-clean predecessor raises the held pin one
    // tier (capped) with no Jev call; clean predecessor holds it.
    let tier = floored_tier(held, prior);
    Some(TierVerdict {
        tier: Some(tier),
        choice: Some(tier.as_str().to_string()),
        probs: None,
        noul: 0.0,
        from_server: false,
        source: JevSource::Heuristic,
        latency_ms: 0,
        error: None,
    })
}

/// B47 end-of-turn struggle: when the judgment's struggle score reaches
/// the 0.5 gate AND the body carries failed-tool evidence from the just-
/// completed turn, bump the tier one level (capped at Reasoning/Maximum)
/// and return the corrective nudge note for the outgoing system prompt
/// (unless `duskrouter.struggleNudge` is false, default true). Heuristic
/// verdicts and tiers already are never bumped; the note is issued once
/// per judged boundary and cleared by the caller consuming it.
pub fn apply_struggle_bump(
    verdict: &mut crate::jev::TierVerdict,
    ana: &RequestAnalysis,
    merged: &Value,
    prior: Option<&SessionMeta>,
) -> Option<String> {
    use crate::jev::Tier;
    if !matches!(
        verdict.source,
        crate::jev::JevSource::Server | crate::jev::JevSource::Coalesced
    ) {
        return None;
    }
    if verdict.tier.is_none() {
        return None;
    }
    // Item 1 floor (objective): previous turn closed not-clean ->
    // this judged verdict floors one tier up, Jev score irrelevant.
    // Item 3 support (Jev): noul at the ONE configured threshold
    // (calibrated 0.35 default via core parse; old hardcoded 0.5
    // gone) WITH failed-tool evidence. Either fires one bump.
    let not_clean = prior.is_some_and(|m| m.previous_turn_clean() == Some(false));
    let evidence_present = !ana.evidence.trim().is_empty();
    let threshold = parse_auto_config(merged)
        .default_router
        .struggle_threshold
        .max(0.0);
    let jev_struggle = evidence_present
        && verdict.noul.is_finite()
        && verdict.noul >= threshold;
    if !not_clean && !jev_struggle {
        return None;
    }
    let bumped = match verdict.tier {
        Some(Tier::Simple) => Tier::Medium,
        Some(Tier::Medium) => Tier::Complex,
        Some(Tier::Complex) => Tier::Reasoning,
        Some(Tier::Reasoning) => Tier::Reasoning,
        None => return None,
    };
    verdict.tier = Some(bumped);
    verdict.choice = Some(bumped.as_str().to_string());
    // Carry the bump in the probabilities too, as a one-hot at the
    // bumped tier: a bare choice bump loses under Cumulative/Argmax
    // rules (they read probs, not choice) and under the Choice-rule
    // COMPLEX floor (low P(COMPLEX)). The one-hot holds under every
    // rule. Source stays Server (the judge did answer); only the tier
    // mass is the struggle override.
    if verdict.probs.is_some() {
        let mut one_hot = [0.0f64; 4];
        one_hot[match bumped {
            Tier::Simple => 0,
            Tier::Medium => 1,
            Tier::Complex => 2,
            Tier::Reasoning => 3,
        }] = 1.0;
        verdict.probs = Some(one_hot);
    }
    let nudge_on = merged
        .get("duskrouter")
        .and_then(|d| d.get("struggleNudge"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !nudge_on {
        return None;
    }
    let short: String = ana
        .evidence
        .chars()
        .take(200)
        .collect::<String>()
        .trim()
        .to_string();
    Some(format!(
        "DuskRouter: the previous attempt was struggling (tool failures: {short}). Try a different approach."
    ))
}

/// B47: append the struggle nudge to the outgoing request's system text.
/// Anthropic top-level `system` (string or blocks) wins; else the first
/// `system` message; else a system message is appended at the head of
/// `messages`/`input`. User/tool content is never touched.
pub fn append_system_note(body: &mut Value, note: &str) {
    if let Some(sys) = body.get_mut("system") {
        match sys {
            Value::String(s) => {
                if !s.is_empty() {
                    s.push('\n');
                }
                s.push_str(note);
            }
            Value::Array(_) => {
                sys.as_array_mut().unwrap().push(json!({"type": "text", "text": note}));
            }
            other => {
                *other = Value::String(note.to_string());
            }
        }
        return;
    }
    let key = if body.get("messages").is_some() {
        "messages"
    } else if body.get("input").is_some() {
        "input"
    } else {
        "messages"
    };
    let obj = match body.as_object_mut() {
        Some(o) => o,
        None => return,
    };
    let arr = obj
        .entry(key.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !arr.is_array() {
        *arr = Value::Array(Vec::new());
    }
    let items = arr.as_array_mut().unwrap();
    if let Some(sys_msg) = items
        .iter_mut()
        .find(|m| msg_role(m) == "system")
    {
        if let Some(content) = sys_msg.get_mut("content") {
            match content {
                Value::String(s) => {
                    if !s.is_empty() {
                        s.push('\n');
                    }
                    s.push_str(note);
                }
                Value::Array(parts) => {
                    parts.push(json!({"type": "text", "text": note}));
                }
                other => {
                    other.clone_from(&Value::String(note.to_string()));
                }
            }
            return;
        }
        if let Some(obj) = sys_msg.as_object_mut() {
            obj.insert("content".to_string(), Value::String(note.to_string()));
            return;
        }
    }
    items.push(json!({"role": "system", "content": note}));
}

/// Applies `ana.force_fresh` to brain state before the prompt step:
/// clears `last_ref/switched_at/last_used_at` only (§7.4). The adapter's
/// `step` does the same when `force_fresh` rides the analysis; this seam
/// exists for callers holding state outside the adapter step.
pub fn apply_force_fresh(state: &mut autorouter_core_impl::machine::State, ana: &RequestAnalysis) {
    if ana.force_fresh {
        crate::adapter::clear_pin_fields(state);
    }
}

/// R13 settle gate (§7.10): `turn_settled` is sent only for final
/// non-tool finishes (`stop|length|content_filter`, Anthropic
/// `end_turn|stop_sequence|max_tokens`) with no `tool_calls` in the
/// final answer.
pub fn should_turn_settle(finish_reason: &str, final_has_tool_calls: bool) -> bool {
    // Every dialect's final non-tool finish (step-up review I1):
    // OpenAI chat stop/length/content_filter; Anthropic
    // end_turn/stop_sequence/max_tokens; Responses "completed"
    // (upstream stamps it from response.completed/done).
    !final_has_tool_calls
        && matches!(
            finish_reason,
            "stop" | "length" | "content_filter" | "end_turn" | "stop_sequence" | "max_tokens"
                | "completed"
        )
}

/// Stable request id for settlement idempotency (§8.4): inbound
/// `x-request-id`-equivalent body `id` / `metadata.request_id` when
/// present, else `sha256(session|idx|canonical body without stream)[..32]`
/// so identical client retries upsert onto one row.
pub fn request_id_for(body: &Value, session_id: Option<&str>, last_user_index: usize) -> String {
    if let Some(id) = body.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return id.to_string();
    }
    if let Some(id) = body
        .pointer("/metadata/request_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return id.to_string();
    }
    let mut canonical = body.clone();
    if let Some(obj) = canonical.as_object_mut() {
        obj.remove("stream");
    }
    let material = format!(
        "{}|{}|{}",
        session_id.unwrap_or(""),
        last_user_index,
        canonical
    );
    crate::adapter::sha256_hex(material.as_bytes())[..32].to_string()
}

// -- settlement (§8.3) -------------------------------------------------------

/// Inputs for one `decisions` row write. `served` is the ref that
/// actually answered; `hypothetical` is the shadow pick (both recorded:
/// row `conn/model` = served in Live, hypothetical in Shadow, with
/// `attempts_json.shadowBaseline` keeping the actual baseline, §8.3/§7.10).
#[derive(Clone, Default)]
pub struct SettlementInput {
    pub now_ms: u64,
    pub request_id: String,
    pub session_id: Option<String>,
    pub router_key: String,
    pub model_requested: Option<String>,
    pub served: Option<ModelRef>,
    pub hypothetical: Option<ModelRef>,
    pub baseline_ref: Option<ModelRef>,
    pub tier: Option<String>,
    pub cause: Option<String>,
    pub rule: Option<String>,
    pub jev_ms: Option<i64>,
    pub overhead_ms: Option<f64>,
    pub ttft_ms: Option<i64>,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub completion_tokens: u64,
    pub attempts: Value,
    /// Share fields object (`shareTierGroups` etc., §7.6) merged into
    /// `attempts_json` when present.
    pub share: Option<Value>,
    /// Brain `Row` JSON (`coreEstCost`/`coreBaselineCost` source, §8.3).
    pub core_row: Option<Value>,
    pub status: String,
    pub error_class: Option<String>,
    pub shadow: bool,
    /// Virtual-key id (`KeyGrant.key_id`) for spend attribution;
    /// `None` for master/GUI/anonymous requests.
    pub key_id: Option<String>,
    /// Claude bridge usage evidence (`claudeUsage` relay:
    /// list_cost_usd / utilization / resets_at_s) for this serve,
    /// merged into `attempts_json.claudeUsage`; `None` for
    /// non-bridge serves (never a fabricated zero).
    pub claude_usage: Option<Value>,
    // Slice 1 (§5.3) settle-threaded scalars. `Option` so direct
    // constructions and every pre-slice caller stay valid.
    pub parent_session_id: Option<String>,
    pub is_child: Option<i64>,
    pub purpose: Option<String>,
    pub turn_index: Option<i64>,
    pub reasoning_tokens: Option<i64>,
    pub tool_fail_count: Option<i64>,
    pub tool_fail_expected_count: Option<i64>,
    pub last_test_outcome: Option<String>,
    pub send_failures: Vec<SendFailureCapture>,
    pub struggle_hit: bool,
    /// Verdict tier already bumped by struggle (see `apply_struggle_bump`).
    pub struggle_bumped_tier: Option<String>,
    /// Pre-bump verdict/pin tier read at capture time. When present
    /// it wins over `core_row.tier` (post-bump) in `compute_escalated`
    /// — comparing served vs post-bump row tier always ties.
    pub verdict_tier: Option<String>,
    /// `last_ref` snapshot taken BEFORE `adapter.step` (B5).
    pub pre_step_last_ref: Option<ModelRef>,
    pub upstream_cost_usd: Option<f64>,
    /// Go connection plan (`go|go-plus|go-teams`) for the actual factor.
    pub go_plan: Option<String>,
    pub is_claude: bool,
    /// Slice 5 (§5.9): true when the settled row is a trial serve
    /// (`cause == "trial"`); `build_decision_row` stamps `trial:true`
    /// into `attempts_json` so the efficiency stats can exclude trials.
    pub is_trial: Option<bool>,
    /// Jev recalibration capture (probs/choice/source/noul/wording
    /// hash + in-force params). `None` = row carries no `jevProbs`.
    pub jev_capture: Option<crate::calibration::Capture>,
    /// §5.9/§5.3: effective trial rate (`1/max(1,every)`) when this
    /// serve belongs to a trial turn; `build_decision_row` logs it as
    /// `propensity` (never 1.0 for a trial).
    pub trial_propensity: Option<f64>,
    /// Judge serving descriptor (I5): stamped into
    /// `attempts_json.jevJudge{provider,model,label,fallback}`.
    /// Never prompt/state/secret text. `None` = no stamp.
    pub jev_judge: Option<crate::jev::JudgeServing>,
}

/// §5.9: effective trial rate for a router. `every` is the configured
/// stride (`max(1, every)`, default 5); lead-session requests are
/// excluded from the denominator pool (`lead_seen`).
pub fn trial_effective_rate(enabled: bool, every: u64, lead_seen: u64) -> Option<f64> {
    if !enabled {
        return None;
    }
    let every = if every == 0 { 5 } else { every.max(1) };
    if lead_seen >= every {
        return None;
    }
    // Denominator = only the trial-eligible pool seen so far. With a
    // single eligible turn the draw is certain (1/1) — a pool below
    // the stride never dilutes the logged propensity.
    if lead_seen == 0 && every > 1 {
        // Still-logged rate is the stride rate: propensity records the
        // assignment probability over eligible turns, not 1/pool.
    }
    Some(1.0 / every as f64)
}

/// One recovered send failure captured in the failover walk (B3).
/// `bucket`: provider = transport/auth/quota/service-availability;
/// model = the model refused the request (§5.2 pinned table).
#[derive(Debug, Clone, PartialEq)]
pub struct SendFailureCapture {
    pub candidate: ModelRef,
    pub class: crate::upstream::ErrorClass,
    pub status: Option<u16>,
    pub bucket: &'static str,
}

pub fn bucket_for_class(class: crate::upstream::ErrorClass) -> &'static str {
    match class {
        crate::upstream::ErrorClass::ModelUnavailable
        | crate::upstream::ErrorClass::BadRequest => "model",
        _ => "provider",
    }
}

pub fn send_failure_capture(
    candidate: &ModelRef,
    err: &crate::upstream::UpstreamError,
) -> SendFailureCapture {
    SendFailureCapture {
        candidate: candidate.clone(),
        class: err.class,
        status: err.status,
        bucket: bucket_for_class(err.class),
    }
}

fn tier_rank(tier: &str) -> Option<i32> {
    match tier {
        "SIMPLE" => Some(1),
        "MEDIUM" => Some(2),
        "COMPLEX" => Some(3),
        "REASONING" => Some(4),
        _ => None,
    }
}

/// B5: `escalated` = struggle hit AND (bumped tier present OR served
/// tier strictly above the verdict tier read at capture time).
pub fn compute_escalated(
    struggle_hit: bool,
    struggle_bumped_tier: Option<&str>,
    verdict_tier: Option<&str>,
    served_tier: Option<&str>,
) -> bool {
    if !struggle_hit {
        return false;
    }
    if struggle_bumped_tier.is_some() {
        return true;
    }
    match (verdict_tier.and_then(tier_rank), served_tier.and_then(tier_rank)) {
        (Some(v), Some(s)) => s > v,
        _ => false,
    }
}

/// B5 verdict-tier read for the escalated derivation: the threaded
/// pre-bump verdict tier wins when present (core_row.tier is the
/// post-bump tier, so served == row would always tie); else
/// `core_row.tier` (brain row shape).
pub fn verdict_tier_of(input: &SettlementInput) -> Option<String> {
    if let Some(t) = &input.verdict_tier {
        if !t.trim().is_empty() {
            return Some(t.clone());
        }
    }
    input
        .core_row
        .as_ref()
        .and_then(|r| r.get("tier"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Builds the `decisions` row: Live `est_cost` = real `usd_cost` of the
/// served ref; Shadow `est_cost` = hypothetical pick at real tokens;
/// `baseline_cost` = the baseline ref at the same usage snapshot.
/// Unpriced refs yield `NULL` (never `$0.00`, §8.3). Shadow rows carry
/// `is_shadow = 1` (store column) so list/export filters see them.
pub fn build_decision_row(input: &SettlementInput, prices: &PriceBook) -> DecisionRow {
    let picked = if input.shadow {
        input.hypothetical.as_ref().or(input.served.as_ref())
    } else {
        input.served.as_ref().or(input.hypothetical.as_ref())
    };
    let uncached = input
        .prompt_tokens
        .saturating_sub(input.cached_tokens)
        .saturating_sub(input.cache_write_tokens);
    let cost_of = |r: &ModelRef| {
        prices.usd_cost_w(
            uncached,
            input.cached_tokens,
            input.cache_write_tokens,
            input.completion_tokens,
            &r.provider,
            &r.model,
        )
    };
    let est_cost = picked.and_then(cost_of);
    let baseline_cost = input.baseline_ref.as_ref().and_then(cost_of);
    // --- Slice 1 (§5.3) derivations, all at row build (B5) ---
    let provider_failures = input
        .send_failures
        .iter()
        .filter(|f| f.bucket == "provider")
        .count();
    let model_failures = input
        .send_failures
        .iter()
        .filter(|f| f.bucket == "model")
        .count();
    let same_ref = |a: &ModelRef, b: &ModelRef| {
        a.provider == b.provider
            && a.model == b.model
            && autorouter_core_impl::canon_variant(&a.variant)
                == autorouter_core_impl::canon_variant(&b.variant)
    };
    let cache_warm = match (&input.pre_step_last_ref, &picked) {
        (Some(pre), Some(served)) => Some(i64::from(same_ref(pre, served))),
        _ => None,
    };
    let escalated = Some(i64::from(compute_escalated(
        input.struggle_hit,
        input.struggle_bumped_tier.as_deref(),
        verdict_tier_of(input).as_deref(),
        input.tier.as_deref(),
    )));
    // Actual snapshot, non-Claude only (§37 Claude recompute keeps NULL).
    let (actual_cost, actual_basis) = if input.is_claude {
        (None, None)
    } else if let Some(p) = picked.as_ref() {
        if let Some(go) = input.go_plan.as_deref() {
            match prices.actual_factor(go, &p.model) {
                Some(factor) => (est_cost.map(|c| c * factor), Some("go".to_string())),
                None => (None, Some("unpriced".to_string())),
            }
        } else if let Some(up) = input.upstream_cost_usd.filter(|c| c.is_finite() && *c >= 0.0) {
            (Some(up), Some("api".to_string()))
        } else if let Some(e) = est_cost {
            (Some(e), Some("api".to_string()))
        } else {
            (None, Some("unpriced".to_string()))
        }
    } else {
        (None, None)
    };
    let is_trial_row = input.is_trial.unwrap_or_else(|| input.cause.as_deref() == Some("trial"));
    let assignment = Some(
        if is_trial_row {
            "trial"
        } else if input.shadow {
            "shadow"
        } else {
            "router"
        }
        .to_string(),
    );
    let propensity = if is_trial_row {
        Some(input.trial_propensity.unwrap_or(0.2))
    } else {
        Some(1.0)
    };

    let mut attempts_obj = match &input.attempts {
        Value::Object(map) => map.clone(),
        other => {
            let mut map = serde_json::Map::new();
            map.insert("attempts".to_string(), other.clone());
            map
        }
    };
    if let Some(share) = input.share.as_ref().and_then(Value::as_object) {
        for (k, v) in share {
            // Fixwave Important #2: persisted copy shows magnitudes
            // only (sign is an internal partition marker; live
            // event/decide input stays signed).
            if k == "shareWeights" {
                if let Some(weights) = v.as_object() {
                    let magnitudes: serde_json::Map<String, Value> = weights
                        .iter()
                        .map(|(wk, wv)| {
                            let mag = wv.as_f64().map(|f| json!(f.abs())).unwrap_or_else(|| wv.clone());
                            (wk.clone(), mag)
                        })
                        .collect();
                    attempts_obj.insert(k.clone(), Value::Object(magnitudes));
                    continue;
                }
            }
            attempts_obj.insert(k.clone(), v.clone());
        }
    }
    if let Some(core_row) = &input.core_row {
        attempts_obj.insert("coreRow".to_string(), core_row.clone());
    }
    if let Some(cap) = &input.jev_capture {
        if let Ok(v) = serde_json::to_value(cap) {
            attempts_obj.insert("jevProbs".to_string(), v);
        }
    }
    if let Some(j) = &input.jev_judge {
        attempts_obj.insert(
            "jevJudge".to_string(),
            json!({
                "provider": j.provider,
                "model": j.model,
                "label": j.label,
                "fallback": j.fallback,
            }),
        );
    }
    if let Some(claude_usage) = &input.claude_usage {
        attempts_obj.insert("claudeUsage".to_string(), claude_usage.clone());
    }
    if input.shadow {
        if let Some(served) = &input.served {
            attempts_obj.insert(
                "shadowBaseline".to_string(),
                json!({
                    "ref": format!("{}/{}", served.provider, served.model),
                    "servedModel": served.model,
                    "provider": served.provider,
                }),
            );
        }
        // #2: record the shadow pick explicitly so Activity/Home can show
        // both what the router would have picked and what was served.
        if let Some(pick) = &input.hypothetical {
            attempts_obj.insert(
                "shadowPick".to_string(),
                json!({
                    "ref": format!("{}/{}", pick.provider, pick.model),
                    "model": pick.model,
                    "provider": pick.provider,
                }),
            );
        }
    }
    // Slice 5 (§5.9): explicit trial flag wins; else `cause=="trial"`.
    // Efficiency stats exclude rows with `trial:true` (control rows only).
    let is_trial = input.is_trial.unwrap_or_else(|| input.cause.as_deref() == Some("trial"));
    if is_trial {
        attempts_obj.insert("trial".to_string(), json!(true));
    }

    DecisionRow {
        ts_ms: input.now_ms as i64,
        request_id: input.request_id.clone(),
        session_id: input.session_id.clone(),
        router_key: input.router_key.clone(),
        model_requested: input.model_requested.clone(),
        conn: picked.map(|r| r.provider.clone()),
        model: picked.map(|r| r.model.clone()),
        variant: picked.and_then(|r| r.variant.clone()),
        tier: input.tier.clone(),
        cause: input.cause.clone(),
        rule: input.rule.clone(),
        jev_ms: input.jev_ms,
        overhead_ms: input.overhead_ms,
        ttft_ms: input.ttft_ms,
        prompt_tokens: Some(input.prompt_tokens as i64),
        cached_tokens: Some(input.cached_tokens as i64),
        completion_tokens: Some(input.completion_tokens as i64),
        est_cost,
        baseline_cost,
        status: input.status.clone(),
        attempts_json: Value::Object(attempts_obj).to_string(),
        is_shadow: input.shadow,
        error_class: input.error_class.clone(),
        key_id: input.key_id.clone(),
        parent_session_id: input.parent_session_id.clone(),
        is_child: input.is_child,
        purpose: input.purpose.clone(),
        turn_index: input.turn_index,
        cache_write_tokens: Some(input.cache_write_tokens as i64),
        reasoning_tokens: input.reasoning_tokens,
        tool_fail_count: input.tool_fail_count,
        tool_fail_expected_count: input.tool_fail_expected_count,
        last_test_outcome: input.last_test_outcome.clone(),
        provider_send_failures: Some(provider_failures as i64),
        model_send_failures: Some(model_failures as i64),
        escalated,
        cache_warm,
        propensity,
        assignment,
        actual_cost,
        actual_basis,
    }
}

/// Writes one settlement row through the store's writer channel
/// (idempotent on `request_id`, §8.4).
pub fn settle_decision(store: &Store, row: DecisionRow) -> Result<(), StoreError> {
    store.record_decision(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn disabled_connection_serves_no_candidates_or_direct_pick() {
        let merged = json!({
            "duskrouter": {"connections": {
                "off": {"type": "openai-compat", "enabled": false},
                "on": {"type": "openai-compat"}
            }},
            "auto": {"routers": {"r": {"id": "r", "mode": "enforce", "tiers": {
                "SIMPLE": ["off/m1", "on/m2"], "MEDIUM": ["off/m1"], "COMPLEX": [], "REASONING": []
            }}}}
        });
        assert!(resolve_router(&merged, "off/m1").is_err(), "disabled direct pick rejected");
        assert!(resolve_router(&merged, "on/m2").is_ok(), "enabled direct pick allowed");
        let resolved = resolve_router(&merged, "r").expect("named router resolves");
        let ctx = SessionContext {
            session_id: None,
            affinity: None,
            is_child: false,
            parent_session_id: None,
            turn_index: None,
            router_key: resolved.router_key.clone(),
            router_cfg: resolved.router_cfg.clone(),
            relay_headers: Vec::new(),
            aliases: crate::session_alias::SessionAliases::default(),
        };
        let cands = ConfigCandidateProvider
            .candidates_for(&ctx, "r", &merged)
            .expect("candidates");
        let refs: Vec<String> = cands
            .iter()
            .map(|c| format!("{}/{}", c.r.provider, c.r.model))
            .collect();
        assert_eq!(refs, vec!["on/m2".to_string()], "disabled ref dropped: {refs:?}");
    }

    #[test]
    fn free_go_zen_candidates_skipped_without_session_identity() {
        let merged = json!({
            "duskrouter": {"connections": {
                "opencode-go": {"type": "opencode-go"},
                "opencode-zen": {"type": "opencode-zen"},
                "other": {"type": "openai-compat"}
            }},
            "auto": {"routers": {"r": {"id": "r", "mode": "enforce", "tiers": {
                "SIMPLE": [
                    "opencode-go/iceman-contributor-free",
                    "opencode-go/deepseek-v4.1-flash",
                    "opencode-zen/some-model-free",
                    "other/plain-free"
                ],
                "MEDIUM": [], "COMPLEX": [], "REASONING": []
            }}}}
        });
        let prov = ConfigCandidateProvider;
        let refs_of = |ctx: &SessionContext| -> Vec<String> {
            prov.candidates_for(ctx, "r", &merged)
                .expect("candidates")
                .iter()
                .map(|c| format!("{}/{}", c.r.provider, c.r.model))
                .collect()
        };
        // Bare device: no alias, no session id, no session-bearing
        // relay header — free Go/Zen candidates drop out, paid (and
        // non-Go/Zen free) stay so the ladder still serves.
        let bare = SessionContext::default();
        assert_eq!(
            refs_of(&bare),
            vec![
                "opencode-go/deepseek-v4.1-flash".to_string(),
                "other/plain-free".to_string()
            ],
            "no-identity request must skip free Go/Zen candidates"
        );
        // Aliased harness session: free candidates stay (aliased relay
        // satisfies the free gate upstream).
        let mut aliased = SessionContext::default();
        aliased.aliases.session = Some("[session-id]".to_string());
        let refs = refs_of(&aliased);
        assert!(
            refs.contains(&"opencode-go/iceman-contributor-free".to_string()),
            "aliased session keeps free Go candidates: {refs:?}"
        );
        assert!(
            refs.contains(&"opencode-zen/some-model-free".to_string()),
            "aliased session keeps free Zen candidates: {refs:?}"
        );
        // Relay-only identity (no alias attached): a ses_ relay value
        // also counts as session identity.
        let mut relay_only = SessionContext::default();
        relay_only.relay_headers = vec![(
            "x-opencode-session".to_string(),
            "ses_abc12345".to_string(),
        )];
        let refs = refs_of(&relay_only);
        assert!(
            refs.contains(&"opencode-go/iceman-contributor-free".to_string()),
            "ses_ relay header keeps free Go candidates: {refs:?}"
        );
    }

    #[test]
    fn period_reset_is_next_et_midnight() {
        // 2026-12-23 15:00 EST (20:00 UTC) → 9h to midnight EST.
        let now_ms = 1_798_056_000_000u64; // 2026-12-23T20:00:00Z
        assert_eq!(seconds_until_period_reset("daily", now_ms), 32_400);
        let monthly = seconds_until_period_reset("monthly", now_ms);
        assert!(monthly > 32_400 && monthly <= 31 * 86_400, "monthly={monthly}");
    }

    #[test]
    fn resolve_router_auto_slug_role_unknown() {
        let merged = json!({
            "auto": {
                "tiers": {"MEDIUM": ["conn/model-a"]},
                "routers": {"fast-cheap": {"tiers": {"SIMPLE": ["conn/model-b"]}}}
            },
            "routes": {"explorer": ["conn/model-c"], "empty-role": []}
        });
        let auto = resolve_router(&merged, "Auto");
        assert!(auto.is_err(), "\"auto\" must not resolve (not a picker entry)");
        assert!(resolve_router(&merged, "auto").is_err(), "\"auto\" lowercase must not resolve");
        assert!(resolve_router(&merged, "duskrouter/auto").is_err(), "prefixed auto must not resolve");
        assert_eq!(resolve_router(&merged, "fast-cheap").unwrap().router_key, "fast-cheap");
        let role = resolve_router(&merged, "explorer").unwrap();
        assert_eq!(role.router_key, "explorer");
        assert_eq!(role.role_refs.unwrap()[0].model, "model-c");
        assert!(resolve_router(&merged, "nope-model").is_err());
        assert!(resolve_router(&merged, "empty-role").is_err());
        assert_eq!(
            picker_model_ids(&merged),
            vec!["fast-cheap".to_string(), "explorer".to_string()],
            "picker list: named-router slugs + enabled roles only, no Auto"
        );
        assert!(!is_picker_model_id(&merged, "Auto"), "Auto must not be a picker id");
        assert!(is_picker_model_id(&merged, "fast-cheap"));
    }

    #[test]
    fn direct_resolve_last_and_variant_dropped() {
        let merged = json!({
            "duskrouter": {"connections": {"conn": {"type": "openai-compat"}}},
            "auto": {"tiers": {"MEDIUM": ["conn/model-a"]}}
        });
        let direct = resolve_router(&merged, "conn/model-a#max").unwrap();
        assert!(direct.is_direct, "bare ref must resolve direct");
        let refs = direct.role_refs.unwrap();
        assert_eq!(refs[0].model, "model-a");
        assert!(refs[0].variant.is_none(), "variant must be dropped");
        let off = json!({
            "duskrouter": {"connections": {"conn": {"type": "openai-compat"}}, "exposeDirectModels": false},
            "auto": {"tiers": {"MEDIUM": ["conn/model-a"]}}
        });
        assert!(resolve_router(&off, "conn/model-a").is_err(), "off-switch must refuse direct");
        assert!(resolve_router(&merged, "conn/").is_err());
        assert!(resolve_router(&merged, "conn/x#y#z").is_err());
        assert!(resolve_router(&merged, "nope/model").is_err(), "unknown conn must fail");
    }

    #[test]
    fn direct_resolve_legacy_claude_headless_aliases_to_bridge() {
        let merged = json!({
            "duskrouter": {"connections": {"claude-bridge": {"type": "claude-bridge"}}},
            "auto": {"tiers": {"MEDIUM": ["claude-bridge/claude-haiku-5-5"]}}
        });
        let direct = resolve_router(&merged, "claude-headless/claude-haiku-5-5").unwrap();
        assert!(direct.is_direct, "legacy headless ref must resolve direct");
        assert_eq!(direct.role_refs.unwrap()[0].provider, "claude-bridge");
    }

    #[test]
    fn affinity_headers_and_passthrough_clamp() {
        let mut headers = HeaderMap::new();
        headers.insert("x-opencode-session-id", "ses_1".parse().unwrap());
        headers.insert("x-session-affinity", "a".repeat(80).parse().unwrap());
        let ctx = SessionContext::from_headers(&headers, "auto".into(), RouterCfg::default());
        assert_eq!(ctx.session_id.as_deref(), Some("ses_1"));
        assert_eq!(ctx.cache_affinity().unwrap().chars().count(), 64);
        assert!(!ctx.is_child);
    }

    #[test]
    fn prompt_cache_key_verbatim_else_clamped_affinity() {
        let candidate = Candidate {
            r: ModelRef {
                provider: "testconn".into(),
                model: "upstream-model".into(),
                variant: None,
                cost_per_1k: None,
            },
            context_window: 256_000,
            max_output_tokens: 32_768,
            supports_vision: None,
            supports_document: None,
            supports_audio: None,
            supports_video: None,
            supports_reasoning: false,
            supports_effort_param: false,
            dialect: Dialect::OpenAiChat,
            api: None,
            meta: Default::default(),
        };
        let mut headers = HeaderMap::new();
        headers.insert("x-session-affinity", "b".repeat(90).parse().unwrap());
        let ctx = SessionContext::from_headers(&headers, "auto".into(), RouterCfg::default());
        // Existing prompt_cache_key kept verbatim (even longer than 64).
        let long_key = "k".repeat(96);
        let mut body = json!({
            "model": "Auto",
            "messages": [],
            "prompt_cache_key": long_key,
            "stream_options": {"include_ttk": false}
        });
        prepare_openai_body(&mut body, &candidate, &ctx);
        assert_eq!(body["prompt_cache_key"].as_str().unwrap(), "k".repeat(96));
        assert_eq!(body["model"], "upstream-model");
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert_eq!(body["stream_options"]["include_ttk"], false);
        // No key -> affinity clamped to 64 chars.
        let mut body2 = json!({"model": "Auto", "messages": []});
        prepare_openai_body(&mut body2, &candidate, &ctx);
        assert_eq!(body2["prompt_cache_key"].as_str().unwrap().chars().count(), 64);
        assert_eq!(body2["stream_options"]["include_usage"], true);
    }

    #[test]
    fn tier_of_ref_preferred_matches_bare_grouped_refs_by_model() {
        // Issue #32: named-router ladders store bare grouped refs
        // (`qwen4-...`), expanded to a concrete provider ref before the
        // walk. The tier lookup must still find the ladder whose bare ref
        // expanded to the served model (not fall back to MEDIUM).
        let bare = ModelRef {
            provider: "".into(),
            model: "qwen4-35b-a3b-ud-iq3-xxs".into(),
            variant: None,
            cost_per_1k: None,
        };
        let medium = ModelRef {
            provider: "".into(),
            model: "medium-m".into(),
            variant: None,
            cost_per_1k: None,
        };
        let cfg = RouterCfg {
            tiers: vec![vec![bare], vec![medium], vec![], vec![]],
            ..RouterCfg::default()
        };
        let served = ModelRef {
            provider: "swift-(local)".into(),
            model: "qwen4-35b-a3b-ud-iq3-xxs".into(),
            variant: None,
            cost_per_1k: None,
        };
        assert_eq!(
            tier_of_ref_preferred(&cfg, &served, Some("MEDIUM")),
            Some("SIMPLE"),
            "bare grouped ref matches its expanded provider ref; the preferred tier lacking it falls through"
        );
        assert_eq!(tier_of_ref(&cfg, &served), Some("SIMPLE"));
        // Explicit-provider config refs keep exact provider equality.
        let explicit = RouterCfg {
            tiers: vec![
                vec![],
                vec![ModelRef {
                    provider: "other-prov".into(),
                    model: "qwen4-35b-a3b-ud-iq3-xxs".into(),
                    variant: None,
                    cost_per_1k: None,
                }],
                vec![],
                vec![],
            ],
            ..RouterCfg::default()
        };
        assert_eq!(
            tier_of_ref_preferred(&explicit, &served, Some("MEDIUM")),
            None,
            "explicit provider mismatch must not match"
        );
        // Bare refs still require the canonical variant to agree.
        let bare_high = RouterCfg {
            tiers: vec![
                vec![ModelRef {
                    provider: "".into(),
                    model: "m".into(),
                    variant: Some("high".into()),
                    cost_per_1k: None,
                }],
                vec![],
                vec![],
                vec![],
            ],
            ..RouterCfg::default()
        };
        let plain = ModelRef {
            provider: "p".into(),
            model: "m".into(),
            variant: None,
            cost_per_1k: None,
        };
        assert_eq!(tier_of_ref_preferred(&bare_high, &plain, None), None);
        let with_high = ModelRef {
            provider: "p".into(),
            model: "m".into(),
            variant: Some("high".into()),
            cost_per_1k: None,
        };
        assert_eq!(tier_of_ref_preferred(&bare_high, &with_high, None), Some("SIMPLE"));
    }

    #[test]
    fn effort_variant_overrides_client_effort_across_dialects() {
        // Issue #21: a non-default tier variant (`model#effort`) overrides
        // any harness/device reasoning effort on the outbound body.
        let ctx = SessionContext::default();
        let mut base = Candidate::new(ModelRef {
            provider: "prov".into(),
            model: "m".into(),
            variant: None,
            cost_per_1k: None,
        });
        // OpenAI chat: harness reasoning_effort "low" is overridden.
        base.r.variant = Some("high".into());
        let mut chat = json!({"model": "Auto", "messages": [], "reasoning_effort": "low"});
        prepare_openai_body(&mut chat, &base, &ctx);
        assert_eq!(chat["model"], "m", "variant suffix never reaches the wire model");
        assert_eq!(chat["reasoning_effort"], "high");
        // Nested reasoning.effort is overwritten when present.
        let mut nested = json!({"model": "Auto", "messages": [], "reasoning": {"effort": "low", "keep": 1}});
        prepare_openai_body(&mut nested, &base, &ctx);
        assert_eq!(nested["reasoning"]["effort"], "high");
        assert_eq!(nested["reasoning"]["keep"], 1);
        // Default/absent variant leaves the client effort untouched.
        base.r.variant = None;
        let mut plain = json!({"model": "Auto", "messages": [], "reasoning_effort": "low"});
        prepare_openai_body(&mut plain, &base, &ctx);
        assert_eq!(plain["reasoning_effort"], "low");
        // Catalog effortMap applies (`max` -> `xhigh`).
        base.r.variant = Some("max".into());
        base.meta.insert("effortMap".into(), json!({"max": "xhigh"}));
        let mut mapped = json!({"model": "Auto", "messages": []});
        prepare_openai_body(&mut mapped, &base, &ctx);
        assert_eq!(mapped["reasoning_effort"], "xhigh");
        // Responses-native: reasoning.effort overwritten, summary preserved.
        let mut resp = Candidate::new(ModelRef {
            provider: "prov".into(),
            model: "resp-m".into(),
            variant: Some("high".into()),
            cost_per_1k: None,
        });
        resp.api = Some("responses".into());
        let mut rbody = json!({
            "model": "Auto",
            "input": [{"role": "user", "content": "hi"}],
            "reasoning": {"effort": "low", "summary": "auto"},
            "reasoning_effort": "low"
        });
        prepare_openai_body(&mut rbody, &resp, &ctx);
        assert_eq!(rbody["model"], "resp-m");
        assert_eq!(rbody["reasoning"]["effort"], "high");
        assert_eq!(rbody["reasoning"]["summary"], "auto");
        assert!(rbody.get("reasoning_effort").is_none(), "chat-only key dropped on Responses: {rbody}");
        // Responses-native with no reasoning object still receives effort.
        let mut rbody2 = json!({"model": "Auto", "input": "hi"});
        prepare_openai_body(&mut rbody2, &resp, &ctx);
        assert_eq!(rbody2["reasoning"]["effort"], "high");
        // Anthropic-native output_config path: output_config.effort wins,
        // client thinking and reasoning_effort are cleared.
        let mut anth = Candidate::new(ModelRef {
            provider: "prov".into(),
            model: "claude-x".into(),
            variant: Some("high".into()),
            cost_per_1k: None,
        });
        anth.dialect = Dialect::AnthropicMessages;
        anth.meta.insert("supports_output_config_effort".into(), json!(true));
        let mut abody = json!({
            "model": "Auto",
            "max_tokens": 32000,
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "low",
            "reasoning": {"effort": "low"},
            "thinking": {"type": "enabled", "budget_tokens": 2048},
            "output_config": {"other": 1}
        });
        prepare_openai_body(&mut abody, &anth, &ctx);
        assert_eq!(abody["output_config"]["effort"], "high");
        assert_eq!(abody["output_config"]["other"], 1);
        assert!(abody.get("thinking").is_none(), "client thinking cleared when output_config.effort set: {abody}");
        assert!(abody.get("reasoning_effort").is_none());
        assert!(abody["reasoning"].get("effort").is_none());
        // Anthropic-native thinking-budget path (no output_config support).
        anth.meta.remove("supports_output_config_effort");
        let mut abody2 = json!({
            "model": "Auto",
            "max_tokens": 32000,
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "low"
        });
        prepare_openai_body(&mut abody2, &anth, &ctx);
        assert_eq!(abody2["thinking"]["type"], "enabled");
        assert_eq!(abody2["thinking"]["budget_tokens"], 24_000, "high budget");
        assert!(abody2.get("reasoning_effort").is_none());
        // Native Anthropic client request without variant keeps its effort.
        let mut noeff = Candidate::new(ModelRef {
            provider: "prov".into(),
            model: "claude-x".into(),
            variant: None,
            cost_per_1k: None,
        });
        noeff.dialect = Dialect::AnthropicMessages;
        let mut abody3 = json!({
            "model": "Auto",
            "max_tokens": 32000,
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "low"
        });
        prepare_openai_body(&mut abody3, &noeff, &ctx);
        assert_eq!(abody3["reasoning_effort"], "low", "default variant leaves client effort untouched");
    }

    #[test]
    fn gemini_effort_variant_overrides_client_effort_without_chat_only_fields() {
        let ctx = SessionContext::default();
        let mut g = cand(Some("chat-completions"), Dialect::OpenAiChat);
        g.r.model = "gemini-2.5-pro".into();
        g.meta.insert("connectionType".into(), json!("gemini"));

        g.r.variant = Some("high".into());
        let mut body = json!({"model": "duskrouter/auto", "messages": [], "reasoning_effort": "low", "stream": true});
        prepare_openai_body(&mut body, &g, &ctx);
        assert_eq!(body["model"], "gemini-2.5-pro");
        assert_eq!(body["reasoning_effort"], "high");
        assert!(body.get("prompt_cache_key").is_none());
        assert!(body.get("stream_options").is_none());

        g.r.variant = Some("xhigh".into());
        let mut body = json!({"model": "duskrouter/auto", "messages": []});
        prepare_openai_body(&mut body, &g, &ctx);
        assert_eq!(body["reasoning_effort"], "high", "xhigh normalized for Gemini: {body}");

        g.r.variant = Some("default".into());
        let mut body = json!({"model": "duskrouter/auto", "messages": [], "reasoning_effort": "low"});
        prepare_openai_body(&mut body, &g, &ctx);
        assert_eq!(body["reasoning_effort"], "low", "default leaves client effort: {body}");

        g.r.variant = None;
        let mut body = json!({"model": "duskrouter/auto", "messages": [], "reasoning_effort": "medium"});
        prepare_openai_body(&mut body, &g, &ctx);
        assert_eq!(body["reasoning_effort"], "medium");

        g.r.variant = Some("max".into());
        g.meta.insert("effortMap".into(), json!({"max": "minimal"}));
        let mut body = json!({"model": "duskrouter/auto", "messages": []});
        prepare_openai_body(&mut body, &g, &ctx);
        assert_eq!(body["reasoning_effort"], "minimal", "custom effortMap preserved: {body}");

        let mut plain = cand(Some("chat-completions"), Dialect::OpenAiChat);
        plain.r.variant = Some("xhigh".into());
        let mut pbody = json!({"model": "duskrouter/auto", "messages": [], "reasoning_effort": "low"});
        prepare_openai_body(&mut pbody, &plain, &ctx);
        assert_eq!(pbody["reasoning_effort"], "xhigh", "non-Gemini path unchanged");
    }

    #[test]
    fn relay_headers_captured_verbatim_only_when_present() {
        let mut headers = HeaderMap::new();
        headers.insert("x-opencode-session", "aff-1".parse().unwrap());
        headers.insert("x-opencode-session-id", "ses_1".parse().unwrap());
        headers.insert("x-opencode-parent-session-id", "ses_parent".parse().unwrap());
        headers.insert("x-session-affinity", "aff-1".parse().unwrap());
        headers.insert("x-session-id", "sid-1".parse().unwrap());
        headers.insert("x-opencode-project", "proj-1".parse().unwrap());
        headers.insert("x-opencode-client", "opencode".parse().unwrap());
        headers.insert("user-agent", "opencode/latest/2.6.6/openchamber".parse().unwrap());
        headers.insert("traceparent", "00-abc-def-01".parse().unwrap());
        headers.insert("b3", "abc-def-1".parse().unwrap());
        headers.insert("authorization", "Bearer must-not-relay".parse().unwrap());
        headers.insert("cookie", "s=1".parse().unwrap());
        headers.insert("x-api-key", "must-not-relay".parse().unwrap());
        let ctx = SessionContext::from_headers(&headers, "auto".into(), RouterCfg::default());
        assert!(ctx.is_child);
        let relayed: Vec<(&str, &str)> = ctx
            .relay_headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(
            relayed,
            vec![
                ("x-opencode-session", "aff-1"),
                ("x-opencode-session-id", "ses_1"),
                ("x-opencode-parent-session-id", "ses_parent"),
                ("x-session-affinity", "aff-1"),
                ("x-session-id", "sid-1"),
                ("x-opencode-project", "proj-1"),
                ("x-opencode-client", "opencode"),
                ("user-agent", "opencode/latest/2.6.6/openchamber"),
                ("traceparent", "00-abc-def-01"),
                ("b3", "abc-def-1"),
            ]
        );
        // Absent inbound identity -> nothing captured (never fabricated).
        let bare = SessionContext::from_headers(
            &HeaderMap::new(),
            "auto".into(),
            RouterCfg::default(),
        );
        assert!(bare.relay_headers.is_empty());
        assert!(bare.user_agent().is_none());
        assert_eq!(ctx.user_agent(), Some("opencode/latest/2.6.6/openchamber"));
    }

    fn cand(api: Option<&str>, dialect: Dialect) -> Candidate {
        Candidate {
            r: ModelRef {
                provider: "conn".into(),
                model: "m".into(),
                variant: None,
                cost_per_1k: None,
            },
            context_window: 256_000,
            max_output_tokens: 32_768,
            supports_vision: None,
            supports_document: None,
            supports_audio: None,
            supports_video: None,
            supports_reasoning: false,
            supports_effort_param: false,
            dialect,
            api: api.map(str::to_string),
            meta: Default::default(),
        }
    }

    #[test]
    fn last_resort_tail_keeps_head_and_partitions_stably() {
        fn mref(p: &str, m: &str) -> ModelRef {
            ModelRef { provider: p.into(), model: m.into(), variant: None, cost_per_1k: None }
        }
        fn vcand(p: &str, m: &str) -> Candidate {
            let mut c = cand(None, Dialect::OpenAiChat);
            c.r.provider = p.into();
            c.r.model = m.into();
            c
        }
        let input = vec![
            vcand("prim", "m0"),
            vcand("ore", "m0"),
            vcand("prim", "m1"),
            vcand("ore", "m1"),
        ];
        let lr = vec!["ore".to_string()];
        let out = last_resort_tail(input.clone(), &lr, None);
        let names: Vec<String> = out.iter().map(|c| format!("{}/{}", c.r.provider, c.r.model)).collect();
        assert_eq!(names, vec!["prim/m0", "prim/m1", "ore/m0", "ore/m1"],
            "non-head last-resort stable-partitioned after primaries");
        // Head that is itself last-resort never demoted.
        let head_lr = vec![vcand("ore", "m0"), vcand("prim", "m0"), vcand("ore", "m1")];
        let out2 = last_resort_tail(head_lr, &lr, None);
        assert_eq!(out2[0].r.provider, "ore", "head never demoted");
        assert_eq!(out2[1].r.provider, "prim");
        assert_eq!(out2[2].r.provider, "ore");
        // Warm pin (head arg) never demoted even when non-head position.
        let pin = mref("ore", "m1");
        let out3 = last_resort_tail(input, &lr, Some(&pin));
        assert_eq!(format!("{}/{}", out3[0].r.provider, out3[0].r.model), "ore/m1",
            "warm pin keeps head: {out3:?}");
        // Empty set: order unchanged.
        let out4 = last_resort_tail(vec![vcand("ore", "m0"), vcand("prim", "m0")], &[], None);
        assert_eq!(out4[0].r.provider, "ore");
    }

    #[test]
    fn order_known_capable_first_across_tiers_then_unknown() {
        fn mref(p: &str, m: &str) -> ModelRef {
            ModelRef { provider: p.into(), model: m.into(), variant: None, cost_per_1k: None }
        }
        fn vcand(p: &str, m: &str, vision: Option<bool>) -> Candidate {
            let mut c = cand(None, Dialect::OpenAiChat);
            c.r.provider = p.into();
            c.r.model = m.into();
            c.supports_vision = vision;
            c
        }
        let cfg = RouterCfg {
            tiers: vec![
                vec![mref("c", "text-head")],
                vec![mref("c", "text-mid")],
                vec![mref("c", "vision-head")],
                vec![],
            ],
            ..Default::default()
        };
        let req = crate::context_fit::ModalityReq { has_image: true, has_document: false, has_audio: false, has_video: false };
        // Chosen SIMPLE: known-capable COMPLEX first, then unknown
        // by tier proximity (chosen, higher, lower).
        let out = order_candidates_for_modalities(
            vec![vcand("c", "text-head", Some(false)), vcand("c", "vision-head", Some(true)), vcand("c", "text-mid", None)],
            &cfg, Some("SIMPLE"), &req,
        );
        let models: Vec<&str> = out.iter().map(|c| c.r.model.as_str()).collect();
        assert_eq!(models, vec!["vision-head", "text-mid"], "known-capable first, then unknown; known-incapable dropped");
        // Higher-tier known-capable also precedes unknown in the
        // chosen tier (capability first, tier proximity second).
        let out2 = order_candidates_for_modalities(
            vec![vcand("c", "text-head", None), vcand("c", "vision-head", Some(true))],
            &cfg, Some("SIMPLE"), &req,
        );
        assert_eq!(out2[0].r.model, "vision-head");
    }

    #[test]
    fn gemini_api_key_candidate_is_chat_eligible() {
        // Gemini API-key rows carry api=chat-completions (OpenAI-compat
        // endpoint), never generateContent, so OpenCode chat clients serve them.
        let gemini = cand(Some("chat-completions"), Dialect::OpenAiChat);
        assert!(native_api_matches(Dialect::OpenAiChat, &gemini));
        assert_eq!(send_dialect_for(Dialect::OpenAiChat, &gemini), Dialect::OpenAiChat);
        // Legacy config rows still stamped generateContent must not serve chat either.
        let legacy = cand(Some("generateContent"), Dialect::OpenAiChat);
        assert!(!native_api_matches(Dialect::OpenAiChat, &legacy));
        // Gemini targets must not receive OpenAI-only injected fields.
        let mut g = cand(Some("chat-completions"), Dialect::OpenAiChat);
        g.r.model = "gemini-test-flash".into();
        g.meta.insert("connectionType".to_string(), json!("gemini"));
        let mut body = json!({"model": "duskrouter/auto", "messages": [{"role": "user", "content": "hi"}], "stream": true});
        prepare_openai_body(&mut body, &g, &SessionContext::default());
        assert_eq!(body["model"], json!("gemini-test-flash"));
        assert!(body.get("prompt_cache_key").is_none(), "gemini must not get prompt_cache_key: {body}");
        assert!(body.get("stream_options").is_none(), "gemini must not get stream_options: {body}");
        // I1: client-sent stream_options passes through untouched
        // (Google docs' own streaming example uses it; not stripped).
        let mut body2 = json!({"model": "duskrouter/auto", "messages": [{"role": "user", "content": "hi"}], "stream_options": {"include_usage": true}});
        prepare_openai_body(&mut body2, &g, &SessionContext::default());
        assert_eq!(body2["stream_options"]["include_usage"], json!(true), "client stream_options tolerated for Gemini: {body2}");
    }

    #[test]
    fn native_api_eligibility_matches_client_dialect() {
        let chat = cand(None, Dialect::OpenAiChat);
        let responses = cand(Some("responses"), Dialect::OpenAiChat);
        let messages = cand(Some("messages"), Dialect::OpenAiChat);
        let gemini = cand(Some("generateContent"), Dialect::OpenAiChat);
        let chat_api = cand(Some("chat-completions"), Dialect::AnthropicMessages);
        // Exact native match (api overrides stale dialect).
        assert!(native_api_matches(Dialect::Responses, &responses));
        assert!(native_api_matches(Dialect::OpenAiChat, &chat_api));
        assert!(native_api_matches(Dialect::AnthropicMessages, &messages));
        assert!(native_api_matches(Dialect::OpenAiChat, &chat));
        // Mismatches are ineligible — no chat<->responses conversion, ever.
        assert!(!native_api_matches(Dialect::Responses, &chat));
        assert!(!native_api_matches(Dialect::OpenAiChat, &responses));
        assert!(!native_api_matches(Dialect::Responses, &messages));
        assert!(!native_api_matches(Dialect::AnthropicMessages, &responses));
        assert!(!native_api_matches(Dialect::Responses, &gemini));
        assert!(!native_api_matches(Dialect::OpenAiChat, &gemini));
        assert!(!native_api_matches(Dialect::AnthropicMessages, &gemini));
        // The one sanctioned translation: OpenAI-dialect client -> Anthropic-native.
        assert!(native_api_matches(Dialect::OpenAiChat, &messages));
        // Resolved native dialect follows api, else the dialect field.
        assert_eq!(responses.native_dialect(), Dialect::Responses);
        assert_eq!(chat_api.native_dialect(), Dialect::OpenAiChat);
        assert_eq!(chat.native_dialect(), Dialect::OpenAiChat);
        // Effective send dialect: chat client -> Go responses-native
        // downgrades to chat; everything else follows the native API.
        // Never body shape: a messages target must never become chat.
        let mut go_responses = cand(Some("responses"), Dialect::OpenAiChat);
        go_responses
            .meta
            .insert("connectionType".to_string(), serde_json::json!("opencode-go"));
        assert_eq!(
            send_dialect_for(Dialect::OpenAiChat, &go_responses),
            Dialect::OpenAiChat
        );
        assert_eq!(
            send_dialect_for(Dialect::Responses, &go_responses),
            Dialect::Responses
        );
        assert_eq!(
            send_dialect_for(Dialect::OpenAiChat, &responses),
            Dialect::Responses
        );
        assert_eq!(
            send_dialect_for(Dialect::OpenAiChat, &messages),
            Dialect::AnthropicMessages
        );
        assert_eq!(
            send_dialect_for(Dialect::AnthropicMessages, &messages),
            Dialect::AnthropicMessages
        );
    }

    // HIGH regression: `api="embeddings"` rows (declared/discovered,
    // eligible=true, dialect=openai) must never pass the native-api
    // chat gate — native_dialect() falls back to the dialect field
    // for them, so the gate rejects by api containing "embedding".
    #[test]
    fn embeddings_api_never_native_api_matches() {
        let emb = cand(Some("embeddings"), Dialect::OpenAiChat);
        assert!(!native_api_matches(Dialect::OpenAiChat, &emb), "api=embeddings must fail native_api_matches (OpenAiChat)");
        assert!(!native_api_matches(Dialect::AnthropicMessages, &emb), "api=embeddings must fail native_api_matches (AnthropicMessages)");
        assert!(!native_api_matches(Dialect::Responses, &emb), "api=embeddings must fail native_api_matches (Responses)");
        // Case-insensitive and substring ("embedding" in api), both
        // via Candidate.api and via meta["api"] (catalog-built path).
        let emb_upper = cand(Some("Embeddings"), Dialect::OpenAiChat);
        assert!(!native_api_matches(Dialect::OpenAiChat, &emb_upper), "api=Embeddings (case) must fail");
        let emb_meta = cand(None, Dialect::OpenAiChat);
        let mut emb_meta = emb_meta;
        emb_meta.meta.insert("api".to_string(), json!("embeddings"));
        assert!(!native_api_matches(Dialect::OpenAiChat, &emb_meta), "meta api=embeddings must fail");
        // A genuine chat-completions candidate is unaffected.
        let chat = cand(Some("chat-completions"), Dialect::OpenAiChat);
        assert!(native_api_matches(Dialect::OpenAiChat, &chat), "chat-completions stays eligible");
    }

    #[test]
    fn candidate_from_config_reads_catalog_api() {
        let config = json!({
            "duskrouter": {
                "connections": {"go": {"type": "opencode-go", "baseUrl": "https://x"}},
                "models": {
                    "go/muse-ember-1.1": {"api": "responses", "recommended_api": "responses"},
                    "go/deepseek-v4.1-flash": {"api": {"chat-completions": {}}, "recommended_api": "chat-completions"}
                }
            }
        });
        let r = |m: &str| ModelRef {
            provider: "go".into(),
            model: m.into(),
            variant: None,
            cost_per_1k: None,
        };
        let ember = candidate_from_config(&config, r("muse-ember-1.1"));
        assert_eq!(ember.api.as_deref(), Some("responses"));
        assert_eq!(ember.native_dialect(), Dialect::Responses);
        // Config candidates carry connectionType so the Go chat gate sees them.
        assert_eq!(ember.meta.get("connectionType").and_then(Value::as_str), Some("opencode-go"));
        assert!(go_chat_serves_responses_native(&ember), "chat->Go responses-native gate must fire for config candidates");
        assert!(native_api_matches(Dialect::OpenAiChat, &ember));
        let deepseek = candidate_from_config(&config, r("deepseek-v4.1-flash"));
        assert_eq!(deepseek.api.as_deref(), Some("chat-completions"));
        assert_eq!(deepseek.native_dialect(), Dialect::OpenAiChat);
        // No catalog entry -> dialect-only fallback (anthropic conn type).
        let config2 = json!({
            "duskrouter": {"connections": {"anth": {"type": "anthropic", "baseUrl": "https://x"}}}
        });
        let anth = candidate_from_config(
            &config2,
            ModelRef {
                provider: "anth".into(),
                model: "claude-x".into(),
                variant: None,
                cost_per_1k: None,
            },
        );
        assert_eq!(anth.api, None);
        assert_eq!(anth.native_dialect(), Dialect::AnthropicMessages);
    }

    // -- Task 18: purpose classification, analysis, settlement --------------------

    use crate::adapter::{CoreAdapter, Purpose, ToolResultSig};
    use crate::jev::{JevSource, Tier, TierVerdict};
    use crate::sessions::SessionMeta;

    fn trial_doc(mode: &str) -> Value {
        // `parse_auto_config` reads `merged["auto"]`; the doc must nest.
        json!({
            "auto": {
                "mode": mode,
                "tiers": {
                    "SIMPLE": [{"provider": "prov", "model": "simple-0"}],
                    "MEDIUM": [{"provider": "prov", "model": "medium-0"}],
                    "COMPLEX": [{"provider": "prov", "model": "complex-0"}],
                    "REASONING": [{"provider": "prov", "model": "reasoning-0"}]
                },
                "trial": {"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 5},
                "routers": {"trial-router": {"tiers": {"SIMPLE": [{"provider": "prov", "model": "simple-0"}], "MEDIUM": [{"provider": "prov", "model": "medium-0"}], "COMPLEX": [{"provider": "prov", "model": "complex-0"}], "REASONING": [{"provider": "prov", "model": "reasoning-0"}]}, "trial": {"enabled": true, "candidate": "opencode-go/deepseek-v4.1-flash#max", "every": 5}}}
            }
        })
    }

    fn trial_ctx(is_child: bool) -> SessionContext {
        let mut ctx = SessionContext::default();
        ctx.session_id = Some("child-1".to_string());
        ctx.is_child = is_child;
        ctx.router_key = "trial-router".to_string();
        ctx.router_cfg = parse_auto_config(&trial_doc("enforce"))
            .routers
            .get("trial-router")
            .cloned()
            .unwrap_or_default();
        ctx
    }

    #[test]
    fn trial_candidate_appended_only_for_child_turns() {
        use crate::pipeline::{CandidateProvider, ConfigCandidateProvider};
        let prov = ConfigCandidateProvider;
        // Lead turn: the candidate must NOT join the failover list, or a
        // lead whose ladder all fails would silently serve the trial model.
        let lead = prov
            .candidates_for(&trial_ctx(false), "trial-router", &trial_doc("enforce"))
            .unwrap();
        assert!(
            !lead.iter().any(|c| c.r.model == "deepseek-v4.1-flash"),
            "lead ladder must not contain the trial candidate: {lead:?}"
        );
        // Child turn (enforce): candidate joins the walk (draws substitute it).
        let child = prov
            .candidates_for(&trial_ctx(true), "trial-router", &trial_doc("enforce"))
            .unwrap();
        assert!(
            child.iter().any(|c| c.r.model == "deepseek-v4.1-flash"),
            "child ladder must carry the trial candidate: {child:?}"
        );
        // Child turn, shadow router: never appended (shadow never serves).
        let mut shadow_ctx = trial_ctx(true);
        shadow_ctx.router_cfg = parse_auto_config(&trial_doc("shadow"))
            .routers
            .get("trial-router")
            .cloned()
            .unwrap_or_default();
        let shadow = prov
            .candidates_for(&shadow_ctx, "trial-router", &trial_doc("shadow"))
            .unwrap();
        assert!(
            !shadow.iter().any(|c| c.r.model == "deepseek-v4.1-flash"),
            "shadow ladder must not contain the trial candidate: {shadow:?}"
        );
    }

    #[test]
    fn apply_jev_fallback_holds_warm_pin_tier_over_higher_fallback() {
        use crate::pipeline::apply_jev_fallback;
        // Warm MEDIUM pin, judge down, fallback config says Maximum: the
        // outage must hold the pin tier, not bump to Reasoning (cache loss).
        let mut v = TierVerdict {
            tier: None,
            choice: None,
            probs: None,
            noul: 0.0,
            from_server: false,
            source: JevSource::Heuristic,
            latency_ms: 0,
            error: Some("transport error".to_string()),
        };
        let doc = json!({"duskrouter": {"jevFallbackTier": "Maximum"}});
        apply_jev_fallback(&mut v, &doc, Some("MEDIUM"));
        assert_eq!(v.tier, Some(Tier::Medium), "warm pin tier must be held on judge failure");
        assert_eq!(v.choice.as_deref(), Some("MEDIUM"));
        // No warm pin: configured fallback still applies.
        let mut cold = TierVerdict { tier: None, ..v.clone() };
        apply_jev_fallback(&mut cold, &doc, None);
        assert_eq!(cold.tier, Some(Tier::Reasoning));
        // Warm pin below the fallback: still held (fallback Simple would
        // demote the pin too).
        let mut warm = TierVerdict { tier: None, ..v.clone() };
        apply_jev_fallback(&mut warm, &json!({"duskrouter": {}}), Some("COMPLEX"));
        assert_eq!(warm.tier, Some(Tier::Complex));
    }

    #[test]
    fn jev_fallback_tier_parses_labels_and_defaults() {
        use crate::pipeline::jev_fallback_tier;
        let doc = |v: Option<Value>| match v {
            Some(v) => json!({"duskrouter": {"jevFallbackTier": v}}),
            None => json!({"duskrouter": {}}),
        };
        assert_eq!(jev_fallback_tier(&doc(None)), Tier::Medium);
        assert_eq!(jev_fallback_tier(&json!({})), Tier::Medium);
        assert_eq!(jev_fallback_tier(&doc(Some(json!("Simple")))), Tier::Simple);
        assert_eq!(jev_fallback_tier(&doc(Some(json!("Medium")))), Tier::Medium);
        assert_eq!(jev_fallback_tier(&doc(Some(json!("Complex")))), Tier::Complex);
        assert_eq!(jev_fallback_tier(&doc(Some(json!("Maximum")))), Tier::Reasoning);
        assert_eq!(jev_fallback_tier(&doc(Some(json!("maximum")))), Tier::Reasoning);
        assert_eq!(jev_fallback_tier(&doc(Some(json!("REASONING")))), Tier::Reasoning);
        assert_eq!(jev_fallback_tier(&doc(Some(json!("SIMPLE")))), Tier::Simple);
        assert_eq!(jev_fallback_tier(&doc(Some(json!("bogus")))), Tier::Medium);
        assert_eq!(jev_fallback_tier(&doc(Some(json!(5)))), Tier::Medium);
        // Per-router fallbackTier (auto.routers.<key>.jev.fallbackTier)
        // wins for that router; other routers keep the global default.
        use crate::pipeline::{apply_jev_fallback_for, jev_fallback_tier_for};
        let rdoc = json!({
            "duskrouter": {"jevFallbackTier": "Simple"},
            "auto": {"routers": {"legal": {"jev": {"fallbackTier": "Complex"}}}}
        });
        assert_eq!(jev_fallback_tier_for(&rdoc, Some("legal")), Tier::Complex);
        assert_eq!(jev_fallback_tier_for(&rdoc, Some("coding")), Tier::Simple);
        assert_eq!(jev_fallback_tier_for(&rdoc, None), Tier::Simple);
        let mut pv = crate::jev::TierVerdict {
            tier: None,
            choice: None,
            probs: None,
            noul: 0.0,
            from_server: false,
            source: crate::jev::JevSource::Heuristic,
            latency_ms: 0,
            error: None,
        };
        apply_jev_fallback_for(&mut pv, &rdoc, None, Some("legal"));
        assert_eq!(pv.tier, Some(Tier::Complex));
        assert_eq!(pv.choice.as_deref(), Some("COMPLEX"));
    }

    #[test]
    fn apply_jev_fallback_uses_live_config_without_restart() {
        use crate::pipeline::apply_jev_fallback;
        // Same failed (Heuristic) verdict, two config generations: the
        // applied tier follows the doc passed in (a GUI save swaps the
        // snapshot), never a value baked into the client at startup.
        let failed = |doc: &Value| {
            let mut v = heuristic_verdict();
            v.tier = None;
            v.choice = None;
            apply_jev_fallback(&mut v, doc, None);
            v
        };
        let d_medium = json!({"duskrouter": {"jevFallbackTier": "Medium"}});
        let d_max = json!({"duskrouter": {"jevFallbackTier": "Maximum"}});
        let v1 = failed(&d_medium);
        assert_eq!(v1.tier, Some(Tier::Medium));
        assert_eq!(v1.choice.as_deref(), Some("MEDIUM"));
        assert_eq!(v1.source, JevSource::Heuristic);
        // "Save" (new generation) on the same verdict shape: now Maximum.
        let v2 = failed(&d_max);
        assert_eq!(v2.tier, Some(Tier::Reasoning));
        assert_eq!(v2.choice.as_deref(), Some("REASONING"));
        // Default when unset: Medium (not Simple).
        let v3 = failed(&json!({"duskrouter": {}}));
        assert_eq!(v3.tier, Some(Tier::Medium));
        // Server verdicts and already-tiered verdicts are untouched.
        let mut srv = heuristic_verdict();
        srv.source = JevSource::Server;
        srv.tier = Some(Tier::Complex);
        apply_jev_fallback(&mut srv, &d_max, None);
        assert_eq!(srv.tier, Some(Tier::Complex));
        // Disabled-but-failed (e.g. empty URL) also takes the fallback.
        let mut dis = heuristic_verdict();
        dis.source = JevSource::Disabled;
        dis.tier = None;
        apply_jev_fallback(&mut dis, &d_max, None);
        assert_eq!(dis.tier, Some(Tier::Reasoning));
    }

    fn heuristic_verdict() -> TierVerdict {
        TierVerdict {
            tier: Some(Tier::Medium),
            choice: None,
            probs: None,
            noul: 0.0,
            from_server: false,
            source: JevSource::Heuristic,
            latency_ms: 0,
            error: None,
        }
    }

    fn enforce_cfg() -> autorouter_core_impl::config::Config {
        parse_config_value(&json!({
            "version": "1",
            "mode": "enforce",
            "tiers": {
                "SIMPLE": [{"provider":"prov","model":"simple-0"}],
                "MEDIUM": [{"provider":"prov","model":"medium-0"}],
                "COMPLEX": [{"provider":"prov","model":"complex-0"}],
                "REASONING": [{"provider":"prov","model":"reasoning-0"}]
            },
            "struggleThreshold": 0.35,
            "escalationCap": 1,
            "ttlTable": {"defaultMs": 300000},
            "cooldownMs": 240000
        }))
        .expect("cfg")
    }

    fn refm(provider: &str, model: &str) -> ModelRef {
        ModelRef {
            provider: provider.to_string(),
            model: model.to_string(),
            variant: None,
            cost_per_1k: None,
        }
    }

    fn tool_loop_body(tool_text: &str) -> Value {
        json!({
            "model": "Auto",
            "messages": [
                {"role":"system","content":"sys"},
                {"role":"user","content":"run it"},
                {"role":"assistant","content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"shell","arguments":"{\"command\":\"x\"}"}}]},
                {"role":"tool","tool_call_id":"c1","name":"shell","content":tool_text}
            ],
            "tools": [{"type":"function","function":{"name":"shell","parameters":{}}}]
        })
    }

    fn checkpoint_body(summary: &str) -> Value {
        json!({
            "model": "Auto",
            "messages": [
                {"role":"system","content":"sys"},
                {"role":"user","content":"earlier ask"},
                {"role":"assistant","content":"earlier answer"},
                {"role":"user","content": format!("<conversation-checkpoint>\n<summary>{summary}</summary>\n<recent-context>\n<user>fix the flaky test</user>\n</recent-context>\n</conversation-checkpoint>")}
            ],
            "tools": [{"type":"function","function":{"name":"shell","parameters":{}}}]
        })
    }

    #[test]
    fn tool_loop_makes_zero_jev_calls() {
        // T5: JEV only ever rides a `prompt` event (§7.6), so a ToolLoop
        // analysis whose step events are exclusively `tool_result` makes
        // zero JEV calls by construction.
        let adapter = CoreAdapter::default();
        let cfg = enforce_cfg();
        let ctx = SessionContext::default();
        let state = autorouter_core_impl::machine::State::default();
        let verdict = heuristic_verdict();
        let cases = [
            "ok output",
            "exited with code 1",
            "{\"resultType\":\"error\",\"error\":\"boom\"}",
            "still working",
            "done",
            "partial output with details"
        ];
        for text in cases {
            let body = tool_loop_body(text);
            let ana = analyze_request(&body, None, &PurposePatterns::default(), 2_000);
            assert_eq!(ana.purpose, Purpose::ToolLoop, "body: {text}");
            let events = adapter.build_step_events(&state, &cfg, &ctx, &ana, &verdict, 1_000);
            assert!(!events.is_empty(), "tool events expected: {text}");
            assert!(
                events.iter().all(|e| e["type"] == "tool_result"),
                "no prompt/jev event may be built: {events:?}"
            );
        }
    }

    #[test]
    fn struggle_escalation_capped_at_plus_one_per_turn() {
        // T7: pin MEDIUM, 3 identical signatures escalate once to COMPLEX;
        // same-turn repeats do not re-escalate; turn_settled resets counters.
        let adapter = CoreAdapter::default();
        let cfg = enforce_cfg();
        let ctx = SessionContext::default();
        let verdict = heuristic_verdict();
        let mut state = autorouter_core_impl::machine::State::default();
        state.pending_ref = Some(refm("prov", "medium-0"));
        state.last_ref = Some(refm("prov", "medium-0"));
        state.tier = Some("MEDIUM".to_string());

        let sig = ToolResultSig {
            call_id: "c1".to_string(),
            tool: "shell".to_string(),
            args_json: "{\"command\":\"x\"}".to_string(),
            signature: "shell:{\"command\":\"x\"}".to_string(),
            failed: true,
            expected_failure: false,
            error_kind: None,
        };
        let mut switches = 0usize;
        for i in 0..5 {
            let ana = RequestAnalysis {
                purpose: Purpose::ToolLoop,
                tier_ctx: Default::default(),
                evidence: String::new(),
                estimated_input_tokens: 1_000,
                tools: None,
                stream: false,
                max_tokens: None,
                checkpoint_hash: None,
                new_tool_results: vec![sig.clone()],
                force_fresh: false,
                tool_fail_count: 0,
                tool_fail_expected_count: 0,
                last_test_outcome: String::new(),
                ask_image_tokens: 0,
                task_type: String::new(),
            };
            let acts = adapter.step(&mut state, &cfg, &ctx, &ana, &verdict, 1_000 + i);
            switches += acts.iter().filter(|a| a.type_ == "switch").count();
        }
        assert_eq!(switches, 1, "exactly one escalation per turn");
        assert_eq!(state.pending_switch.as_ref().unwrap().tier.as_deref(), Some("COMPLEX"));

        adapter.on_settle(&mut state, &cfg, &ctx, "succeeded", 2_000);
        assert_eq!(state.mechanical.repeat_count, 0, "turn_settled resets counters");
        assert_eq!(state.bumps, 0, "turn_settled_event resets bumps (machine.rs:1138)");
    }

    #[test]
    fn post_compaction_repicks_once_on_new_checkpoint() {
        // T15: unseen checkpoint hash -> force_fresh once; repeat -> pin rules.
        let body = checkpoint_body("summary A");
        let patterns = PurposePatterns::default();
        let first = analyze_request(&body, None, &patterns, 2_000);
        assert_eq!(first.purpose, Purpose::PostCompaction);
        assert!(first.force_fresh, "unseen checkpoint must force_fresh");
        let hash = first.checkpoint_hash.clone().expect("checkpoint hash");
        assert_eq!(checkpoint_hash(&body).as_deref(), Some(hash.as_str()));

        let mut meta = SessionMeta::default();
        meta.last_checkpoint_hash = Some(hash);
        let repeat = analyze_request(&body, Some(&meta), &patterns, 2_000);
        assert_eq!(repeat.purpose, Purpose::PostCompaction);
        assert!(!repeat.force_fresh, "same hash keeps normal pin rules");

        let mut no_repick = PurposePatterns::default();
        no_repick.repick_after_compaction = false;
        let disabled = analyze_request(&body, None, &no_repick, 2_000);
        assert!(!disabled.force_fresh, "repickAfterCompaction=false disables");

        // needs_repick without a marker also forces fresh exactly once
        // (note_checkpoint_seen clears it).
        let primary = json!({
            "model": "Auto",
            "messages": [{"role":"user","content":"next question"}],
            "tools": [{"type":"function","function":{"name":"shell","parameters":{}}}]
        });
        let mut meta2 = SessionMeta::default();
        meta2.needs_repick = true;
        let ana2 = analyze_request(&primary, Some(&meta2), &patterns, 2_000);
        assert!(ana2.force_fresh);
        meta2.note_checkpoint_seen(ana2.checkpoint_hash.as_deref());
        let ana3 = analyze_request(&primary, Some(&meta2), &patterns, 2_000);
        assert!(!ana3.force_fresh);
    }

    #[test]
    fn post_compaction_ask_comes_from_recent_context() {
        let body = checkpoint_body("summary A");
        let ana = analyze_request(&body, None, &PurposePatterns::default(), 2_000);
        assert_eq!(ana.purpose, Purpose::PostCompaction);
        assert_eq!(ana.tier_ctx.ask, "fix the flaky test");
        // Priors come from non-checkpoint messages only.
        assert!(ana.tier_ctx.prior.contains("earlier ask"), "prior={}", ana.tier_ctx.prior);
        assert!(!ana.tier_ctx.prior.contains("conversation-checkpoint"));
    }

    #[test]
    fn unknown_short_body_is_non_primary() {
        // U1: unknown short system+user (no tools, no known marker) is
        // forwarded without JEV instead of being judged as a new ask.
        let body = json!({
            "model": "Auto",
            "messages": [
                {"role":"system","content":"You are a helpful assistant."},
                {"role":"user","content":"hi there"}
            ]
        });
        let purpose = classify_purpose(&body);
        assert_ne!(purpose, Purpose::Primary, "U1 conservative rule");
        assert_eq!(purpose, Purpose::Title, "non-primary bucket forwards the pin, no JEV");
        // The same texts WITH tools are a genuine primary ask.
        let with_tools = json!({
            "model": "Auto",
            "messages": [
                {"role":"system","content":"You are a helpful assistant."},
                {"role":"user","content":"hi there"}
            ],
            "tools": [{"type":"function","function":{"name":"shell","parameters":{}}}]
        });
        assert_eq!(classify_purpose(&with_tools), Purpose::Primary);
    }

    #[test]
    fn title_and_compaction_classification() {
        let title = json!({
            "model": "Auto",
            "messages": [
                {"role":"system","content":"You name conversations. Reply succinctly."},
                {"role":"user","content":"<message>fix the build</message>"}
            ]
        });
        assert_eq!(classify_purpose(&title), Purpose::Title);

        let compaction = json!({
            "model": "Auto",
            "messages": [
                {"role":"system","content":"You are compacting."},
                {"role":"user","content":"## Objective\nship it\n## Next Move\ncontinue"}
            ]
        });
        assert_eq!(classify_purpose(&compaction), Purpose::Compaction);

        // Tools present defeats both auxiliary signatures.
        let mut with_tools = title.clone();
        with_tools["tools"] = json!([{"type":"function","function":{"name":"shell","parameters":{}}}]);
        assert_eq!(classify_purpose(&with_tools), Purpose::Primary);
    }

    #[test]
    fn responses_completed_finish_settles_every_dialect() {
        // Step-up review I1: every dialect's final non-tool finish
        // must settle. OpenAI chat: stop/length/content_filter;
        // Anthropic: end_turn/stop_sequence/max_tokens; Responses:
        // "completed" (upstream.rs response.completed stamps it).
        // Tool finishes never settle.
        for fr in ["stop", "length", "content_filter", "end_turn", "stop_sequence", "max_tokens", "completed"] {
            assert!(should_turn_settle(fr, false), "{fr} must settle");
        }
        assert!(!should_turn_settle("tool_calls", false));
        assert!(!should_turn_settle("completed", true), "tool calls never settle");
        assert!(!should_turn_settle("", false));
    }

    #[test]
    fn expected_tdd_red_failures_never_reach_boundary_evidence() {
        // Step-up review I2: expected (TDD-red) failures stay out
        // of the evidence that feeds the JEV boundary bump, while
        // a real failure still lands there.
        let red_body = json!({
            "model": "Auto",
            "messages": [
                {"role":"system","content":"sys"},
                {"role":"user","content":"run it"},
                {"role":"assistant","content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"cargo test red\"}"}}]},
                {"role":"tool","tool_call_id":"c1","name":"bash","content":"new test failing exit code: 1"}
            ],
            "tools": [{"type":"function","function":{"name":"bash","parameters":{}}}]
        });
        let red = analyze_request(&red_body, None, &PurposePatterns::default(), 2_000);
        assert!(
            red.new_tool_results.iter().any(|r| r.failed && r.expected_failure),
            "fixture must be an expected failure: {:?}",
            red.new_tool_results
        );
        assert!(
            !red.evidence.contains("new test failing"),
            "expected failure must not enter evidence: {}",
            red.evidence
        );
        let real = analyze_request(
            &tool_loop_body("exited with code 1"),
            None,
            &PurposePatterns::default(),
            2_000,
        );
        assert!(
            real.evidence.contains("exited with code 1"),
            "real failure must still enter evidence: {}",
            real.evidence
        );
    }

    #[test]
    fn tool_failure_patterns_conservative_and_broad_off() {
        let failed = |text: &str, patterns: &PurposePatterns| -> bool {
            let ana = analyze_request(&tool_loop_body(text), None, patterns, 2_000);
            ana.new_tool_results.first().map(|s| s.failed).unwrap_or(false)
        };
        let default = PurposePatterns::default();
        assert!(failed("exited with code 1", &default));
        assert!(!failed("exited with code 0", &default));
        assert!(failed("exit code: 2", &default));
        assert!(failed("{\"resultType\":\"error\"}", &default));
        assert!(failed("{\"is_error\":true}", &default));
        assert!(!failed("Error: something vague", &default), "broad patterns default OFF");
        let mut broad = PurposePatterns::default();
        broad.broad_tool_failure = true;
        assert!(failed("Error: something vague", &broad));
        // Identical-repeat signature needs no error text (U2 pin).
        let ana = analyze_request(&tool_loop_body("same output"), None, &default, 2_000);
        assert_eq!(ana.new_tool_results[0].signature, "shell:{\"command\":\"x\"}");
        assert!(!ana.new_tool_results[0].failed);
    }

    #[test]
    fn settlement_row_shadow_and_priced() {
        use crate::pricing::PriceBook;
        let mut book = PriceBook::new();
        book.load_per_token_map(
            "{\"prov/m1\":{\"input_cost_per_token\":0.000003,\"output_cost_per_token\":0.000015},\
              \"prov/base\":{\"input_cost_per_token\":0.00003,\"output_cost_per_token\":0.00006}}",
        )
        .unwrap();
        let row = build_decision_row(&SettlementInput {
            now_ms: 1_700_000_000_000,
            request_id: "req-1".to_string(),
            session_id: Some("ses_1".to_string()),
            router_key: "auto".to_string(),
            model_requested: Some("Auto".to_string()),
            served: Some(refm("prov", "m1")),
            hypothetical: Some(refm("prov", "m1")),
            baseline_ref: Some(refm("prov", "base")),
            tier: Some("MEDIUM".to_string()),
            cause: Some("jev".to_string()),
            rule: Some("choice".to_string()),
            jev_ms: Some(12),
            overhead_ms: Some(3.5),
            ttft_ms: Some(40),
            prompt_tokens: 10_000,
            cached_tokens: 4_000,
            cache_write_tokens: 0,
            completion_tokens: 2_000,
            attempts: json!({"attempts": []}),
            share: None,
            core_row: None,
            status: "shadow_ok".to_string(),
            error_class: None,
            shadow: true,
            key_id: None,
            claude_usage: None,
            ..SettlementInput::default()
        }, &book);
        assert!(row.is_shadow, "shadow rows carry is_shadow=1");
        assert_eq!(row.model.as_deref(), Some("m1"));
        assert_eq!(row.conn.as_deref(), Some("prov"));
        assert_eq!(row.tier.as_deref(), Some("MEDIUM"));
        // est: 6000 uncached + 4000 cached (input rate fallback) @ $3/M = 0.03
        //      + 2000 out @ $15/M = 0.03  -> 0.06
        // R5: shadow est prices hypothetical (m1 here), not served (base).
        let est = row.est_cost.expect("priced est");
        assert!((est - 0.06).abs() < 1e-9, "est={est}");
        // baseline: 10000 @ $30/M = 0.30 + 2000 @ $60/M = 0.12 -> 0.42
        let base = row.baseline_cost.expect("priced baseline");
        assert!((base - 0.42).abs() < 1e-9, "baseline={base}");
        // Issue #2: shadow rows are self-describing — stamp the shadow pick
        // explicitly; same pick as served still records both.
        let same_attempts: Value = serde_json::from_str(&row.attempts_json).unwrap();
        assert_eq!(same_attempts["shadowPick"]["model"], "m1");
        assert_eq!(same_attempts["shadowPick"]["ref"], "prov/m1");
        assert_eq!(same_attempts["shadowBaseline"]["servedModel"], "m1");
        // Pick differing from served: conn/model stay the pick, baseline
        // carries the model actually served.
        let split = build_decision_row(&SettlementInput {
            served: Some(refm("prov", "served-m")),
            hypothetical: Some(refm("prov", "pick-m")),
            baseline_ref: Some(refm("prov", "base")),
            shadow: true,
            status: "ok".to_string(),
            ..row_input_for_test()
        }, &book);
        assert_eq!(split.conn.as_deref(), Some("prov"));
        assert_eq!(split.model.as_deref(), Some("pick-m"), "shadow row model stays the shadow pick");
        let sp: Value = serde_json::from_str(&split.attempts_json).unwrap();
        assert_eq!(sp["shadowBaseline"]["servedModel"], "served-m");
        assert_eq!(sp["shadowBaseline"]["ref"], "prov/served-m");
        assert_eq!(sp["shadowBaseline"]["provider"], "prov");
        assert_eq!(sp["shadowPick"]["model"], "pick-m");
        assert_eq!(sp["shadowPick"]["ref"], "prov/pick-m");
        assert_eq!(sp["shadowPick"]["provider"], "prov");

        // Unpriced served model -> NULL costs, never $0.00 (§8.3).
        let unpriced = build_decision_row(&SettlementInput {
            served: Some(refm("prov", "unknown-model")),
            hypothetical: Some(refm("prov", "unknown-model")),
            baseline_ref: None,
            shadow: false,
            ..SettlementInput {
                status: "ok".to_string(),
                ..row_input_for_test()
            }
        }, &book);
        assert_eq!(unpriced.est_cost, None);
        assert!(!unpriced.is_shadow);
        // B50: cache-write tokens must be priced, not silently $0.
        let mut wb = PriceBook::new();
        wb.load_per_token_map(
            "{\"prov/m1\":{\"input_cost_per_token\":0.000003,\"output_cost_per_token\":0.000015,\"cache_creation_input_token_cost\":0.0000075},\
              \"prov/base\":{\"input_cost_per_token\":0.00003,\"output_cost_per_token\":0.00006}}",
        )
        .unwrap();
        let wrow = build_decision_row(
            &SettlementInput {
                now_ms: 1_700_000_000_000,
                request_id: "req-w".to_string(),
                served: Some(refm("prov", "m1")),
                hypothetical: Some(refm("prov", "m1")),
                baseline_ref: Some(refm("prov", "base")),
                prompt_tokens: 10_000,
                cached_tokens: 4_000,
                cache_write_tokens: 2_000,
                completion_tokens: 2_000,
                shadow: false,
                ..SettlementInput::default()
            },
            &wb,
        );
        // uncached 4000 × $3/M = 0.012; write 2000 × $7.50/M = 0.015;
        // cached 4000 × $3/M (no cached price -> input rate) = 0.012;
        // completion 2000 × $15/M = 0.03 -> est 0.069.
        let west = wrow.est_cost.expect("priced est_cost");
        assert!(
            (west - 0.069).abs() < 1e-9,
            "cache-write est {west} expected 0.069"
        );
        // baseline (no write price -> input $30/M): uncached 0.12 +
        // cached 0.12 + write 0.06 + completion 0.12 = 0.42.
        let wbase = wrow.baseline_cost.expect("priced baseline_cost");
        assert!(
            (wbase - 0.42).abs() < 1e-9,
            "cache-write baseline {wbase} expected 0.42"
        );
    }

    #[test]
    fn settlement_row_passes_judge_chain_through_attempts_json() {
        let input = SettlementInput {
            attempts: json!({
                "judgeChain": ["torchcast skipped (resting)", "~pplx answered"],
                "jevJudge": "torchcast",
                "other": 1
            }),
            share: Some(json!({"shareWeights": {"a": -0.5}})),
            ..row_input_for_test()
        };
        let row = build_decision_row(&input, &crate::pricing::PriceBook::default());
        let attempts: Value = serde_json::from_str(&row.attempts_json).unwrap();
        assert_eq!(
            attempts["judgeChain"],
            json!(["torchcast skipped (resting)", "~pplx answered"]),
            "judgeChain array survives settlement unchanged"
        );
        assert_eq!(attempts["other"], 1, "unrelated attempts keys survive");
        assert_eq!(attempts["jevJudge"], "torchcast", "jevJudge merge unaffected");
        assert_eq!(attempts["shareWeights"]["a"], 0.5, "share weights still magnitudes");
    }

    fn row_input_for_test() -> SettlementInput {
        SettlementInput {
            now_ms: 1_700_000_000_000,
            request_id: "req-2".to_string(),
            session_id: None,
            router_key: "auto".to_string(),
            model_requested: None,
            served: None,
            hypothetical: None,
            baseline_ref: None,
            tier: None,
            cause: None,
            rule: None,
            jev_ms: None,
            overhead_ms: None,
            ttft_ms: None,
            prompt_tokens: 100,
            cached_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 10,
            attempts: json!({}),
            share: None,
            core_row: None,
            status: "ok".to_string(),
            error_class: None,
            shadow: false,
            key_id: None,
            claude_usage: None,
            ..SettlementInput::default()
        }
    }

    #[test]
    fn jev_judge_stamped_into_attempts() {
        let mut input = row_input_for_test();
        input.jev_judge = Some(crate::jev::JudgeServing {
            provider: "opencode-zen".to_string(),
            model: "jev-1.14".to_string(),
            label: "Zen judge".to_string(),
            fallback: true,
        });
        let row = build_decision_row(&input, &crate::pricing::PriceBook::default());
        let attempts: Value = serde_json::from_str(&row.attempts_json).unwrap();
        assert_eq!(attempts["jevJudge"]["provider"], "opencode-zen");
        assert_eq!(attempts["jevJudge"]["model"], "jev-1.14");
        assert_eq!(attempts["jevJudge"]["label"], "Zen judge");
        assert_eq!(attempts["jevJudge"]["fallback"], true);
        // No prompt/state/secret fields ever leak.
        let s = attempts["jevJudge"].to_string();
        assert!(!s.contains("prompt") && !s.contains("apiKey") && !s.contains("state"));
    }

    #[test]
    #[test]
    fn classifier_test_pass_vs_red_vs_build_fail() {
        // Pass: test command exits 0.
        let p = classify_tool_hit("bash", "{\"command\":\"cargo test\"}", "ok", false);
        assert_eq!(p, (true, "pass"));
        // TDD red: failing before any fix stays expected, never fail.
        let r = classify_tool_hit("bash", "{\"command\":\"cargo test red\"}", "new test failing", true);
        assert_eq!(r, (true, "expected"));
        // Plain failing test after fix attempts counts as fail.
        let f = classify_tool_hit("bash", "{\"command\":\"cargo test\"}", "1 failed", true);
        assert_eq!(f, (true, "fail"));
        // grep no-match is diagnostic, never a hard fail.
        let g = classify_tool_hit("grep", "{}", "no match found", true);
        assert_eq!(g, (false, "expected"));
        // Non-test failure counts against the episode.
        let e = classify_tool_hit("edit", "{}", "boom", true);
        assert_eq!(e, (false, "fail"));
    }

    #[test]
    fn bucket_table_matches_pinned_mapping() {
        use crate::upstream::ErrorClass;
        for c in [
            ErrorClass::Auth,
            ErrorClass::RateLimited,
            ErrorClass::Quota,
            ErrorClass::Connect,
            ErrorClass::Timeout,
            ErrorClass::Server,
            ErrorClass::Stream,
        ] {
            assert_eq!(bucket_for_class(c), "provider", "{c:?}");
        }
        assert_eq!(bucket_for_class(ErrorClass::ModelUnavailable), "model");
        assert_eq!(bucket_for_class(ErrorClass::BadRequest), "model");
    }

    #[test]
    fn escalated_requires_struggle_and_bump_or_higher_served() {
        assert!(!compute_escalated(false, Some("COMPLEX"), Some("MEDIUM"), Some("COMPLEX")));
        assert!(compute_escalated(true, Some("COMPLEX"), Some("MEDIUM"), Some("COMPLEX")));
        assert!(compute_escalated(true, None, Some("MEDIUM"), Some("COMPLEX")));
        assert!(!compute_escalated(true, None, Some("MEDIUM"), Some("MEDIUM")));
    }

    #[test]
    fn build_row_counts_buckets_and_actual_snapshot() {
        let mut book = PriceBook::new();
        book.load_per_token_map(
            "{\"prov/m1\":{\"input_cost_per_token\":0.000003,\"output_cost_per_token\":0.000015}}",
        )
        .unwrap();
        let cand = autorouter_core_impl::ModelRef {
            provider: "prov".to_string(),
            model: "m1".to_string(),
            variant: None,
            cost_per_1k: None,
        };
        let input = SettlementInput {
            now_ms: 1_700_000_000_000,
            request_id: "req-b1".to_string(),
            served: Some(cand.clone()),
            hypothetical: Some(cand.clone()),
            prompt_tokens: 10_000,
            completion_tokens: 2_000,
            send_failures: vec![
                send_failure_capture(
                    &cand,
                    &crate::upstream::UpstreamError::at(503, crate::upstream::ErrorClass::Server, "x"),
                ),
                send_failure_capture(
                    &cand,
                    &crate::upstream::UpstreamError::at(400, crate::upstream::ErrorClass::BadRequest, "x"),
                ),
            ],
            pre_step_last_ref: Some(cand.clone()),
            ..SettlementInput::default()
        };
        let row = build_decision_row(&input, &book);
        assert_eq!(row.provider_send_failures, Some(1));
        assert_eq!(row.model_send_failures, Some(1));
        assert_eq!(row.cache_warm, Some(1), "served == pre-step pin");
        assert_eq!(row.actual_basis.as_deref(), Some("api"));
        assert!(row.actual_cost.is_some());
        // Claude rows never snapshot actual (2026-12-23 37 recompute).
        let mut cl = input.clone();
        cl.is_claude = true;
        let crow = build_decision_row(&cl, &book);
        assert_eq!(crow.actual_cost, None);
        assert_eq!(crow.actual_basis, None);
    }

    #[test]
    fn settlement_row_carries_claude_usage_into_attempts_json() {
        let with_usage = SettlementInput {
            claude_usage: Some(json!({
                "list_cost_usd": 0.00183895,
                "utilization": 0.28,
                "resets_at_s": 1798621200
            })),
            ..row_input_for_test()
        };
        let row = build_decision_row(&with_usage, &PriceBook::default());
        let attempts: Value = serde_json::from_str(&row.attempts_json).unwrap();
        assert_eq!(attempts["claudeUsage"]["list_cost_usd"], json!(0.00183895));
        assert_eq!(attempts["claudeUsage"]["utilization"], json!(0.28));
        assert_eq!(attempts["claudeUsage"]["resets_at_s"], json!(1798621200));
        // No bridge evidence -> no key invented.
        let plain = build_decision_row(&row_input_for_test(), &PriceBook::default());
        let plain_attempts: Value = serde_json::from_str(&plain.attempts_json).unwrap();
        assert!(plain_attempts.get("claudeUsage").is_none(), "plain attempts: {plain_attempts}");
    }

    #[test]
    fn settlement_row_persists_share_weights_as_magnitude() {
        // Fixwave RED (Important #2): signed share weights persisted
        // into attempts_json must show magnitude — never negative.
        let input = SettlementInput {
            share: Some(json!({
                "shareWeights": {"go-acc/m0": -0.3, "openrouter/m0": 1.0},
                "shareFreeRefs": ["pb/m0#max"]
            })),
            ..row_input_for_test()
        };
        let row = build_decision_row(&input, &PriceBook::default());
        let attempts: Value = serde_json::from_str(&row.attempts_json).unwrap();
        assert_eq!(attempts["shareWeights"]["go-acc/m0"], json!(0.3));
        assert_eq!(attempts["shareWeights"]["openrouter/m0"], json!(1.0));
        assert_eq!(attempts["shareFreeRefs"], json!(["pb/m0#max"]));
    }

    #[test]
    fn primary_analysis_uses_prefix_hit_estimate() {
        let body1 = json!({
            "model": "Auto",
            "messages": [
                {"role":"system","content":"sys"},
                {"role":"user","content":"hello there"}
            ],
            "tools": [{"type":"function","function":{"name":"shell","parameters":{}}}]
        });
        let mut meta = SessionMeta::default();
        meta.record_usage(&body1, 500, 1_000);
        let mut body2 = body1.clone();
        body2["messages"].as_array_mut().unwrap().push(json!({"role":"assistant","content":"hi"}));
        body2["messages"].as_array_mut().unwrap().push(json!({"role":"user","content":"abcd"}));
        let ana = analyze_request(&body2, Some(&meta), &PurposePatterns::default(), 2_000);
        assert_eq!(ana.purpose, Purpose::Primary);
        // Prefix hit: 500 prior + "hi"(2c) + "abcd"(4c) -> ceil(6/4)=2 -> 502.
        assert_eq!(ana.estimated_input_tokens, 502);
        assert_eq!(ana.tier_ctx.ask, "abcd");
        assert!(should_turn_settle("stop", false));
        assert!(!should_turn_settle("tool_calls", false));
        assert!(!should_turn_settle("stop", true));
    }

    // -- B47: judge once per user turn at the boundary only -------------------

    fn judged_body(ask: &str) -> Value {
        json!({
            "model": "Auto",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": ask}
            ],
            "tools": [{"type": "function", "function": {"name": "shell", "parameters": {}}}]
        })
    }

    fn boundary_ana(body: &Value, prior: Option<&SessionMeta>) -> RequestAnalysis {
        analyze_request(body, prior, &PurposePatterns::default(), 2_000)
    }

    #[test]
    fn judge_runs_once_per_new_user_input_at_boundary() {
        let patterns = PurposePatterns::default();
        // Turn-1 ask classifies Primary; unjudged so far -> judge.
        let body1 = judged_body("please plan this migration carefully");
        let ana1 = analyze_request(&body1, None, &patterns, 2_000);
        assert_eq!(ana1.purpose, Purpose::Primary);
        assert!(needs_judge_at_boundary(&body1, &ana1, None));

        let mut meta = SessionMeta::default();
        meta.note_judged(&ask_hash(&ana1));

        // Retry of the same turn (identical body) -> already judged.
        let ana_retry = analyze_request(&body1, Some(&meta), &patterns, 2_000);
        assert!(!needs_judge_at_boundary(&body1, &ana_retry, Some(&meta)));

        // Tool-loop continuation of the same turn -> never judge mid-activity.
        let loop_body = tool_loop_body("ok output");
        let ana_loop = analyze_request(&loop_body, Some(&meta), &patterns, 2_000);
        assert_eq!(ana_loop.purpose, Purpose::ToolLoop);
        assert!(!needs_judge_at_boundary(&loop_body, &ana_loop, Some(&meta)));

        // New user input at the boundary -> judge again.
        let body2 = judged_body("now write the migration and run the tests");
        let ana2 = analyze_request(&body2, Some(&meta), &patterns, 2_000);
        assert!(needs_judge_at_boundary(&body2, &ana2, Some(&meta)));

        // Null-text messages (Responses shape) are harness noise, not turns:
        // latest non-system message has no role/text -> no judge.
        let noise = json!({
            "model": "Auto",
            "input": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "please plan this migration carefully"},
                {"type": "function_call_output", "call_id": "c1", "output": "done"}
            ],
            "tools": [{"type": "function", "name": "shell", "parameters": {}}]
        });
        let ana_noise = analyze_request(&noise, Some(&meta), &patterns, 2_000);
        assert!(!needs_judge_at_boundary(&noise, &ana_noise, Some(&meta)));

        // OpenCode synthetic user-role reminders must not count as new input:
        // sanitized ask unchanged -> already judged.
        let synthetic = {
            let mut b = judged_body("please plan this migration carefully");
            b["messages"].as_array_mut().unwrap().push(json!({
                "role": "user",
                "content": "<system-reminder>Today's date is 2026-12-23.</system-reminder>"
            }));
            b
        };
        let ana_syn = analyze_request(&synthetic, Some(&meta), &patterns, 2_000);
        assert_eq!(ask_hash(&ana_syn), ask_hash(&ana1));
        assert!(!needs_judge_at_boundary(&synthetic, &ana_syn, Some(&meta)));
    }

    #[test]
    fn screening_skips_judge_on_confident_heuristic_only() {
        let patterns = PurposePatterns::default();

        // Confident Simple: short what-is ask, token count below the band.
        let simple = judged_body("what is thecapital");
        let ana_simple = analyze_request(&simple, None, &patterns, 2_000);
        assert_eq!(ana_simple.purpose, Purpose::Primary);
        assert!(!needs_judge_at_boundary(&simple, &ana_simple, None),
            "confident simple ask must skip the judge");

        // Ambiguous mid-size ask: only the judge can place it.
        let medium = judged_body("look at this code and tell me what to change next");
        let ana_medium = analyze_request(&medium, None, &patterns, 2_000);
        assert_eq!(ana_medium.purpose, Purpose::Primary);
        assert!(needs_judge_at_boundary(&medium, &ana_medium, None),
            "ambiguous ask must be judged");

        // Explicit escalate reasoning: core keyword override is certain.
        let esc = judged_body("escalate reasoning on this proof");
        let ana_esc = analyze_request(&esc, None, &patterns, 2_000);
        assert!(!needs_judge_at_boundary(&esc, &ana_esc, None),
            "escalate-reasoning keyword must skip the judge");

    // C2: a warm SIMPLE pin must not swallow an explicit escalation —
    // with the pin tier supplied the ask reaches the judge, which can
    // move tiers. Cold (no pin) keeps the skip above; an
    // already-REASONING pin is at the ceiling and keeps it too.
    assert!(needs_judge_with_pin(&esc, &ana_esc, None, Some("SIMPLE")),
        "C2: escalated ask on a warm SIMPLE pin must reach the judge");
    assert!(!needs_judge_with_pin(&esc, &ana_esc, None, Some("REASONING")),
        "escalated ask at the REASONING pin ceiling still skips judge");

        // Title/compaction/tool-loop are never judged (pattern hits).
        assert_eq!(classify_purpose(&tool_loop_body("ok")), Purpose::ToolLoop);
    }

    #[test]
    fn judge_screen_uses_ask_tokens_not_session_total() {
        // I2: a long session (prior 50k prompt tokens) with a short
        // ambiguous new ask must still reach the judge; the 8k screen
        // applies to the ask alone, never the whole-body estimate.
        let patterns = PurposePatterns::default();
        let prior_body = judged_body("earlier work in this long session");
        let mut meta = SessionMeta::default();
        meta.record_usage(&prior_body, 50_000, 1_000);
        let body = json!({
            "model": "Auto",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "earlier work in this long session"},
                {"role": "assistant", "content": "done"},
                {"role": "user", "content": "look at this code and tell me what to change next"}
            ],
            "tools": [{"type": "function", "function": {"name": "shell", "parameters": {}}}]
        });
        let ana = analyze_request(&body, Some(&meta), &patterns, 2_000);
        assert!(ana.estimated_input_tokens > 8_000, "session total over screen: {}", ana.estimated_input_tokens);
        assert!(needs_judge_at_boundary(&body, &ana, Some(&meta)),
            "short new ask must be judged despite 50k prior session tokens");

        // A genuinely over-8k-token ask still skips the judge.
        let long_ask = "x".repeat(36_000);
        let big = judged_body(&long_ask);
        let ana_big = analyze_request(&big, None, &patterns, 2_000);
        assert_eq!(ana_big.purpose, Purpose::Primary);
        assert!(!needs_judge_at_boundary(&big, &ana_big, None),
            "9k-token ask must skip the judge");

    // C2: a >8k-token ask on a warm SIMPLE pin reaches the judge too
    // (scale no longer masquerades as a confident SIMPLE pin hold).
    assert!(needs_judge_with_pin(&big, &ana_big, None, Some("SIMPLE")),
        "C2: >8k ask on a warm SIMPLE pin must reach the judge");
    // Ordinary short turns on a warm pin still hold (no judge call).
    let short = judged_body("what is the capital");
    let ana_short = analyze_request(&short, None, &patterns, 2_000);
    assert!(!needs_judge_with_pin(&short, &ana_short, None, Some("SIMPLE")),
        "ordinary short ask on a warm pin must still skip the judge");
    }

    #[test]
    fn c1_judged_complex_walk_heads_complex_ladder() {
        use crate::upstream::Candidate;
        let mr = |p: &str, m: &str| autorouter_core_impl::ModelRef {
            provider: p.into(),
            model: m.into(),
            variant: None,
            cost_per_1k: None,
        };
        let ladder_cfg: RouterCfg = parse_auto_config(&json!({
            "auto": { "tiers": {
                "SIMPLE": [{"provider":"p","model":"s0"}],
                "MEDIUM": [{"provider":"p","model":"m0"}],
                "COMPLEX": [{"provider":"p","model":"c0"},{"provider":"p","model":"c1"}],
                "REASONING": [{"provider":"p","model":"r0"}]
            }}
        }))
        .default_router;
        let flat = || -> Vec<Candidate> {
            ["s0", "m0", "c0", "c1", "r0"]
                .iter()
                .map(|m| Candidate::new(mr("p", m)))
                .collect()
        };
        // C1: COMPLEX verdict, brain picked c1. If c1 errors/cools,
        // the walk must serve COMPLEX sibling c0 next — never the
        // flattened SIMPLE head s0.
        let reordered = reorder_for_judged_tier(flat(), &ladder_cfg, Some("COMPLEX"), Some(mr("p", "c1")));
        let models: Vec<&str> = reordered.iter().map(|c| c.r.model.as_str()).collect();
        assert_eq!(models, vec!["c1", "c0", "s0", "m0", "r0"],
            "C1: judged COMPLEX walk heads the COMPLEX ladder, then the rest");
        // Unjudged walk unchanged: head first, flattened order kept.
        let unjudged = reorder_for_judged_tier(flat(), &ladder_cfg, None, Some(mr("p", "s0")));
        let models_u: Vec<&str> = unjudged.iter().map(|c| c.r.model.as_str()).collect();
        assert_eq!(models_u, vec!["s0", "m0", "c0", "c1", "r0"],
            "unjudged walk keeps flattened order");
    }

    #[test]
    fn maximum_label_resolves_to_reasoning() {
        // M1: the GUI displays REASONING as "Maximum"; the label must
        // resolve through the owned seams, not be silently rejected.
        assert_eq!(canonical_tier_name(Some("Maximum")), Some("REASONING".to_string()));
        assert_eq!(canonical_tier_name(Some("maximum")), Some("REASONING".to_string()));
        let body = judged_body("please plan migration carefully");
        let ana = boundary_ana(&body, None);
        let pv = pinned_verdict(&body, &ana, Some("Maximum"), None);
        assert_eq!(pv.map(|v| v.tier), Some(Some(Tier::Reasoning)),
            "M1: pinned_verdict must accept the displayed Maximum label");
    }

    #[test]
    fn struggle_bump_and_nudge_at_boundary() {
        let cfg_on = json!({"duskrouter": {}});
        let cfg_off = json!({"duskrouter": {"struggleNudge": false}});
        let patterns = PurposePatterns::default();

        // Failed tool results in history count as evidence at the boundary.
        let body = json!({
            "model": "Auto",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "fix the build"},
                {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"x\"}"}}]},
                {"role": "tool", "tool_call_id": "c1", "name": "shell", "content": "exited with code 1\nboom trace"},
                {"role": "user", "content": "try again please"}
            ],
            "tools": [{"type": "function", "function": {"name": "shell", "parameters": {}}}]
        });
        let ana = analyze_request(&body, None, &patterns, 2_000);
        assert!(!ana.evidence.is_empty(), "failed tool evidence at boundary: {ana:?}");

        let server_medium = |noul: f64| TierVerdict {
            tier: Some(Tier::Medium),
            choice: Some("MEDIUM".to_string()),
            probs: Some([0.1, 0.8, 0.05, 0.05]),
            noul,
            from_server: true,
            source: JevSource::Server,
            latency_ms: 1,
            error: None,
        };

        // Struggle at/above the gate: tier bumped one level, note present.
        let mut v = server_medium(0.6);
        let note = apply_struggle_bump(&mut v, &ana, &cfg_on, None).expect("note at gate");
        assert_eq!(v.tier, Some(Tier::Complex), "struggle bumps tier one level");
        assert_eq!(v.choice.as_deref(), Some("COMPLEX"));
        assert!(note.contains("struggling"), "note: {note}");

        // Config off: tier still bumped, no note.
        let mut v = server_medium(0.9);
        let note = apply_struggle_bump(&mut v, &ana, &cfg_off, None);
        assert_eq!(v.tier, Some(Tier::Complex));
        assert!(note.is_none(), "struggleNudge=false must suppress the note");

        // Clean verdict: no bump, no note. Heuristic verdict: never bumped.
        let mut v = server_medium(0.2);
        assert!(apply_struggle_bump(&mut v, &ana, &cfg_on, None).is_none());
        assert_eq!(v.tier, Some(Tier::Medium));
        let mut h = heuristic_verdict();
        h.noul = 0.9;
        assert!(apply_struggle_bump(&mut h, &ana, &cfg_on, None).is_none());
        assert_eq!(h.tier, Some(Tier::Medium), "heuristic verdicts are never bumped");

        // Reasoning is capped: no tier above Maximum to bump into.
        let mut v = server_medium(0.9);
        v.tier = Some(Tier::Reasoning);
        v.choice = Some("REASONING".to_string());
        let note = apply_struggle_bump(&mut v, &ana, &cfg_on, None).expect("note still issued");
        assert_eq!(v.tier, Some(Tier::Reasoning));
        assert!(note.contains("struggling"));

        // No failed evidence in the body: no bump even with a high noul.
        let clean = boundary_ana(&judged_body("look at this code and tell me what to change next"), None);
        let mut v = server_medium(0.9);
        assert!(apply_struggle_bump(&mut v, &clean, &cfg_on, None).is_none());
        assert_eq!(v.tier, Some(Tier::Medium));
    }

    #[test]
    fn struggle_bump_uses_configured_threshold_not_hardcoded_half() {
        // One threshold source: the configured struggleThreshold
        // (calibrated 0.35 kept as-is per fidelity audit), never the
        // old hardcoded 0.5. Wiring proof uses extreme config values
        // only; no calibrated value is changed here.
        let body = json!({
            "model": "Auto",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "fix the build"},
                {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"x\"}"}}]},
                {"role": "tool", "tool_call_id": "c1", "name": "shell", "content": "exited with code 1\nboom trace"},
                {"role": "user", "content": "try again please"}
            ],
            "tools": [{"type": "function", "function": {"name": "shell", "parameters": {}}}]
        });
        let ana = analyze_request(&body, None, &PurposePatterns::default(), 2_000);
        assert!(!ana.evidence.is_empty());
        let server_medium = |noul: f64| TierVerdict {
tier: Some(Tier::Medium),
            probs: Some([0.1, 0.8, 0.05, 0.05]),
            noul,
            from_server: true,
            source: JevSource::Server,
            latency_ms: 1,
            error: None,
            choice: Some("MEDIUM".to_string()),
        };
        // Configured 0.9: 0.88 does not bump (wiring proof only).
        let cfg_09 = json!({"auto": {"struggleThreshold": 0.9}, "duskrouter": {}});
        let mut v = server_medium(0.88);
        assert!(apply_struggle_bump(&mut v, &ana, &cfg_09, None).is_none());
        assert_eq!(v.tier, Some(Tier::Medium), "configured threshold must gate the bump");
        let mut v = server_medium(0.9);
        assert!(apply_struggle_bump(&mut v, &ana, &cfg_09, None).is_some());
        assert_eq!(v.tier, Some(Tier::Complex));
        // Calibrated configured 0.35 (unchanged): 0.4 bumps.
        let cfg_035 = json!({"auto": {"struggleThreshold": 0.35}, "duskrouter": {}});
        let mut v = server_medium(0.4);
        assert!(apply_struggle_bump(&mut v, &ana, &cfg_035, None).is_some(),
            "calibrated 0.35 configured value must gate (was hardcoded 0.5: 0.4 never bumped)");
        assert_eq!(v.tier, Some(Tier::Complex));
        // No configured key: core DEFAULT_STRUGGLE_THRESHOLD decides.
        let cfg_default = json!({"duskrouter": {}});
        let mut v = server_medium(autorouter_core_impl::struggle::DEFAULT_STRUGGLE_THRESHOLD);
        assert!(apply_struggle_bump(&mut v, &ana, &cfg_default, None).is_some(),
            "default must equal core DEFAULT_STRUGGLE_THRESHOLD");
        let _ = Tier::Medium;
    }

    #[test]
    fn not_clean_previous_turn_forces_rejudge_and_floors_next_tier() {
        // Item 2: identical ask re-judges after a not-clean close.
        // Item 1: the floor verdict is one tier above the pin, needs
        // no Jev, and respects the REASONING cap / clean reset.
        let patterns = PurposePatterns::default();
        let body = judged_body("look at this code and tell me what to change next");
        let ana = boundary_ana(&body, None);
        let mut meta = SessionMeta::default();
        meta.note_judged(&ask_hash(&ana));
        // Clean predecessor: same ask stays gate-held (no re-judge).
        assert!(!needs_judge_at_boundary(&body, &ana, Some(&meta)),
            "clean predecessor keeps the hash gate");
        let held = pinned_verdict(&body, &ana, Some("MEDIUM"), Some(&meta))
            .expect("pinned verdict for a judged-skip boundary");
        assert_eq!(held.tier, Some(Tier::Medium),
            "no floor after a clean/unknown predecessor");
        // Not-clean predecessor (objective test fail): re-judge even
        // on the identical ask hash, and floor = pin + 1.
        meta.record_previous_outcome(false);
        assert!(needs_judge_at_boundary(&body, &ana, Some(&meta)),
            "not-clean predecessor must re-judge the identical ask (hash gate bypass)");
        let pv = pinned_verdict(&body, &ana, Some("MEDIUM"), Some(&meta))
            .expect("not-clean floor verdict without Jev");
        assert_eq!(pv.tier, Some(Tier::Complex), "floor is pin + 1 tier");
        assert_eq!(pv.choice.as_deref(), Some("COMPLEX"));
        // Cap: REASONING pin cannot go higher.
        let capped = pinned_verdict(&body, &ana, Some("REASONING"), Some(&meta)).expect("capped floor");
        assert_eq!(capped.tier, Some(Tier::Reasoning), "floor respects the REASONING cap");
        // Clean predecessor clears the floor AND the re-judge.
        meta.record_previous_outcome(true);
        let clean_held = pinned_verdict(&body, &ana, Some("MEDIUM"), Some(&meta))
            .expect("pinned verdict after clean predecessor");
        assert_eq!(clean_held.tier, Some(Tier::Medium),
            "clean predecessor must not floor a new unrelated ask");
        assert!(!needs_judge_at_boundary(&body, &ana, Some(&meta)),
            "clean predecessor keeps the hash gate");
    }

    #[test]
    fn claude_code_headers_key_session_and_mark_children() {
        let mut headers = HeaderMap::new();
        headers.insert("x-claude-code-session-id", "cc_ses_1".parse().unwrap());
        let ctx = SessionContext::from_headers(&headers, "auto".into(), RouterCfg::default());
        assert_eq!(ctx.session_id.as_deref(), Some("cc_ses_1"),
            "Claude Code session header keys the persistent session when OpenCode header absent");
        assert!(!ctx.is_child);
        // Agent id => child session; parent agent id => parent identity.
        headers.insert("x-claude-code-agent-id", "agent_7".parse().unwrap());
        let ctx = SessionContext::from_headers(&headers, "auto".into(), RouterCfg::default());
        assert!(ctx.is_child, "agent-id request is a child session");
        assert_eq!(ctx.session_id.as_deref(), Some("cc_ses_1"));
        headers.insert("x-claude-code-parent-agent-id", "agent_root".parse().unwrap());
        let ctx = SessionContext::from_headers(&headers, "auto".into(), RouterCfg::default());
        assert!(ctx.is_child);
        assert_eq!(ctx.parent_session_id.as_deref(), Some("agent_root"));
        // OpenCode header still wins when both present.
        headers.insert("x-opencode-session-id", "ses_oc_1".parse().unwrap());
        let ctx = SessionContext::from_headers(&headers, "auto".into(), RouterCfg::default());
        assert_eq!(ctx.session_id.as_deref(), Some("ses_oc_1"), "OpenCode header takes precedence");
    }

    #[test]
    fn judge_succeeded_requires_server_tier() {
        let mut v = heuristic_verdict();
        v.tier = Some(Tier::Medium);
        assert!(!judge_succeeded(&v), "heuristic fallback is not a judgment");
        v.source = JevSource::Server;
        assert!(judge_succeeded(&v));
        v.source = JevSource::Coalesced;
        assert!(judge_succeeded(&v));
        v.tier = None;
        assert!(!judge_succeeded(&v));
        let mut d = heuristic_verdict();
        d.source = JevSource::Disabled;
        d.tier = None;
        assert!(!judge_succeeded(&d));
    }

    #[test]
    fn append_system_note_lands_on_system_text_only() {
        // OpenAI chat: system field absent, system message present.
        let mut body = json!({
            "model": "Auto",
            "messages": [
                {"role": "system", "content": "You are helpful."},
                {"role": "user", "content": "hi"}
            ]
        });
        append_system_note(&mut body, "DuskRouter: note one.");
        assert_eq!(
            body["messages"][0]["content"].as_str().unwrap(),
            "You are helpful.\nDuskRouter: note one."
        );

        // Anthropic: top-level system string.
        let mut body = json!({
            "model": "Auto",
            "system": "Be concise.",
            "messages": [{"role": "user", "content": "hi"}]
        });
        append_system_note(&mut body, "DuskRouter: note two.");
        assert_eq!(body["system"].as_str().unwrap(), "Be concise.\nDuskRouter: note two.");

        // No system anywhere: a system message is created at the head.
        let mut body = json!({
            "model": "Auto",
            "messages": [{"role": "user", "content": "hi"}]
        });
        append_system_note(&mut body, "DuskRouter: note three.");
        assert_eq!(body["messages"][0]["role"], json!("user"));
        let sys = body["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(sys["role"], "system");
        assert_eq!(sys["content"].as_str().unwrap(), "DuskRouter: note three.");
    }

    // -- Slice 2 (FR3-G5/G3-adjacent): coarse task-type map + objective clean --
    fn names(v: &[&str]) -> Vec<String> { v.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn coarse_task_type_priority_edit_over_test_over_explore() {
        assert_eq!(coarse_task_type(&names(&["edit", "bash"])), "edit");
        assert_eq!(coarse_task_type(&names(&["write", "grep"])), "edit");
        assert_eq!(coarse_task_type(&names(&["bash", "read"])), "test");
        assert_eq!(coarse_task_type(&names(&["grep", "read"])), "explore");
        assert_eq!(coarse_task_type(&names(&["read"])), "explore");
        assert_eq!(coarse_task_type(&names(&[])), "explain");
        // Web search names no file tool family: explain (no grep/find).
        assert_eq!(coarse_task_type(&names(&["webfetch"])), "explain");
    }

    #[test]
    fn analyze_threads_task_type_from_tool_hits() {
        let body = json!({
            "model": "Auto",
            "messages": [
                {"role": "user", "content": "fix the bug and run tests"},
                {"role": "assistant", "tool_calls": [{"id": "c1", "function": {"name": "edit", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "done"}
            ]
        });
        let ana = analyze_request(&body, None, &PurposePatterns::default(), 2_000);
        assert_eq!(ana.task_type, "edit");
    }

    #[test]
    fn objective_clean_is_end_state_not_first_try() {
        // fail then fixed: last test passes -> clean despite earlier failures.
        assert_eq!(derive_clean("pass", 3, true, 0, 0), (Some(1), "objective"));
        // unresolved end-state test failure -> not clean.
        assert_eq!(derive_clean("fail", 1, true, 0, 0), (Some(0), "objective"));
        // interrupted/errored end -> not clean even if a test passed earlier.
        assert_eq!(derive_clean("pass", 0, false, 0, 0), (Some(0), "objective"));
        // no test ever ran, no failure signal -> unknown basis (judge territory).
        assert_eq!(derive_clean("none", 0, true, 0, 0), (None, "unknown"));
        // provider-only send failures, serving completed, no test evidence -> unknown.
        assert_eq!(derive_clean("none", 0, true, 0, 2), (None, "unknown"));
        // model-rejected send + errored end -> not clean (objective).
        assert_eq!(derive_clean("none", 0, false, 1, 0), (Some(0), "objective"));
    }

    #[test]
    fn judged_clean_only_confident_extremes() {
        // Calibration (judge-calibration-report.md): combined >=0.90
        // clean, <=0.30 not clean, middle unknown (x100 rollup scale).
        assert_eq!(JUDGED_CLEAN_MIN_SCORE, 90);
        assert_eq!(JUDGED_NOT_CLEAN_MAX_SCORE, 30);
        assert_eq!(derive_clean_from_judge(Some(95)), (Some(1), "judged"));
        assert_eq!(derive_clean_from_judge(Some(90)), (Some(1), "judged"));
        assert_eq!(derive_clean_from_judge(Some(50)), (None, "unknown"));
        assert_eq!(derive_clean_from_judge(Some(30)), (Some(0), "judged"));
        assert_eq!(derive_clean_from_judge(Some(10)), (Some(0), "judged"));
        assert_eq!(derive_clean_from_judge(None), (None, "unknown"));
    }
}
