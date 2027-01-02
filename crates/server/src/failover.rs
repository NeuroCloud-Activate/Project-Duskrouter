//! Plan Task 17: Failover walker - attempts, cooldowns, never-cool-last-alive.
//!
//! One retry budget per request (`max_attempts` sends total, config
//! `duskrouter.maxFailoverAttempts` default 4, range 1..=7). Cooldowns
//! are keyed by brain `ref_key` JSON. Provider-stated resets (decisions
//! §25 precedence chain, parsed in `upstream::stated_reset_seconds`)
//! are honored to the second and always recorded, even on the last
//! candidate; guessed/error-class cooldowns (240 s default, §19) never
//! cool the last alive fitting candidate (§7.7 T33 snapshot guard).
//! Context-overflow failures skip the candidate for this request only
//! and never cool (§7.8). Live failures also go through the brain's
//! `model_error` -> `cooldown_and_recover`; Shadow walks this engine
//! map only (core shadow `model_error` is a routing no-op).

use std::collections::BTreeMap;

use autorouter_core_impl::machine::{Action, State};
use autorouter_core_impl::config::Config;
use autorouter_core_impl::ModelRef;
use serde_json::Value;

use crate::adapter::{ref_key_of, CoreAdapter, ShareTracker};
use crate::pipeline::SessionContext;
use crate::upstream::{Candidate, ErrorClass, UpstreamError};

/// Default per-request send budget (spec §7.7).
pub const DEFAULT_MAX_ATTEMPTS: u32 = 4;
/// No-signal error-class cooldown (spec §7.7/§19): 240 s. Provider-
/// stated resets replace it to the second (decisions §25); 240 s is
/// never applied when a stated reset exists for a limit failure.
pub const DEFAULT_COOLDOWN_MS: u64 = 240_000;
/// Sole/last-alive candidate failing (issue 20): cool briefly so the next
/// request skips the dead path instead of paying a full failing round-trip.
pub const SOLE_ALIVE_COOLDOWN_MS: u64 = 5_000;
/// Local-model lane cap rejection (issue 12): short cooldown so the next
/// request skips a saturated lane quickly (NOT the 240 s failover default).
pub const LANE_CAP_COOLDOWN_MS: u64 = 5_000;
/// Retired/unknown model (ModelUnavailable + retired wording): tracked
/// per exact ref only (never the connection/account), cooled ~1 h so
/// a dead ladder head is not retried every request while a wrong cool
/// self-heals within the hour (there is no clear path for it).
pub const RETIRED_MODEL_COOLDOWN_MS: u64 = 3600_000;
/// A stated reset longer than this (5 min) marks a real allowance
/// window, not a burst throttle: a limit failure carrying it benches
/// the whole Go account even without allowance wording.
pub const LONG_RESET_ACCOUNT_BENCH_S: u64 = 300;

/// Provider guardrail bench window (user requirement 2026-12-26):
/// when a provider's safeguard refuses the task ("I'm sorry, but I
/// can't help with that", "the task cannot continue", content-policy
/// blocks), the refusal follows the provider, not the model — every
/// model behind that connection would refuse the same way. Bench
/// the whole provider for a bounded window so the walk escalates to
/// a same-tier candidate on a different provider instead of another
/// model behind the same safeguard. Bounded like the 240 s default:
/// a fresh request after the window may try the provider again.
pub const PROVIDER_GUARDRAIL_COOLDOWN_MS: u64 = DEFAULT_COOLDOWN_MS;

/// Upstream wording that a model cannot accept this request's
/// content (image/document/audio/video input). These never bench:
/// the model is healthy for text requests; it just cannot take this
/// payload, so the walk retries the next capable candidate.
pub const MODALITY_REJECTION_MARKERS: &[&str] = &[
    "does not support image",
    "does not support images",
    "image input is not supported",
    "image not supported",
    "vision is not supported",
    "does not support video",
    "video input is not supported",
    "does not support audio",
    "audio input is not supported",
    "audio not supported",
    "does not support document",
    "document input is not supported",
    "does not support file",
    "file input is not supported",
    "invalid part type: file",
    "invalid part type: image",
    "invalid part type: audio",
    "invalid part type: video",
    "unsupported image",
    "unsupported video",
    "unsupported audio",
    "unsupported document",
    "unsupported modality",
    "unsupported content type",
    "does not accept image",
    "does not accept document",
    "does not accept file",
    "cannot accept image",
    "cannot accept document",
    "cannot process image",
    "cannot process document",
    "cannot process file",
    "vision is required",
    "image input required",
];

/// True when `err` is an upstream modality/content rejection: the
/// walk retries the next candidate for this request only, and the
/// model is never cooled for other requests.
pub fn is_modality_rejection(err: &UpstreamError) -> bool {
    let m = err.message.to_lowercase();
    // minimax-style content refusal with no modality wording: an
    // explicit "Unavailable"-without-reading answer on a multimodal
    // request cannot be told apart by text alone, so it is NOT
    // matched here — the listing/probe data skips such models up
    // front instead (see catalog capability fill + probes).
    MODALITY_REJECTION_MARKERS.iter().any(|p| m.contains(p))
}

/// Kinds a content rejection actually names (item 4): the error
/// text must name the kind. An unnamed marker ("unsupported
/// modality") names nothing: when several kinds were carried it
/// records nothing; a single-kind request still records that kind.
pub fn rejected_modalities(
    err: &UpstreamError,
    req: &crate::context_fit::ModalityReq,
) -> Vec<crate::context_fit::Modality> {
    use crate::context_fit::Modality;
    if !is_modality_rejection(err) {
        return Vec::new();
    }
    let m = err.message.to_lowercase();
    let names = |kind: Modality, words: &[&str]| -> bool {
        if words.iter().any(|w| m.contains(w)) {
            return true;
        }
        // Generic "unsupported modality/content" with a single-kind
        // request attributes to that kind only.
        req.modalities() == [kind]
            && (m.contains("unsupported modality") || m.contains("unsupported content type"))
    };
    let mut out = Vec::new();
    if req.has_image && names(Modality::Image, &["image", "vision"]) {
        out.push(Modality::Image);
    }
    if req.has_document
        && names(Modality::Document, &["document", "file", "pdf"])
    {
        out.push(Modality::Document);
    }
    if req.has_audio && names(Modality::Audio, &["audio"]) {
        out.push(Modality::Audio);
    }
    if req.has_video && names(Modality::Video, &["video"]) {
        out.push(Modality::Video);
    }
    out
}

/// Wording that clearly indicates a provider safeguard refusal: the
/// provider itself declined the task for policy/safety reasons
/// ("I'm sorry, but I can't help with that", "the task cannot
/// continue", content-policy / safety-classifier blocks). These are
/// tied to the provider's safeguards, not the individual model, so
/// the walk escalates to another provider (see
/// [`FailoverWalk::apply_failure`]'s guardrail arm). Conservative by
/// design: only these unambiguous shapes match — modality
/// rejections ([`is_modality_rejection`], checked first by callers)
/// and generic 5xx/transient errors never classify here, and
/// ambiguous text stays on the normal error path.
pub const PROVIDER_GUARDRAIL_MARKERS: &[&str] = &[
    "content_policy_violation",
    "content policy violation",
    "content_policy",
    "content filter",
    "content_filter",
    "safety classifier",
    "safety policy",
    "usage policy",
    "cannot continue",
    "can't continue",
    "can not continue",
    "task cannot continue",
    "unable to continue with this",
    "i can't help with that",
    "i cannot help with that",
    "i can't assist with that",
    "i cannot assist with that",
    "i'm sorry, but i can't",
    "i'm sorry, but i cannot",
    "i am sorry, but i can't",
    "i am sorry, but i cannot",
    "i'm unable to help",
    "i am unable to help",
    "i'm unable to assist",
    "i am unable to assist",
    "refuse to comply",
    "request was refused",
    "request blocked by",
    "safeguard",
];

/// True when `err` is a provider safeguard refusal (see
/// [`PROVIDER_GUARDRAIL_MARKERS`]): the walk must escalate to a
/// different provider, same tier first.
pub fn is_provider_guardrail_rejection(err: &UpstreamError) -> bool {
    // Modality rejections are per-model capability gaps, never
    // provider safeguards (checked first, like every other caller).
    if is_modality_rejection(err) {
        return false;
    }
    let m = err.message.to_lowercase();
    PROVIDER_GUARDRAIL_MARKERS.iter().any(|p| m.contains(p))
}

/// Bridge local-setup/gate failures (wave-2 ACP: harness unavailable /
/// spawn / initialize / new_session setup, gate queue/hold timeouts):
/// the model is healthy; the ladder may move on, but the Claude model
/// must never be cooled. Legacy harness-secret strings are no longer
/// recognized (removed with the harnesses).
pub fn is_bridge_setup_failure(err: &UpstreamError) -> bool {
    let m = err.message.to_lowercase();
    m.contains("acp harness setup failed")
        || m.contains("acp harness unavailable")
        || m.contains("bridge gate queue")
        || m.contains("bridge gate hold")
        || m.contains("bridge gate closed")
}

