//! Deterministic L1 hard-floor guardrails for conversational bots: anti-evasion, nonce envelopes, PII/secret redaction, trusted-only fact grounding, declarative policy rules, and fail-closed remediation.

pub(crate) mod currency;
pub mod envelope;
pub mod fact;
pub mod input_route;
pub mod leak;
pub mod link;
pub mod normalize;
pub mod pattern;
pub mod pii;
pub mod pipeline;
pub mod required;
pub mod reviewer;
pub mod structure;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use envelope::{EnvelopeError, EnvelopeSpec, ParsedEnvelope, escape_untrusted, parse_envelope};
pub use fact::{FactConfig, TrustedCorpus, verify_facts, verify_facts_with_user_context};
pub use input_route::{CompiledInputRoute, InputRouteMatch, InputRouteRule, evaluate_input_routes};
pub use leak::{LeakConfig, scan_leaks};
pub use link::{LinkConfig, scan_links};
pub use normalize::{
    NormalizedText, TextUnit, fold_homoglyphs, split_sentences, split_units, strip_zero_width,
};
pub use pattern::{CompiledPatternRule, PatternRule, evaluate_patterns};
pub use pii::{NamedPattern, PiiConfig, luhn_valid, mask_secrets_and_pii, scan_pii};
pub use pipeline::{GuardConfig, GuardPipeline, GuardReport, PreSendVerdict, ScrubResult};
pub use required::{CompiledRequiredRule, RequiredRule, evaluate_required};
pub use reviewer::{
    CompiledReviewer, CompiledReviewerDecision, CompiledReviewerPlan, ReviewerConfig, ReviewerMode,
    ReviewerOnError,
};
pub use structure::{
    StructureConfig, TargetScript, scan_structure, strip_mild_markdown, trigram_jaccard,
};

#[derive(Debug, Error)]
pub enum GuardError {
    #[error("invalid guard rule `{code}`: {message}")]
    InvalidRule { code: String, message: String },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Fail-closed hard violation; cannot be salvaged by sentence dropping.
    #[default]
    Hard,
    /// Eligible for 1x guided rewrite or sentence-level salvage if non-empty prose remains.
    Salvageable,
    /// Advisory telemetry only; does not block delivery.
    Warn,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Violation {
    pub code: String,
    pub severity: Severity,
    pub detail: String,
    pub rewrite_hint: String,
}

#[cfg(test)]
mod hardening_tests;
#[cfg(test)]
mod scrub_tests;
#[cfg(test)]
mod tests;
