pub mod cache;
pub mod config;
pub mod decide;
pub mod machine;
pub mod struggle;
pub mod merged_config;
pub mod expand;
pub mod selector;
pub mod allowance;
pub mod panel_save;
pub mod ranking;

pub use crate::config::parse_config;
pub use crate::machine::step_json;
pub use crate::machine::step_json as step;

pub use crate::decide::{Decision, Input, Mechanical, TierProbs, TierRankedRow};

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// Optional caller-supplied price for est_cost; None -> est_cost 0.0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_per_1k: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Pin {
    pub provider: String,
    pub model: String,
    pub variant: Option<String>,
}

/// Canonical variant: the host reports unset variants as "default",
/// which is the same as no variant.
pub fn canon_variant(v: &Option<String>) -> Option<&str> {
    match v {
        Some(s) if s == "default" => None,
        Some(s) => Some(s.as_str()),
        None => None,
    }
}

pub fn canon_variant_owned(v: Option<String>) -> Option<String> {
    v.filter(|s| s != "default")
}

/// Why a strict `parse_ref` failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefError {
    MissingSlash,
    EmptyProvider,
    EmptyModel,
    EmptyVariant,
    MultipleVariantSeparators,
}

impl std::fmt::Display for RefError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            RefError::MissingSlash => "model ref has no '/' separator",
            RefError::EmptyProvider => "model ref has an empty provider",
            RefError::EmptyModel => "model ref has an empty model",
            RefError::EmptyVariant => "model ref has an empty variant after '#'",
            RefError::MultipleVariantSeparators => {
                "model ref has more than one '#' variant separator"
            }
        };
        f.write_str(msg)
    }
}

impl std::error::Error for RefError {}

/// Strictly parse a "provider/model[#variant]" ref (freeze a): split on
/// the FIRST '/'; provider and model must be non-empty; the model part
/// carries at most ONE '#', with a non-empty variant after it. Variant
/// "default" canonicalises to None (see `canon_variant`).
pub fn parse_ref(s: &str) -> Result<ModelRef, RefError> {
    let (provider, rest) = s.split_once('/').ok_or(RefError::MissingSlash)?;
    if provider.is_empty() {
        return Err(RefError::EmptyProvider);
    }
    let mut parts = rest.split('#');
    let model = parts.next().unwrap_or_default();
    if model.is_empty() {
        return Err(RefError::EmptyModel);
    }
    let variant = match parts.next() {
        None => None,
        Some(v) => {
            if parts.next().is_some() {
                return Err(RefError::MultipleVariantSeparators);
            }
            if v.is_empty() {
                return Err(RefError::EmptyVariant);
            }
            canon_variant_owned(Some(v.to_string()))
        }
    };
    Ok(ModelRef {
        provider: provider.to_string(),
        model: model.to_string(),
        variant,
        cost_per_1k: None,
    })
}

// Identity is provider+model+variant; cost_per_1k is pricing metadata.
impl PartialEq for ModelRef {
    fn eq(&self, other: &Self) -> bool {
        self.provider == other.provider
            && self.model == other.model
            && canon_variant(&self.variant) == canon_variant(&other.variant)
    }
}

impl From<&Pin> for ModelRef {
    fn from(p: &Pin) -> Self {
        ModelRef {
            provider: p.provider.clone(),
            model: p.model.clone(),
            variant: p.variant.clone(),
            cost_per_1k: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[allow(non_camel_case_types)]
pub enum Cause {
    JeV,
    Heuristic,
    Escalate,
    Deescalate,
    Keyword,
    UsageWeights,
}

/// The single JSON entry point: `decideJson(jsonString) -> jsonString`
/// (via the napi wrapper). There is deliberately no typed object export:
/// the typed conversion rejects present-but-null optional fields, so
/// nulls/missing keys are handled here by serde. The pure Rust core
/// remains available as `decide::decide` for Rust callers and tests.
/// Input/output are camelCase JSON (see decide.rs).
/// "Nothing available" is signalled by an empty model
/// (provider "" / model ""); see `decide::decide`.
pub fn decide_json(input_json: String) -> Result<String, String> {
    let input: Input =
        serde_json::from_str(&input_json).map_err(|e| e.to_string())?;
    let decision = self::decide::decide(input);
    serde_json::to_string(&decision).map_err(|e| e.to_string())
}