/// MissingSessionID / entitlement / training-data-gate failures are
/// account faults, not model faults: the model is healthy, the
/// caller's identity, plan, or account console setting is wrong, so
/// cooling the ref would only punish the next caller. Never cool
/// (the graph may still walk on to a sibling account). Statement
/// order matters: these win over status, exactly like
/// `classify_connection_error`.
pub fn is_session_entitlement_failure(err: &UpstreamError) -> bool {
    let m = err.message.to_lowercase();
    m.contains("missingsessionid")
        || m.contains("missing x-opencode-session")
        || m.contains("entitlementerror")
        || m.contains("entitlement_error")
        || crate::upstream::is_training_data_gate(&err.message)
}

/// Request-shaped bridge failures: one malformed tool reply (or one
/// harness 4xx/5xx answering that one request) must not take Claude
/// away for every other request. Real rate/usage limits still cool.
/// Only applies to the bridge target itself — ordinary providers keep
/// the 240 s error-class cooldown (spec 7.7/19).
pub fn is_bridge_request_failure(err: &UpstreamError, target: &ModelRef) -> bool {
    if !crate::upstream::is_bridge_target_ref(target.provider.as_str()) {
        return false;
    }
    if matches!(err.class, ErrorClass::RateLimited | ErrorClass::Quota) {
        return false;
    }
    if matches!(err.class, ErrorClass::Server) {
        // A harness 5xx is still one request's failure (e.g. the bridge
        // child dying on a malformed tool reply); it never cools Claude
        // for every other request.
        return true;
    }
    if FailoverWalk::is_context_overflow(err) {
        return true;
    }
    match err.status {
        Some(400) | Some(401) | Some(403) | Some(404) | Some(408) | Some(413) | Some(422) => {
            matches!(err.class, ErrorClass::BadRequest)
        }
        _ => matches!(
            err.class,
            ErrorClass::Timeout | ErrorClass::Stream | ErrorClass::Connect
        ),
    }
}


/// True when a ModelUnavailable failure is a retired/unknown model
/// (long cooldown), as opposed to a transient unavailable.
pub fn is_retired_model_failure(err: &UpstreamError) -> bool {
    err.class == ErrorClass::ModelUnavailable
        && crate::upstream::is_retired_model_message(&err.message)
}

/// Consecutive never-cool failures (session/entitlement, bridge
/// request-shaped/setup) that cool a target briefly instead of
/// retrying it forever (item 4).
pub const NEVER_COOL_STREAK_LIMIT: u32 = 3;

/// Public read-only cooldown view for the GUI/allowance doc
/// (`FailoverWalk::snapshot`): one entry per active cooldown/bench.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CooldownEntry {
    /// "model" or "provider".
    pub scope: String,
    /// Model ref (`conn/model#variant`) for model scope, provider id for
    /// provider scope.
    #[serde(rename = "ref")]
    pub ref_: String,
    pub until_ms: u64,
    pub reason: String,
}

/// Ordered-walk state: send budget plus the engine cooldown map
/// (`ref_key` -> until epoch ms), merged into `State.cooldowns`
/// (max) before each brain `run_step`.
#[derive(Debug, Clone)]
pub struct FailoverWalk {
    pub max_attempts: u32,
    cooldowns: BTreeMap<String, u64>,
    /// Every ref ever observed/cooled, keyed by `ref_key_of` (issue 20:
    /// lets provider-level benches publish floors for sibling refs).
    known_refs: BTreeMap<String, ModelRef>,
    /// Consecutive never-cool failure streak per ref key (item 4);
    /// a success resets its target's streak.
    never_cool_streak: BTreeMap<String, u32>,
    /// Go connection ids (item 2 account benching), refreshed by
    /// `sync_config` from the merged config per request.
    go_providers: std::collections::HashSet<String>,
    /// Account -> bench-until epoch ms (item 2).
    account_benched_until: BTreeMap<String, u64>,
    /// Provider -> bench-until epoch ms for guardrail refusals
    /// (2026-12-26): a provider safeguard refusal benches every
    /// model behind that provider/connection for a bounded window,
    /// distinct from per-model cooldowns and from the Go account
    /// bench above (which is gated on Go ids; this one applies to
    /// any provider, e.g. `claude-bridge`).
    provider_guardrail_benched_until: BTreeMap<String, u64>,
}

impl Default for FailoverWalk {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_ATTEMPTS)
    }
}

impl FailoverWalk {
    pub fn new(max_attempts: u32) -> Self {
        Self {
            max_attempts: max_attempts.clamp(1, 7),
            cooldowns: BTreeMap::new(),
            known_refs: BTreeMap::new(),
            never_cool_streak: BTreeMap::new(),
            go_providers: std::collections::HashSet::new(),
            account_benched_until: BTreeMap::new(),
            provider_guardrail_benched_until: BTreeMap::new(),
        }
    }

    /// Budget from merged config (`duskrouter.maxFailoverAttempts`,
    /// default 4, clamped 1..=7; §7.7).
    pub fn from_config(config: &Value) -> Self {
        let mut w = Self::new(DEFAULT_MAX_ATTEMPTS);
        w.sync_config(config);
        w
    }

    /// Refresh the budget and the Go-provider set from config
    /// (cooldown map persists). The Go set (item 2) follows
    /// `connections::go_connection_ids` so type-Go accounts like the
    /// bare-id `opencode` bench beside `opencode-go`.
    pub fn sync_config(&mut self, config: &Value) {
        if let Some(n) = config
            .get("duskrouter")
            .and_then(|d| d.get("maxFailoverAttempts"))
            .and_then(Value::as_u64)
        {
            self.max_attempts = (n as u32).clamp(1, 7);
        }
        self.go_providers = crate::connections::go_connection_ids(config)
            .into_iter()
            .collect();
    }

    /// Remember a candidate ref so provider-level benches can floor its
    /// siblings in `sync_to_share` (issue 20).
    pub fn observe_candidate(&mut self, r: &ModelRef) {
        self.known_refs
            .entry(ref_key_of(r))
            .or_insert_with(|| r.clone());
    }

    /// Public read-only snapshot of active cooldowns/benches at `now_ms`
    /// (GUI/allowance-doc cooling labels).
    pub fn snapshot(&self, now_ms: u64) -> Vec<CooldownEntry> {
        let mut out = Vec::new();
        for (key, until) in &self.cooldowns {
            if *until <= now_ms {
                continue;
            }
            let ref_ = self
                .known_refs
                .get(key)
                .map(|r| autorouter_core_impl::cache::canon_ref(r))
                .unwrap_or_else(|| key.clone());
            out.push(CooldownEntry {
                scope: "model".to_string(),
                ref_,
                until_ms: *until,
                reason: "cooldown".to_string(),
            });
        }
        for (provider, until) in &self.provider_guardrail_benched_until {
            if *until > now_ms {
                out.push(CooldownEntry {
                    scope: "provider".to_string(),
                    ref_: provider.clone(),
                    until_ms: *until,
                    reason: "guardrail".to_string(),
                });
            }
        }
        for (provider, until) in &self.account_benched_until {
            if *until > now_ms {
                out.push(CooldownEntry {
                    scope: "provider".to_string(),
                    ref_: provider.clone(),
                    until_ms: *until,
                    reason: "account".to_string(),
                });
            }
        }
        out.sort_by(|a, b| {
            (a.scope.as_str(), a.ref_.as_str())
                .cmp(&(b.scope.as_str(), b.ref_.as_str()))
        });
        out
    }

    pub fn cooldown_until(&self, r: &ModelRef) -> Option<u64> {
        self.cooldowns.get(&ref_key_of(r)).copied()
    }

    /// Cooled at `now_ms` (expiry is exclusive: eligible at `until`).
    /// A Go account benched by a usage limit (item 2) cools every ref
    /// of that account until the stated reset; a provider benched by
    /// a guardrail refusal cools every ref of that provider for the
    /// bounded window.
    pub fn is_cooled(&self, r: &ModelRef, now_ms: u64) -> bool {
        if let Some(until) = self.cooldown_until(r) {
            if until > now_ms {
                return true;
            }
        }
        if self
            .provider_guardrail_benched_until
            .get(&r.provider)
            .map_or(false, |until| *until > now_ms)
        {
            return true;
        }
        if self
            .account_benched_until
            .get(&r.provider)
            .is_some_and(|until| *until > now_ms)
        {
            return true;
        }
        false
    }

    /// When `r` is currently cooled/benched at `now_ms`, the latest
    /// active `until` among its per-model cooldown, provider guardrail
    /// bench and account bench (issue 5: honest cooled exhaustion
    /// Retry-After).
    pub fn cooled_until_of(&self, r: &ModelRef, now_ms: u64) -> Option<u64> {
        let mut until = None;
        let mut bump = |u: u64| {
            if u > now_ms {
                until = Some(until.map_or(u, |prev: u64| prev.max(u)));
            }
        };
        if let Some(u) = self.cooldown_until(r) {
            bump(u);
        }
        if let Some(u) = self.provider_guardrail_benched_until.get(&r.provider) {
            bump(*u);
        }
        if let Some(u) = self.account_benched_until.get(&r.provider) {
            bump(*u);
        }
        until
    }

    pub fn prune(&mut self, now_ms: u64) {
        self.cooldowns.retain(|_, until| *until > now_ms);
        self.account_benched_until
            .retain(|_, until| *until > now_ms);
        self.provider_guardrail_benched_until
            .retain(|_, until| *until > now_ms);
    }

