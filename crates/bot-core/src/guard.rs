//! Port trait bridging deterministic L1 hard-floor guardrails into worker draft verification and fail-closed pre-send gating.

use crate::id::{AgentId, ProfileId, Revision};
use serde::{Deserialize, Serialize};

/// Generates a fresh 16-hex-character nonce for per-run output envelope isolation.
pub fn fresh_nonce() -> String {
    let hex = uuid::Uuid::new_v4().simple().to_string();
    hex[..16].to_owned()
}

/// Evidence passed to L1 fact/link verification.
/// `trusted_docs` and `trusted_tool_results` MUST contain ONLY verified system/tool evidence
/// (never raw user text or prior assistant turns). `user_messages` is kept strictly separate
/// as untrusted customer context for optional reference-amount arithmetic when configured.
#[derive(Clone, Debug, Default)]
pub struct GuardEvidence {
    pub trusted_docs: Vec<String>,
    pub trusted_tool_results: Vec<String>,
    pub recent_bot_turns: Vec<String>,
    pub user_messages: Vec<String>,
}

/// Result of deterministic pre-verify scrubbing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardScrub {
    pub text: String,
    pub applied_codes: Vec<String>,
}

/// Structured, PII-safe draft evaluation report returned by `GuardPort::check_draft`.
#[derive(Clone, Debug)]
pub struct GuardCheckResult {
    pub ok: bool,
    pub has_hard_violation: bool,
    /// Fixed vocabulary violation codes only (never raw PII or secrets).
    pub violation_codes: Vec<String>,
    /// Concise, PII-safe feedback injected for a single guided LLM rewrite pass.
    pub repair_prompt: String,
}

/// Final fail-closed pre-send verdict.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GuardVerdict {
    Allow(String),
    Block {
        fallback: String,
        violation_codes: Vec<String>,
    },
}

/// Deterministic pre-LLM input fast-path hit returned by `GuardPort::check_input`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InputRouteHit {
    pub code: String,
    pub response: String,
}

/// Failure policy when the optional L2 cross-family reviewer fails, times out, or hits breaker open.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewerOnError {
    #[default]
    FailOpen,
    Abstain,
    FailClosed,
}

/// PII-safe, fixed-vocabulary guard outcome metadata attached additively to `Finish.result["guard"]`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct GuardResultMeta {
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_code: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub codes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub envelope_stripped: bool,
}

/// Cross-family L2 reviewer prompt plan produced by `GuardPort::reviewer_plan`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewerPlan {
    pub model: String,
    pub system: String,
    pub prompt: String,
    pub timeout_secs: u64,
    pub on_error: ReviewerOnError,
}

/// Parsed L2 reviewer decision returned by `GuardPort::parse_reviewer_reply`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReviewerDecision {
    Pass,
    Revise {
        issues: Vec<String>,
        fix_hint: String,
    },
}

/// Deterministic L1 guard port (with optional input fast-path and L2 reviewer planning) implemented by host adapters.
/// Every lookup is pinned to the run's `(profile, revision)` so rolling agent-ID migrations never bypass historical guards.
pub trait GuardPort: Send + Sync {
    /// Returns true if `(profile, revision, agent)` has an active L1 guard configuration.
    fn enabled(&self, profile: &ProfileId, revision: &Revision, agent: &AgentId) -> bool;

    /// Evaluates pre-LLM deterministic input fast-path routes before any model call.
    fn check_input(
        &self,
        _profile: &ProfileId,
        _revision: &Revision,
        _agent: &AgentId,
        _input: &str,
    ) -> Option<InputRouteHit> {
        None
    }

    /// Deterministic structure-preserving pre-verify scrub.
    fn scrub(
        &self,
        profile: &ProfileId,
        revision: &Revision,
        agent: &AgentId,
        raw: &str,
    ) -> GuardScrub;

    /// Evaluates L1 hard-floor checks against trusted evidence only.
    fn check_draft(
        &self,
        profile: &ProfileId,
        revision: &Revision,
        agent: &AgentId,
        text: &str,
        evidence: &GuardEvidence,
    ) -> GuardCheckResult;

    /// Attempts structure-preserving sentence salvage when zero hard violations exist.
    fn salvage(
        &self,
        profile: &ProfileId,
        revision: &Revision,
        agent: &AgentId,
        text: &str,
        evidence: &GuardEvidence,
    ) -> Option<String>;

    /// Optionally prepares an L2 cross-family reviewer call after L1 draft verification passes.
    fn reviewer_plan(
        &self,
        _profile: &ProfileId,
        _revision: &Revision,
        _agent: &AgentId,
        _draft: &str,
        _evidence: &GuardEvidence,
        _used_tools: bool,
    ) -> Option<ReviewerPlan> {
        None
    }

    /// Parses a structured reviewer reply into `Pass` or `Revise`.
    fn parse_reviewer_reply(
        &self,
        _profile: &ProfileId,
        _revision: &Revision,
        _agent: &AgentId,
        _raw: &str,
    ) -> Option<ReviewerDecision> {
        None
    }

    /// Optional nonce-envelope namespace when `envelope_namespace` is enabled on this guard.
    fn envelope_namespace(
        &self,
        _profile: &ProfileId,
        _revision: &Revision,
        _agent: &AgentId,
    ) -> Option<String> {
        None
    }

    /// Strips nonce-tagged internal reasoning and extracts the customer section; fails closed with a fixed code on error.
    fn extract_envelope(
        &self,
        _profile: &ProfileId,
        _revision: &Revision,
        _agent: &AgentId,
        raw: &str,
        _nonce: &str,
    ) -> Result<String, &'static str> {
        Ok(raw.to_owned())
    }

    /// Returns true if `(profile, revision, agent)` emits structured JSON/YAML output that
    /// rewrites must preserve verbatim without converting to plain customer-facing prose.
    fn structured_output(
        &self,
        _profile: &ProfileId,
        _revision: &Revision,
        _agent: &AgentId,
    ) -> bool {
        false
    }

    /// Configured fail-closed fallback message when a guard blocks outside `check_pre_send` (e.g. envelope or fail-closed reviewer).
    fn fallback_message(
        &self,
        _profile: &ProfileId,
        _revision: &Revision,
        _agent: &AgentId,
    ) -> Option<String> {
        None
    }

    /// Final fail-closed pre-send gate returning either verified text or a safe fallback + codes.
    fn check_pre_send(
        &self,
        profile: &ProfileId,
        revision: &Revision,
        agent: &AgentId,
        text: &str,
        evidence: &GuardEvidence,
    ) -> GuardVerdict;
}