    /// Provider ids currently guardrail-benched at `now_ms` (sorted,
    /// distinct). Proxy passes these to
    /// `pipeline::prefer_other_provider_same_tier` so a refused
    /// provider's candidates sort after same-tier candidates from
    /// other providers.
    pub fn guardrail_benched_providers(&self, now_ms: u64) -> Vec<String> {
        self.provider_guardrail_benched_until
            .iter()
            .filter(|(_, until)| **until > now_ms)
            .map(|(p, _)| p.clone())
            .collect()
    }

    /// A success clears the target's never-cool streak (item 4).
    pub fn record_success(&mut self, target: &ModelRef) {
        self.never_cool_streak.remove(&ref_key_of(target));
    }

    /// True for the failure classes that never cool on one hit but do
    /// after a streak (item 4): bridge setup/request-shaped and
    /// session/entitlement faults.
    fn is_never_cool_failure(err: &UpstreamError, target: &ModelRef) -> bool {
        is_bridge_setup_failure(err)
            || is_session_entitlement_failure(err)
            || is_bridge_request_failure(err, target)
    }

    /// Record a never-cool failure (item 4): one never cools; three in
    /// a row for the same target cool it briefly (default 240 s).
    fn note_never_cool_failure(
        &mut self,
        target: &ModelRef,
        alive_fitting: usize,
        now_ms: u64,
    ) -> Option<u64> {
        let key = ref_key_of(target);
        let streak = self.never_cool_streak.entry(key).or_insert(0);
        *streak += 1;
        if *streak < NEVER_COOL_STREAK_LIMIT || alive_fitting == 0 {
            return None;
        }
        let until = now_ms.saturating_add(DEFAULT_COOLDOWN_MS);
        self.record_cooldown(target, until);
        Some(until)
    }

    /// Raise-only insert: a later/shorter signal never lowers an
    /// existing cooldown.
    pub fn record_cooldown(&mut self, r: &ModelRef, until_ms: u64) {
        let key = ref_key_of(r);
        self.known_refs.entry(key.clone()).or_insert_with(|| r.clone());
        let slot = self.cooldowns.entry(key).or_insert(0);
        if until_ms > *slot {
            *slot = until_ms;
        }
    }

    /// Issue 12: lane-cap rejection short cooldown (never the 240 s
    /// error-class default).
    pub fn record_lane_cooldown(&mut self, r: &ModelRef, now_ms: u64) -> u64 {
        let until = now_ms.saturating_add(LANE_CAP_COOLDOWN_MS);
        self.record_cooldown(r, until);
        until
    }

    pub fn clear_cooldown(&mut self, r: &ModelRef) {
        self.cooldowns.remove(&ref_key_of(r));
    }

    /// Merge the engine map into brain `State.cooldowns` (max of
    /// existing/global `until`, same `ref_key` JSON; Task 17
    /// interface). Call before each `run_step`.
    pub fn merge_into_state(&self, state: &mut State) {
        for (key, until) in &self.cooldowns {
            let slot = state.cooldowns.entry(key.clone()).or_insert(0);
            if *until > *slot {
                *slot = *until;
            }
        }
    }

    /// Publish the engine map as adapter cooldown floors (merged by
    /// the adapter before its next live `run_step`).
    pub fn sync_to_share(&self, share: &ShareTracker) {
        share.set_cooldown_floors(
            self.cooldowns
                .iter()
                .map(|(k, v)| (k.clone(), *v)),
        );
        // Issue 20: provider benches floor every KNOWN ref of that
        // provider (known_refs carries observed candidates; the old
        // implementation parsed a provider id out of the JSON ref key
        // and never matched, so siblings got no floor).
        let mut publish = |benched: &BTreeMap<String, u64>| {
            for (provider, until) in benched {
                for r in self.known_refs.values() {
                    if r.provider == *provider {
                        share.set_cooldown_floor(r, *until);
                    }
                }
            }
        };
        publish(&self.account_benched_until);
        publish(&self.provider_guardrail_benched_until);
    }

    /// Provider-stated reset seconds for a limit failure (§25):
    /// only RateLimited/Quota classes carry a stated reset; 5xx and
    /// auth failures keep the error-class cooldown even if a stray
    /// Retry-After rides along.
    pub fn stated_reset_s(err: &UpstreamError) -> Option<u64> {
        if matches!(err.class, ErrorClass::RateLimited | ErrorClass::Quota) {
            err.retry_after_s
        } else {
            None
        }
    }

    /// Cooldown duration for one failure: stated reset (to the
    /// second) when present on a limit failure, else the 240 s
    /// error-class default. `None` = never cool (non-fallback
    /// BadRequest incl. non-limit 429, decisions §25).
    pub fn cooldown_ms_for(err: &UpstreamError) -> Option<u64> {
        Self::cooldown_ms_for_target(err, None)
    }

    /// `cooldown_ms_for` with the failing target known: bridge
    /// request-shaped failures never cool (target-scoped); every other
    /// rule is target-blind.
    pub fn cooldown_ms_for_target(err: &UpstreamError, target: Option<&ModelRef>) -> Option<u64> {
        Self::cooldown_ms_for_target_default(err, target, DEFAULT_COOLDOWN_MS)
    }

    /// `cooldown_ms_for_target` with the per-router fallback cooldown
    /// (issue 20: `auto.routers.<key>.cooldownMs` replaces the 240 s
    /// error-class default; stated resets still win).
    pub fn cooldown_ms_for_target_default(
        err: &UpstreamError,
        target: Option<&ModelRef>,
        fallback_ms: u64,
    ) -> Option<u64> {
        // Item 4: content rejections never cool, any class.
        if is_modality_rejection(err) {
            return None;
        }
        // Provider guardrail refusals are provider-tied faults, not
        // request faults: they cool (bounded window) even when the
        // class is BadRequest, so `apply_failure`'s guardrail arm
        // and the walk both see a real cooldown. Checked before the
        // BadRequest never-cool rule below.
        if is_provider_guardrail_rejection(err) {
            return Some(PROVIDER_GUARDRAIL_COOLDOWN_MS);
        }
        if matches!(err.class, ErrorClass::BadRequest) {
            return None;
        }
        // Missing bridge secret is a local misconfiguration, not a
        // model failure: never cool (deploy blocker 3 follow-up).
        if is_bridge_setup_failure(err) {
            return None;
        }
        // MissingSessionID / entitlement: relay or plan fault, never the
        // model's fault — cooling would punish every later caller.
        if is_session_entitlement_failure(err) {
            return None;
        }
        // One bad reply from the harness must not take Claude away for
        // every other request; only real limits cool the bridge.
        if target.is_some_and(|t| is_bridge_request_failure(err, t)) {
            return None;
        }
        if is_retired_model_failure(err) {
            return Some(RETIRED_MODEL_COOLDOWN_MS);
        }
        match Self::stated_reset_s(err) {
            Some(secs) => Some(
                secs.saturating_mul(1000)
                    .max(1)
                    .min(crate::limits::MAX_STATED_RESET_SECS.saturating_mul(1000)),
            ),
            None => Some(fallback_ms),
        }
    }

    /// Fallback classes (§7.7): connect/timeout, 408/429/5xx,
    /// 401/403 (Auth), matched 400/404 (ModelUnavailable). Context
    /// overflow (BadRequest class) also walks, to a larger window.
    pub fn should_walk(err: &UpstreamError) -> bool {
        // Guardrail refusals walk even at 400 BadRequest: the walk
        // escalates to a same-tier candidate on another provider.
        err.class.is_fallback()
            || Self::is_context_overflow(err)
            || is_modality_rejection(err)
            || is_provider_guardrail_rejection(err)
    }

    pub fn is_context_overflow(err: &UpstreamError) -> bool {
        crate::context_fit::is_context_overflow_default(
            err.status.unwrap_or(0),
            &err.message,
        )
    }

    /// Record one pre-commit failure in the engine map. Returns the
    /// `until` applied, or `None` when no cooldown was recorded:
    /// context-overflow never cools; non-limit/non-fallback never
    /// cools; a guessed cooldown never cools the last alive fitting
    /// candidate (`alive_fitting == 0`); a provider-stated reset
    /// always cools (§25/T33b).
    pub fn apply_failure(
        &mut self,
        err: &UpstreamError,
        target: &ModelRef,
        alive_fitting: usize,
        now_ms: u64,
    ) -> Option<u64> {
        self.apply_failure_with_cooldown(err, target, alive_fitting, now_ms, DEFAULT_COOLDOWN_MS)
    }

    /// `apply_failure` with the per-router fallback cooldown (issue 20).
    pub fn apply_failure_with_cooldown(
        &mut self,
        err: &UpstreamError,
        target: &ModelRef,
        alive_fitting: usize,
        now_ms: u64,
        fallback_ms: u64,
    ) -> Option<u64> {
        // Item 4: a content rejection never cools anything (the
        // model is healthy for text; it just cannot take this
        // payload). Checked before never-cool streaks/account bench.
        if is_modality_rejection(err) {
            return None;
        }
        if Self::is_context_overflow(err) {
            return None;
        }
        // Provider guardrail refusal (2026-12-26): the provider's
        // safeguard refused the task, and these errors follow the
        // provider, not the model — bench the whole
        // provider/connection for a bounded window (distinct from
        // per-model cooldowns and from the Go account bench below)
        // so the walk escalates to a same-tier candidate on another
        // provider. Checked BEFORE the never-cool streak below: a
        // bridge-target refusal must not be swallowed as a
        // request-shaped bridge failure (the Claude safeguard IS
        // the answer here, not a malformed tool reply), and a
        // clear safeguard answer is a provider answer, not a
        // DuskRouter-local setup fault. Always cools, even with no
        // alternative provider (`alive_fitting == 0`): holding a
        // refusing provider uncooled only loops the same refusal;
        // the walk then falls to its existing clear-error path.
        if is_provider_guardrail_rejection(err) {
            let until = now_ms.saturating_add(PROVIDER_GUARDRAIL_COOLDOWN_MS);
            let slot = self
                .provider_guardrail_benched_until
                .entry(target.provider.clone())
                .or_insert(0);
            if until > *slot {
                *slot = until;
            }
            self.record_cooldown(target, until);
            return Some(until);
        }
        // Item 4: never-cool failures (missing session/entitlement,
        // bridge setup/request-shaped) must not retry a permanently
        // broken target forever -- one never cools, three in a row
        // cool it briefly (a success resets the streak).
        if Self::is_never_cool_failure(err, target) {
            return self.note_never_cool_failure(target, alive_fitting, now_ms);
        }
        // Item 2: a real allowance answer (usage-limit/quota wording,
        // or a stated reset of more than a few minutes) benches the
        // whole Go account until the stated reset (else the default
        // 240 s); the walk retries on the other account with no
        // client error. A burst/per-minute 429 or overload is only a
        // per-model throttle and falls through to the per-model
        // cooldown below (stated retry else the default).
        let free_model_limit = crate::upstream::is_free_model_limit(&err.message);
        let limit_class = matches!(err.class, ErrorClass::Quota | ErrorClass::RateLimited);
        if limit_class
            && ((self.go_providers.contains(&target.provider)
                && (crate::upstream::is_limit_exhaustion(&err.message)
                    || Self::stated_reset_s(err).is_some_and(|s| s > LONG_RESET_ACCOUNT_BENCH_S)))
                // Issue 13: OpenRouter free-model daily limits are account-wide.
                || free_model_limit)
        {
            let dur = match Self::stated_reset_s(err) {
                Some(secs) => secs
                    .saturating_mul(1000)
                    .max(1)
                    .min(crate::limits::MAX_STATED_RESET_SECS.saturating_mul(1000)),
                None => fallback_ms.max(LONG_RESET_ACCOUNT_BENCH_S * 1000),
            };
            let until = now_ms.saturating_add(dur);
            let slot = self
                .account_benched_until
                .entry(target.provider.clone())
                .or_insert(0);
            if until > *slot {
                *slot = until;
            }
            self.record_cooldown(target, until);
            return Some(until);
        }
        let dur = Self::cooldown_ms_for_target_default(err, Some(target), fallback_ms)?;
        // Issue 20: a guessing cooldown still cools even the sole/last
        // alive candidate, but only briefly so the next request skips a
        // dead path fast instead of repeating a full failing round-trip.
        // Retired models keep their long cool; stated resets stand.
        let dur = if !is_retired_model_failure(err)
            && Self::stated_reset_s(err).is_none()
            && alive_fitting == 0
        {
            dur.min(SOLE_ALIVE_COOLDOWN_MS)
        } else {
            dur
        };
        let until = now_ms.saturating_add(dur);
        self.record_cooldown(target, until);
        Some(until)
    }

    /// Live failure through the brain: snapshot the target's brain
    /// cooldown entry, run adapter `model_error`
    /// (`cooldown_and_recover` + capped Retry-After floor), then
    /// apply the issue-20 last-alive guard -- a guessed cooldown on
    /// the tier's last alive fitting candidate cools briefly
    /// (`SOLE_ALIVE_COOLDOWN_MS`) instead of leaving it uncooled;
    /// retired models and stated resets keep their longer floor (§25).
    pub fn live_model_error(
        adapter: &CoreAdapter,
        state: &mut State,
        cfg: &Config,
        ctx: &SessionContext,
        target: &ModelRef,
        err: &UpstreamError,
        alive_fitting: usize,
        now_ms: u64,
    ) -> Vec<Action> {
        let key = ref_key_of(target);
        // Item 4: content rejections never cool (brain included).
        if is_modality_rejection(err) {
            return Vec::new();
        }
        // Guardrail refusals: the engine bench (apply_failure) owns
        // the provider-level cooldown; the brain's per-model
        // model_error must not also cool just the refusing model.
        // Skip the brain step entirely.
        if is_provider_guardrail_rejection(err) {
            return Vec::new();
        }
        if is_bridge_setup_failure(err) || is_session_entitlement_failure(err) || is_bridge_request_failure(err, target) {
            return Vec::new();
        }
        let snapshot = state.cooldowns.get(&key).copied();
        let retry_ms = Self::stated_reset_s(err)
            .map(|s| s.saturating_mul(1000).min(crate::limits::MAX_STATED_RESET_SECS.saturating_mul(1000)));
        let actions = adapter.on_error(state, cfg, ctx, target, "failed", retry_ms, now_ms);
        // Seed the long retired-model floor in the brain too (max-only
        // downstream).
        if is_retired_model_failure(err) {
            let until = now_ms.saturating_add(RETIRED_MODEL_COOLDOWN_MS);
            let slot = state.cooldowns.entry(key.clone()).or_insert(0);
            if until > *slot {
                *slot = until;
            }
        }
        if !is_retired_model_failure(err)
            && Self::stated_reset_s(err).is_none()
            && alive_fitting == 0
        {
            // Issue 20: cool the sole/last alive candidate briefly instead
            // of restoring it uncooled (next request then skips fast).
            let prev = snapshot.unwrap_or(0);
            let until = prev.max(now_ms.saturating_add(SOLE_ALIVE_COOLDOWN_MS));
            state.cooldowns.insert(key, until);
        }
        actions
    }
}

/// §30 eligibility for catalog-built candidates (B15): explicit
/// `eligible=false` or `apiUnknown=true` meta, or a catalog-built
/// candidate (meta carries `supports_output_config_effort`, stamped
/// by `catalog::candidate_for_row`) whose native `api` is unknown
/// (`None`), is ineligible for the walk. Config-built candidates
/// (empty meta) keep the legacy dialect fallback.
pub fn candidate_eligible(c: &Candidate) -> bool {
    // Stored/config :batch variants cannot serve chat (Task 11):
    // ineligible before refresh-pruning, even with eligible meta.
    if crate::gui::is_batch_model(&c.r.model) {
        return false;
    }
    // I4 defense in depth: judge (systemone) models never walk as chat,
    // even without a catalog row. Embedding models (`api="embeddings"`)
    // likewise never walk as chat — they serve only /v1/embeddings
    // (HIGH: declared/discovered embedding rows are chat candidates).
    if c.api
        .as_deref()
        .map(|a| a.trim().eq_ignore_ascii_case("systemone"))
        .unwrap_or(false)
        || c.meta
            .get("api")
            .and_then(Value::as_str)
            .map(|a| a.trim().eq_ignore_ascii_case("systemone"))
            .unwrap_or(false)
        || c.meta.get("systemone").and_then(Value::as_bool) == Some(true)
        || c.api
            .as_deref()
            .map(|a| a.to_ascii_lowercase().contains("embedding"))
            .unwrap_or(false)
        || c.meta
            .get("api")
            .and_then(Value::as_str)
            .map(|a| a.to_ascii_lowercase().contains("embedding"))
            .unwrap_or(false)
    {
        return false;
    }
    if c.meta.get("eligible").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    if c.meta.get("apiUnknown").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    let catalog_built = c.meta.contains_key("supports_output_config_effort");
    if catalog_built && c.api.is_none() {
        return false;
    }
    true
}

/// B15 go-share adoption: derive the adapter's `go_split` from
/// `connections::effective_share_go_accounts` (configured
/// `duskrouter.shareGoAccounts`, else >=2 Go connections serving the
/// weighted model; forced false with <2 Go connections) and publish
/// the allowance doc the adapter weights from. `go_share_weights`
/// (core allowance math) decides which Go connections serve `model`.
pub fn sync_go_share_tracker(
    share: &ShareTracker,
    config: &Value,
    allowance_doc: &Value,
    limits: Option<&Value>,
    model: &str,
    now_ms: u64,
) {
    let configured = config
        .get("duskrouter")
        .and_then(|d| d.get("shareGoAccounts"))
        .and_then(Value::as_bool);
    let go_ids = crate::connections::go_connection_ids(config);
    let weights =
        crate::connections::go_share_weights(allowance_doc, model, limits, now_ms as i64);
    let serves_same_model = weights.len() >= 2;
    let enabled = crate::connections::effective_share_go_accounts(
        configured,
        go_ids.len(),
        serves_same_model,
    );
    share.set_go_split(enabled);
    share.set_go_expansion(enabled, go_ids);
    share.set_allowance_snapshot(allowance_doc.clone());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upstream::{Dialect, ErrorClass, UpstreamError};
    use autorouter_core_impl::ModelRef;
    use serde_json::json;

    fn cand(provider: &str, model: &str) -> Candidate {
        Candidate {
            r: ModelRef {
                provider: provider.into(),
                model: model.into(),
                variant: None,
                cost_per_1k: None,
            },
            dialect: Dialect::OpenAiChat,
            ..Default::default()
        }
    }

    fn err(status: u16, class: ErrorClass, retry_after_s: Option<u64>, msg: &str) -> UpstreamError {
        UpstreamError {
            status: Some(status),
            retry_after_s,
            class,
            message: msg.into(),
            pre_commit: true,
        }
    }

    #[test]
    fn modality_rejection_walks_without_cooling() {
        use crate::upstream::ErrorClass;
        for msg in [
            "contains an invalid part type: file",
            "model does not support image input",
            "unsupported modality: audio",
            "this model cannot process document files",
        ] {
            let e = crate::upstream::UpstreamError::at(400, ErrorClass::BadRequest, msg);
            assert!(super::is_modality_rejection(&e), "{msg}");
            assert_eq!(super::FailoverWalk::cooldown_ms_for(&e), None, "must never bench: {msg}");
            assert!(super::FailoverWalk::should_walk(&e), "must walk to next capable model: {msg}");
        }
        // Ordinary bad requests are not modality rejections.
        let plain = crate::upstream::UpstreamError::at(400, ErrorClass::BadRequest, "invalid tool name");
        assert!(!super::is_modality_rejection(&plain));
        // Item 3/4: only a named kind records; an unnamed marker
        // ("unsupported modality") records nothing when several
        // kinds were carried.
        let img = crate::upstream::UpstreamError::at(400, ErrorClass::BadRequest, "model does not support image input");
        assert_eq!(super::rejected_modalities(&img, &crate::context_fit::ModalityReq { has_image: true, has_document: true, has_audio: false, has_video: false }), vec![crate::context_fit::Modality::Image]);
        let unnamed = crate::upstream::UpstreamError::at(400, ErrorClass::BadRequest, "unsupported modality");
        assert!(super::rejected_modalities(&unnamed, &crate::context_fit::ModalityReq { has_image: true, has_document: true, has_audio: false, has_video: false }).is_empty());
        let single = crate::upstream::UpstreamError::at(400, ErrorClass::BadRequest, "unsupported modality");
        assert_eq!(super::rejected_modalities(&single, &crate::context_fit::ModalityReq { has_image: false, has_document: true, has_audio: false, has_video: false }), vec![crate::context_fit::Modality::Document]);
    }

    #[test]
    fn modality_rejection_never_cools_live_or_engine() {
        use autorouter_core_impl::config::parse_config_value;
        use autorouter_core_impl::machine::State;
        let cfg_v = json!({
            "version": "1", "mode": "enforce",
            "tiers": {"SIMPLE": [{"provider": "pa", "model": "only"}], "MEDIUM": [], "COMPLEX": [], "REASONING": []},
            "cooldownMs": 240000
        });
        let cfg = parse_config_value(&cfg_v).expect("cfg");
        let ctx = crate::pipeline::SessionContext::default();
        let adapter = crate::adapter::CoreAdapter::default();
        let l = cand("pa", "only");
        let t0 = 1_700_000_000_000u64;
        let e = err(400, ErrorClass::BadRequest, None, "model does not support image input");
        let mut st = State::default();
        st.last_ref = Some(l.r.clone());
        let actions = FailoverWalk::live_model_error(&adapter, &mut st, &cfg, &ctx, &l.r, &e, 3, t0);
        assert!(actions.is_empty(), "content rejection must not drive the brain: {actions:?}");
        assert!(st.cooldowns.get(&crate::adapter::ref_key_of(&l.r)).map_or(true, |u| *u <= t0), "brain must stay uncooled: {:?}", st.cooldowns);
        let mut w = FailoverWalk::new(4);
        assert_eq!(w.apply_failure(&e, &l.r, 3, t0), None);
        assert!(!w.is_cooled(&l.r, t0));
    }

    #[test]
    fn max_attempts_config_default_and_clamp() {
        assert_eq!(FailoverWalk::from_config(&json!({})).max_attempts, 4);
        assert_eq!(
            FailoverWalk::from_config(&json!({"duskrouter": {"maxFailoverAttempts": 0}}))
                .max_attempts,
            1
        );
        assert_eq!(
            FailoverWalk::from_config(&json!({"duskrouter": {"maxFailoverAttempts": 99}}))
                .max_attempts,
            7
        );
        assert_eq!(FailoverWalk::new(2).max_attempts, 2);
    }

    // T10: provider-stated Retry-After honored to the second (30s, not
    // the 240s no-signal error-class default); expiry at the stated time.
    #[test]
    fn cooldown_expiry_and_retry_after() {
        let t0 = 1_700_000_000_000u64;
        let mut walk = FailoverWalk::new(4);
        let a = cand("pa", "ma");
        let e = err(429, ErrorClass::RateLimited, Some(30), "rate limited");
        let until = walk
            .apply_failure(&e, &a.r, 1, t0)
            .expect("stated reset cools");
        assert_eq!(until, t0 + 30_000, "stated 30s honored to the second");
        assert!(walk.is_cooled(&a.r, t0 + 29_999));
        assert!(!walk.is_cooled(&a.r, t0 + 30_000), "eligible after 30s");
        // No signal at all -> 240s error-class fallback (spec 7.7/19).
        let b = cand("pb", "mb");
        let e2 = err(503, ErrorClass::Server, None, "boom");
        let until2 = walk.apply_failure(&e2, &b.r, 1, t0).expect("error-class cools");
        assert_eq!(until2, t0 + 240_000);
    }

    // T33 (updated issue 20): a guessed cooldown cools the sole/last
    // alive fitting candidate only briefly, so the next request skips it.
    #[test]
    fn never_cool_last_alive_candidate() {
        let t0 = 1_700_000_000_000u64;
        let mut walk = FailoverWalk::new(4);
        let l = cand("pa", "only");
        let e = err(429, ErrorClass::RateLimited, None, "rate limited");
        assert_eq!(
            walk.apply_failure(&e, &l.r, 0, t0),
            Some(t0 + SOLE_ALIVE_COOLDOWN_MS),
            "sole alive candidate cools briefly"
        );
        assert!(walk.is_cooled(&l.r, t0));
        assert!(!walk.is_cooled(&l.r, t0 + SOLE_ALIVE_COOLDOWN_MS));
        // With another alive fitting candidate the same failure cools full.
        assert_eq!(
            walk.apply_failure(&e, &l.r, 1, t0),
            Some(t0 + 240_000)
        );
        assert!(walk.is_cooled(&l.r, t0));
    }

    // T33b (decisions 25): a provider-stated reset is always honored,
    // even on the sole/last candidate.
    #[test]
    fn stated_reset_on_sole_candidate_always_cools() {
        let t0 = 1_700_000_000_000u64;
        let mut walk = FailoverWalk::new(4);
        let l = cand("pa", "only");
        let e = err(429, ErrorClass::Quota, Some(45), "5-hour quota spent");
        assert_eq!(walk.apply_failure(&e, &l.r, 0, t0), Some(t0 + 45_000));
        assert!(walk.is_cooled(&l.r, t0));
    }

    // Context-overflow skips the candidate for this request only:
    // never a cooldown (spec 7.8 / U5).
    #[test]
    fn context_overflow_never_cools() {
        let t0 = 1_700_000_000_000u64;
        let mut walk = FailoverWalk::new(4);
        let a = cand("pa", "small");
        let e = err(400, ErrorClass::BadRequest, None, "input is too long for context length");
        assert_eq!(walk.apply_failure(&e, &a.r, 3, t0), None);
        assert!(!walk.is_cooled(&a.r, t0));
        assert!(FailoverWalk::should_walk(&e), "overflow walks to a larger window");
    }

    // Decisions 25 precedence chain, exercised through the walk's
    // cooldown choice: (1) body fields > (2) Retry-After header >
    // (3) provider reset headers > (4) explicit time in message text.
    // No signal anywhere -> 240s error-class default, never invented.
    #[test]
    fn stated_reset_precedence_chain() {
        use axum::http::HeaderMap;
        let now = 1_798_056_000_000u64; // 2026-12-23T20:00:00Z
        // (1) body resets_in_seconds beats (2) Retry-After header.
        let mut h = HeaderMap::new();
        h.insert("retry-after", "30".parse().unwrap());
        let body = "{\"resets_in_seconds\": 90}";
        assert_eq!(crate::limits::stated_reset_seconds(&h, body, now), Some(90));
        // (2) Retry-After header beats (3) provider reset header.
        let mut h2 = HeaderMap::new();
        h2.insert("retry-after", "30".parse().unwrap());
        h2.insert(
            "anthropic-ratelimit-requests-reset",
            "2026-12-23T20:00:45Z".parse().unwrap(),
        );
        assert_eq!(crate::limits::stated_reset_seconds(&h2, "{}", now), Some(30));
        // (3) provider reset header when nothing above it.
        let mut h3 = HeaderMap::new();
        h3.insert(
            "anthropic-ratelimit-requests-reset",
            "2026-12-23T20:00:45Z".parse().unwrap(),
        );
        assert_eq!(crate::limits::stated_reset_seconds(&h3, "{}", now), Some(45));
        // (4) explicit reset time in the message text (limit context).
        let msg = "{\"error\":{\"message\":\"usage limit reached; resets at 2026-12-23T20:01:00Z\"}}";
        assert_eq!(
            crate::limits::stated_reset_seconds(&HeaderMap::new(), msg, now),
            Some(60)
        );
        // No signal -> None; the walk falls back to the 240s default.
        assert_eq!(
            crate::limits::stated_reset_seconds(&HeaderMap::new(), "{\"error\":{\"message\":\"slow down\"}}", now),
            None
        );
        // A 429 that is not a limit gets no cooldown at all (decisions 25).
        // Retired model: long (1h) cooldown, distinct from the 240 s
        // generic error-class cooldown.
        let retired = err(
            400,
            ErrorClass::ModelUnavailable,
            None,
            r#"{"error":{"type":"ModelDeprecated","message":"Model x has been deprecated"}}"#,
        );
        assert!(FailoverWalk::should_walk(&retired));
        assert_eq!(
            FailoverWalk::cooldown_ms_for(&retired),
            Some(crate::failover::RETIRED_MODEL_COOLDOWN_MS)
        );
        assert!(crate::failover::RETIRED_MODEL_COOLDOWN_MS < 2 * 3600_000);
        // A 429 always fails over (item 3): even "invalid"-worded ones
        // classify as limit classes, never walk-stopping BadRequest.
        let non_limit = crate::upstream::classify_error(429, "request toosing large invalid", None);
        assert_ne!(non_limit, ErrorClass::BadRequest);
        let e = err(429, non_limit, Some(10), "invalid request");
        assert_eq!(FailoverWalk::cooldown_ms_for(&e), Some(10_000));
        assert!(FailoverWalk::should_walk(&e));
    }

    // Engine map merged into brain state before run_step: max only,
    // never lowered (spec 7.7 / Task 17 interface).
    #[test]
    fn engine_cooldowns_merge_into_state_max_only() {
        let t0 = 1_700_000_000_000u64;
        let mut walk = FailoverWalk::new(4);
        let a = cand("pa", "ma");
        let b = cand("pb", "mb");
        walk.record_cooldown(&a.r, t0 + 3_000);
        walk.record_cooldown(&b.r, t0 + 9_000);
        let mut state = autorouter_core_impl::machine::State::default();
        state
            .cooldowns
            .insert(crate::adapter::ref_key_of(&a.r), t0 + 5_000);
        walk.merge_into_state(&mut state);
        assert_eq!(state.cooldowns[&crate::adapter::ref_key_of(&a.r)], t0 + 5_000);
        assert_eq!(state.cooldowns[&crate::adapter::ref_key_of(&b.r)], t0 + 9_000);
    }

    // Live model_error -> brain cooldown_and_recover, with the 7.7
    // last-alive snapshot guard: a guessed cooldown that would kill
    // the tier's last fit ref is restored away.
    #[test]
    fn live_model_error_never_cools_last_alive() {
        use crate::adapter::CoreAdapter;
        use autorouter_core_impl::config::{parse_config_value, Mode};
        use autorouter_core_impl::machine::State;
        let cfg_v = json!({
            "version": "1",
            "mode": "enforce",
            "tiers": {
                "SIMPLE": [{"provider": "pa", "model": "only"}],
                "MEDIUM": [{"provider": "pa", "model": "only"}],
                "COMPLEX": [],
                "REASONING": []
            },
            "cooldownMs": 240000
        });
        let cfg = parse_config_value(&cfg_v).expect("cfg");
        assert_eq!(cfg.default_router.mode, Mode::Enforce);
        let ctx = crate::pipeline::SessionContext::default();
        let adapter = CoreAdapter::default();
        let l = cand("pa", "only");
        let t0 = 1_700_000_000_000u64;
        // Issue 20: a failure on the sole candidate cools it briefly in
        // the brain so the next request skips a dead path fast.
        let mut st = State::default();
        st.last_ref = Some(l.r.clone());
        let e = err(429, ErrorClass::RateLimited, None, "rate limited");
        FailoverWalk::live_model_error(&adapter, &mut st, &cfg, &ctx, &l.r, &e, 0, t0);
        assert!(
            matches!(
                st.cooldowns.get(&crate::adapter::ref_key_of(&l.r)),
                Some(u) if *u == t0 + SOLE_ALIVE_COOLDOWN_MS
            ),
            "sole candidate cooled briefly in brain: {:?}",
            st.cooldowns
        );
        // Same failure with another alive candidate: brain cools it.
        let mut st2 = State::default();
        st2.last_ref = Some(l.r.clone());
        FailoverWalk::live_model_error(&adapter, &mut st2, &cfg, &ctx, &l.r, &e, 1, t0);
        assert!(matches!(
            st2.cooldowns.get(&crate::adapter::ref_key_of(&l.r)),
            Some(u) if *u > t0
        ));
        // Stated reset on the sole candidate: always honored.
        let mut st3 = State::default();
        st3.last_ref = Some(l.r.clone());
        let stated = err(429, ErrorClass::Quota, Some(120), "quota spent");
        FailoverWalk::live_model_error(&adapter, &mut st3, &cfg, &ctx, &l.r, &stated, 0, t0);
        assert!(matches!(
            st3.cooldowns.get(&crate::adapter::ref_key_of(&l.r)),
            Some(u) if *u >= t0 + 120_000
        ));
    }

    // §30 via B15 catalog candidates: explicit ineligible flags and
    // catalog-built api=None candidates never walk; config-built
    // candidates (no meta stamps) keep the dialect fallback.
    #[test]
    fn candidate_eligibility_from_catalog_meta() {
        let mut c = cand("pa", "m");
        assert!(candidate_eligible(&c), "config-built default eligible");
        c.api = Some("chat-completions".into());
        c.meta
            .insert("supports_output_config_effort".into(), json!(false));
        assert!(candidate_eligible(&c), "catalog-built with api eligible");
        let mut unknown = cand("pa", "m2");
        unknown
            .meta
            .insert("supports_output_config_effort".into(), json!(false));
        assert!(!candidate_eligible(&unknown), "catalog-built api=None ineligible");
        let mut flagged = cand("pa", "m3");
        flagged.meta.insert("eligible".into(), json!(false));
        assert!(!candidate_eligible(&flagged), "eligible=false ineligible");
        let mut api_unknown = cand("pa", "m4");
        api_unknown.meta.insert("apiUnknown".into(), json!(true));
        assert!(!candidate_eligible(&api_unknown), "apiUnknown ineligible");
        // :batch model ids never walk, even config-built with eligible meta.
        let batch = cand("openrouter", "anthropic/claude-opus-5.6:batch");
        assert!(!candidate_eligible(&batch), "config-built :batch ineligible");
        let batch_upper = cand("openrouter", "anthropic/claude-opus-5.6:BATCH");
        assert!(!candidate_eligible(&batch_upper), ":batch match is case-insensitive");
        assert!(candidate_eligible(&cand("openrouter", "anthropic/claude-opus-5.6:tee")), ":tee stays eligible");
        assert!(candidate_eligible(&cand("openrouter", "some/free-model:free")), ":free stays eligible");
    }

    // HIGH regression: `api="embeddings"` candidates (declared/
    // discovered, eligible=true, dialect=openai) must be ineligible
    // for chat walks — they serve only /v1/embeddings.
    #[test]
    fn embeddings_api_never_candidate_eligible() {
        let mut emb = cand("conA", "embeddinggemma-2");
        emb.api = Some("embeddings".into());
        emb.meta.insert("supports_output_config_effort".into(), json!(false));
        emb.meta.insert("eligible".into(), json!(true));
        assert!(!candidate_eligible(&emb), "api=embeddings must be ineligible (Candidate.api)");
        let mut emb_upper = cand("conA", "embeddinggemma-2");
        emb_upper.api = Some("Embeddings".into());
        assert!(!candidate_eligible(&emb_upper), "api=Embeddings (case) must be ineligible");
        let mut emb_meta = cand("conA", "embeddinggemma-2");
        emb_meta.meta.insert("api".into(), json!("embeddings"));
        assert!(!candidate_eligible(&emb_meta), "meta api=embeddings must be ineligible");
        // A genuine chat candidate is unaffected.
        let mut chat = cand("conA", "shared-model");
        chat.api = Some("chat-completions".into());
        chat.meta.insert("supports_output_config_effort".into(), json!(false));
        assert!(candidate_eligible(&chat), "chat-completions stays eligible");
    }

    // B15 go_share: split forced off with <2 Go connections even when
    // configured on; configured value wins with >=2; default off when
    // no weighted same-model Go siblings exist.
    #[test]
    fn go_share_sync_uses_effective_share_go_accounts() {
        use crate::adapter::ShareTracker;
        let share = ShareTracker::new();
        let one_go = json!({"duskrouter": {"shareGoAccounts": true, "connections": {
            "opencode-go": {"type": "opencode-go"}
        }}});
        sync_go_share_tracker(&share, &one_go, &json!({}), None, "m", 1_700_000_000_000);
        assert!(!share.go_split(), "<2 Go connections forces split off");
        let two_go_on = json!({"duskrouter": {"shareGoAccounts": true, "connections": {
            "opencode-go": {"type": "opencode-go"},
            "opencode-go-2": {"type": "opencode-go"}
        }}});
        sync_go_share_tracker(&share, &two_go_on, &json!({}), None, "m", 1_700_000_000_000);
        assert!(share.go_split(), "configured true with >=2 Go connections");
        let two_go_default = json!({"duskrouter": {"connections": {
            "opencode-go": {"type": "opencode-go"},
            "opencode-go-2": {"type": "opencode-go"}
        }}});
        sync_go_share_tracker(&share, &two_go_default, &json!({}), None, "m", 1_700_000_000_000);
        assert!(!share.go_split(), "default needs >=2 weighted same-model Go conns");
        let two_go_off = json!({"duskrouter": {"shareGoAccounts": false, "connections": {
            "opencode-go": {"type": "opencode-go"},
            "opencode-go-2": {"type": "opencode-go"}
        }}});
        sync_go_share_tracker(&share, &two_go_on, &json!({}), None, "m", 1_700_000_000_000);
        assert!(share.go_split());
        sync_go_share_tracker(&share, &two_go_off, &json!({}), None, "m", 1_700_000_000_000);
        assert!(!share.go_split(), "configured false wins");
    }

    #[test]
    fn missing_bridge_secret_never_cools() {
        let err = crate::upstream::UpstreamError::new(
            crate::upstream::ErrorClass::Connect,
            "acp harness setup failed: failed to spawn agy: No such file or directory",
        );
        assert_eq!(
            FailoverWalk::cooldown_ms_for(&err),
            None,
            "missing bridge secret must never cool the model"
        );
        let mut walk = FailoverWalk::default();
        let target = ModelRef {
            provider: "claude-bridge".into(),
            model: "claude-opus-5-6".into(),
            variant: None,
            cost_per_1k: None,
        };
        assert_eq!(walk.apply_failure(&err, &target, 3, 1_000), None);
        assert!(!walk.is_cooled(&target, 1_000));
    }

    #[test]
    fn bridge_gate_and_secret_auth_errors_never_cool() {
        let t0 = 1_700_000_000_000u64;
        let target = ModelRef {
            provider: "claude-bridge".into(),
            model: "claude-opus-5-6".into(),
            variant: None,
            cost_per_1k: None,
        };
        for e in [
            UpstreamError::new(ErrorClass::Timeout, "acp bridge gate queue wait timed out after 120000 ms"),
            UpstreamError::new(ErrorClass::Timeout, "acp bridge gate hold limit exceeded"),
            UpstreamError::new(ErrorClass::Connect, "acp harness setup failed: initialize failed: bogus"),
            UpstreamError::new(ErrorClass::Connect, "acp harness unavailable for connection `claude-bridge`"),
            UpstreamError::new(ErrorClass::Connect, "acp harness setup failed: failed to spawn claude-agent-acp"),
        ] {
            assert_eq!(FailoverWalk::cooldown_ms_for(&e), None, "must never cool: {}", e.message);
            assert!(FailoverWalk::should_walk(&e), "ladder may move on: {}", e.message);
            let mut walk = FailoverWalk::default();
            assert_eq!(walk.apply_failure(&e, &target, 3, t0), None, "{}", e.message);
            assert!(!walk.is_cooled(&target, t0), "{}", e.message);
        }
        // Ordinary provider/tooling failures still cool.
        let auth = UpstreamError::at(401, ErrorClass::Auth, "bad provider key");
        assert_eq!(FailoverWalk::cooldown_ms_for(&auth), Some(DEFAULT_COOLDOWN_MS));
    }

    #[test]
    fn missing_session_and_entitlement_never_cool() {
        let t0 = 1_700_000_000_000u64;
        let target = ModelRef {
            provider: "opencode-go".into(),
            model: "claude-haiku-5-5".into(),
            variant: None,
            cost_per_1k: None,
        };
        for e in [
            UpstreamError::at(400, ErrorClass::Auth, "MissingSessionID: request is missing x-opencode-session"),
            UpstreamError::at(400, ErrorClass::Auth, "{\"error\":{\"code\":\"MissingSessionID\"}}"),
            UpstreamError::at(403, ErrorClass::Auth, "EntitlementError: wrong plan"),
            UpstreamError::at(400, ErrorClass::Auth, "missing x-opencode-session"),
        ] {
            assert_eq!(FailoverWalk::cooldown_ms_for(&e), None, "must never cool: {}", e.message);
            let mut walk = FailoverWalk::default();
            assert_eq!(walk.apply_failure(&e, &target, 3, t0), None, "{}", e.message);
            assert!(!walk.is_cooled(&target, t0), "{}", e.message);
        }
        // Brain path too: a MissingSessionID must not seed the brain cooldown.
        use crate::adapter::CoreAdapter;
        use autorouter_core_impl::config::parse_config_value;
        use autorouter_core_impl::machine::State;
        let cfg_v = json!({
            "version": "1", "mode": "enforce",
            "tiers": {
                "SIMPLE": [{"provider": "opencode-go", "model": "claude-haiku-5-5"}],
                "MEDIUM": [{"provider": "opencode-go", "model": "claude-haiku-5-5"}],
                "COMPLEX": [], "REASONING": []
            },
            "cooldownMs": 240000
        });
        let cfg = parse_config_value(&cfg_v).expect("cfg");
        let ctx = crate::pipeline::SessionContext::default();
        let adapter = CoreAdapter::default();
        let mut st = State::default();
        st.last_ref = Some(target.clone());
        let e = UpstreamError::at(400, ErrorClass::Auth, "MissingSessionID");
        FailoverWalk::live_model_error(&adapter, &mut st, &cfg, &ctx, &target, &e, 2, t0);
        assert!(
            st.cooldowns.get(&crate::adapter::ref_key_of(&target)).map_or(true, |u| *u <= t0),
            "brain must stay uncooled for MissingSessionID: {:?}",
            st.cooldowns
        );
    }

    #[test]
    fn bridge_request_specific_failures_never_cool() {
        let t0 = 1_700_000_000_000u64;
        let target = ModelRef {
            provider: "claude-bridge".into(),
            model: "claude-haiku-5-5".into(),
            variant: None,
            cost_per_1k: None,
        };
        // One malformed tool reply / one bad request shape from the harness
        // must not take Claude away for every other request.
        for e in [
            UpstreamError::at(400, ErrorClass::BadRequest, "invalid tool use input"),
            UpstreamError::at(500, ErrorClass::Server, "bridge child exited 1"),
            UpstreamError::at(502, ErrorClass::Server, "bad gateway from harness"),
            UpstreamError::new(ErrorClass::Timeout, "claude bridge timeout after 400 ms"),
            UpstreamError::new(ErrorClass::Stream, "upstream ended before first content chunk"),
        ] {
            assert_eq!(FailoverWalk::cooldown_ms_for_target(&e, Some(&target)), None, "must never cool: [{}] {}", e.class as u8, e.message);
            let mut walk = FailoverWalk::default();
            assert_eq!(walk.apply_failure(&e, &target, 3, t0), None, "{}", e.message);
            assert!(!walk.is_cooled(&target, t0), "{}", e.message);
        }
        // Real rate/usage limits still cool, with the stated reset.
        let limited = UpstreamError {
            status: Some(429),
            retry_after_s: Some(17),
            class: ErrorClass::RateLimited,
            message: "rate limit reached".into(),
            pre_commit: true,
        };
        assert_eq!(FailoverWalk::cooldown_ms_for(&limited), Some(17_000));
        let quota = UpstreamError::at(429, ErrorClass::Quota, "insufficient_quota: usage limit");
        assert_eq!(FailoverWalk::cooldown_ms_for(&quota), Some(DEFAULT_COOLDOWN_MS));
    }

    #[test]
    fn live_bridge_secret_failures_leave_brain_uncooled() {
        use crate::adapter::CoreAdapter;
        use autorouter_core_impl::config::parse_config_value;
        use autorouter_core_impl::machine::State;
        let cfg_v = json!({
            "version": "1",
            "mode": "enforce",
            "tiers": {
                "SIMPLE": [{"provider": "pa", "model": "only"}, {"provider": "pb", "model": "other"}],
                "MEDIUM": [{"provider": "pa", "model": "only"}],
                "COMPLEX": [],
                "REASONING": []
            },
            "cooldownMs": 240000
        });
        let cfg = parse_config_value(&cfg_v).expect("cfg");
        let ctx = crate::pipeline::SessionContext::default();
        let adapter = CoreAdapter::default();
        let l = cand("pa", "only");
        let t0 = 1_700_000_000_000u64;
        let mut st = State::default();
        st.last_ref = Some(l.r.clone());
        let e = UpstreamError::new(ErrorClass::Connect, "acp harness setup failed: failed to spawn agy");
        FailoverWalk::live_model_error(&adapter, &mut st, &cfg, &ctx, &l.r, &e, 2, t0);
        assert!(
            st.cooldowns.get(&crate::adapter::ref_key_of(&l.r)).map_or(true, |u| *u <= t0),
            "brain must stay uncooled for bridge secret setup failure: {:?}",
            st.cooldowns
        );
    }

    #[test]
    fn usage_limit_on_go_account_benches_whole_account_until_reset() {
        let t0 = 1_700_000_000_000u64;
        let mut walk = FailoverWalk::new(4);
        walk.sync_config(&json!({"duskrouter": {"connections": {
            "opencode-go": {"type": "opencode-go"},
            "opencode": {"type": "opencode-go"},
        }}}));
        let hit = ModelRef {
            provider: "opencode-go".into(),
            model: "model-a".into(),
            variant: None,
            cost_per_1k: None,
        };
        let sibling_same_account = ModelRef {
            provider: "opencode-go".into(),
            model: "model-b".into(),
            variant: None,
            cost_per_1k: None,
        };
        let other_account = ModelRef {
            provider: "opencode".into(),
            model: "model-b".into(),
            variant: None,
            cost_per_1k: None,
        };
        let usage = UpstreamError {
            status: Some(429),
            retry_after_s: Some(45),
            class: ErrorClass::Quota,
            message: "usage limit reached".into(),
            pre_commit: true,
        };
        walk.apply_failure(&usage, &hit, 1, t0);
        assert!(walk.is_cooled(&hit, t0));
        assert!(
            walk.is_cooled(&sibling_same_account, t0),
            "a usage limit on one model benches its whole Go account"
        );
        assert!(!walk.is_cooled(&other_account, t0));
        // Returns after the stated reset.
        assert!(!walk.is_cooled(&sibling_same_account, t0 + 45_000));
    }

    // Review blocker: a short burst/per-minute 429 or overload must
    // cool only the failing model (stated retry else the per-model
    // default), never bench the whole Go account for 240 s.
    #[test]
    fn burst_rate_limits_bench_only_the_model_not_the_go_account() {
        let t0 = 1_700_000_000_000u64;
        let hit = ModelRef {
            provider: "opencode-go".into(),
            model: "model-a".into(),
            variant: None,
            cost_per_1k: None,
        };
        let sibling_same_account = ModelRef {
            provider: "opencode-go".into(),
            model: "model-b".into(),
            variant: None,
            cost_per_1k: None,
        };
        for (retry_after_s, msg) in [
            (None, "rate limit exceeded"),
            (None, "too many requests"),
            (None, "overloaded"),
            (Some(20), "rate limit exceeded; retry in 20 seconds"),
            (Some(20), "too many requests"),
            (Some(20), "overloaded_error: model is at capacity"),
        ] {
            let mut walk = FailoverWalk::new(4);
            walk.sync_config(&json!({"duskrouter": {"connections": {
                "opencode-go": {"type": "opencode-go"},
            }}}));
            let e = UpstreamError {
                status: Some(429),
                retry_after_s,
                class: ErrorClass::RateLimited,
                message: msg.into(),
                pre_commit: true,
            };
            let until = walk
                .apply_failure(&e, &hit, 1, t0)
                .unwrap_or_else(|| panic!("burst 429 must cool the model: {msg}"));
            let expected = match retry_after_s {
                Some(secs) => t0 + secs * 1000,
                None => t0 + DEFAULT_COOLDOWN_MS,
            };
            assert_eq!(until, expected, "per-model cooldown for: {msg}");
            assert!(walk.is_cooled(&hit, t0), "failing model cools: {msg}");
            assert!(
                !walk.is_cooled(&sibling_same_account, t0),
                "burst 429 must not bench the whole Go account: {msg}"
            );
        }
    }

    // Review blocker, other direction: a real allowance answer
    // (usage-limit wording/class, or a stated reset of more than a
    // few minutes) still benches the whole Go account until reset.
    #[test]
    fn real_allowance_exhaustion_still_benches_whole_go_account() {
        let t0 = 1_700_000_000_000u64;
        let hit = ModelRef {
            provider: "opencode-go".into(),
            model: "model-a".into(),
            variant: None,
            cost_per_1k: None,
        };
        let sibling_same_account = ModelRef {
            provider: "opencode-go".into(),
            model: "model-b".into(),
            variant: None,
            cost_per_1k: None,
        };
        for (retry_after_s, msg) in [
            (Some(45), "usage limit reached"),
            (None, "{\"error\":{\"type\":\"GoUsageLimitError\",\"message\":\"Go usage limit exceeded\"}}"),
            (None, "5-hour usage limit reached"),
            (None, "weekly usage limit reached"),
            (None, "monthly usage limit reached"),
            (None, "insufficient_quota: you exceeded your current quota"),
            (None, "quota spent"),
            (Some(3600), "rate limit exceeded"),
            (Some(3600), "too many requests"),
        ] {
            let mut walk = FailoverWalk::new(4);
            walk.sync_config(&json!({"duskrouter": {"connections": {
                "opencode-go": {"type": "opencode-go"},
            }}}));
            let class = if msg.contains("insufficient_quota") || msg.contains("quota") {
                ErrorClass::Quota
            } else {
                ErrorClass::RateLimited
            };
            let e = UpstreamError {
                status: Some(429),
                retry_after_s,
                class,
                message: msg.into(),
                pre_commit: true,
            };
            walk.apply_failure(&e, &hit, 1, t0);
            assert!(walk.is_cooled(&hit, t0), "failing model cools: {msg}");
            assert!(
                walk.is_cooled(&sibling_same_account, t0),
                "real allowance exhaustion must bench the whole Go account: {msg}"
            );
        }
    }

    #[test]
    fn three_never_cool_failures_cool_briefly_and_success_resets() {
        let t0 = 1_700_000_000_000u64;
        let target = ModelRef {
            provider: "claude-bridge".into(),
            model: "claude-haiku-5-5".into(),
            variant: None,
            cost_per_1k: None,
        };
        let e = UpstreamError::at(500, ErrorClass::Server, "bridge child exited 1");
        let mut walk = FailoverWalk::default();
        assert_eq!(walk.apply_failure(&e, &target, 3, t0), None);
        walk.apply_failure(&e, &target, 3, t0);
        assert!(!walk.is_cooled(&target, t0), "two failures must not cool");
        let until = walk
            .apply_failure(&e, &target, 3, t0)
            .expect("third consecutive never-cool failure cools briefly");
        assert_eq!(until, t0 + DEFAULT_COOLDOWN_MS);
        assert!(walk.is_cooled(&target, t0));
        // A success resets the streak: an isolated failure after it
        // does not re-cool until the brief cooldown has expired and a
        // fresh streak of three lands.
        walk.record_success(&target);
        let after = t0 + DEFAULT_COOLDOWN_MS + 1_000;
        assert_eq!(walk.apply_failure(&e, &target, 3, after), None);
        walk.apply_failure(&e, &target, 3, after);
        assert!(
            !walk.is_cooled(&target, after),
            "success must reset the never-cool streak"
        );
        let until2 = walk
            .apply_failure(&e, &target, 3, after)
            .expect("fresh streak of three re-cools");
        assert_eq!(until2, after + DEFAULT_COOLDOWN_MS);
    }

    // Issue 20: per-router cooldownMs is honored through the engine;
    // stated resets still win.
    #[test]
    fn router_cooldown_override_used_by_engine() {
        let t0 = 1_700_000_000_000u64;
        let mut walk = FailoverWalk::new(4);
        let a = cand("pa", "ma");
        let e = err(503, ErrorClass::Server, None, "boom");
        let until = walk
            .apply_failure_with_cooldown(&e, &a.r, 1, t0, 30_000)
            .expect("error class cools");
        assert_eq!(until, t0 + 30_000, "router cooldownMs replaces 240s");
        let stated = err(429, ErrorClass::RateLimited, Some(45), "rate limited");
        let b = cand("pb", "mb");
        let until = walk
            .apply_failure_with_cooldown(&stated, &b.r, 1, t0, 30_000)
            .expect("stated reset");
        assert_eq!(until, t0 + 45_000, "stated reset beats router cooldown");
    }

    // Issue 13/20: OpenRouter free-model 429 benches the account (long),
    // snapshot exposes model/provider entries, and observed siblings get
    // published floors.
    #[test]
    fn free_model_limit_benches_and_snapshot_exposes_cooldowns() {
        use crate::adapter::ShareTracker;
        let t0 = 1_700_000_000_000u64;
        let hit = ModelRef {
            provider: "openrouter".into(),
            model: "free/model-a".into(),
            variant: None,
            cost_per_1k: None,
        };
        let sibling = ModelRef {
            provider: "openrouter".into(),
            model: "free/model-b".into(),
            variant: None,
            cost_per_1k: None,
        };
        let mut walk = FailoverWalk::new(4);
        walk.observe_candidate(&hit);
        walk.observe_candidate(&sibling);
        let e = UpstreamError {
            status: Some(429),
            retry_after_s: None,
            class: ErrorClass::RateLimited,
            message: "Rate limit exceeded: free-models-per-day".into(),
            pre_commit: true,
        };
        let until = walk.apply_failure(&e, &hit, 1, t0).expect("free limit benches");
        assert!(until >= t0 + LONG_RESET_ACCOUNT_BENCH_S * 1000);
        assert!(walk.is_cooled(&sibling, t0), "account bench covers sibling");
        let snap = walk.snapshot(t0);
        assert!(
            snap.iter().any(|c| c.scope == "provider" && c.ref_ == "openrouter" && c.reason == "account"),
            "provider bench in snapshot: {snap:?}"
        );
        assert!(
            snap.iter().any(|c| c.scope == "model" && c.ref_.contains("model-a")),
            "model cooldown in snapshot: {snap:?}"
        );
        assert!(walk.snapshot(t0 + until + 1).is_empty(), "expired hides from snapshot");
        let share = ShareTracker::new();
        walk.sync_to_share(&share);
        assert!(
            share.cooldown_floor_until(&sibling).is_some_and(|u| u == until),
            "observed sibling gets a published floor"
        );
    }

    // Issue 13: OpenRouter free markers are limit-exhaustion wording.
    #[test]
    fn free_model_markers_are_limit_exhaustion() {
        assert!(crate::upstream::is_limit_exhaustion("free-models-per-day limit"));
        assert!(crate::upstream::is_limit_exhaustion("Free model limit reached"));
        assert!(crate::upstream::is_free_model_limit("Rate limit exceeded: free-models-per-day"));
        assert!(!crate::upstream::is_free_model_limit("rate limit exceeded"));
    }
}
