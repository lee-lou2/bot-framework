//! Port trait bridging deterministic L1 hard-floor guardrails into worker draft verification and fail-closed pre-send gating.

use crate::id::{AgentId, ProfileId};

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

/// Deterministic L1 guard port implemented by host adapters (e.g. `bot-guard` in `bot-cli`).
pub trait GuardPort: Send + Sync {
    /// Returns true if `(profile, agent)` has an active L1 guard configuration.
    fn enabled(&self, profile: &ProfileId, agent: &AgentId) -> bool;

    /// Deterministic structure-preserving pre-verify scrub.
    fn scrub(&self, profile: &ProfileId, agent: &AgentId, raw: &str) -> GuardScrub;

    /// Evaluates L1 hard-floor checks against trusted evidence only.
    fn check_draft(
        &self,
        profile: &ProfileId,
        agent: &AgentId,
        text: &str,
        evidence: &GuardEvidence,
    ) -> GuardCheckResult;

    /// Attempts structure-preserving sentence salvage when zero hard violations exist.
    fn salvage(
        &self,
        profile: &ProfileId,
        agent: &AgentId,
        text: &str,
        evidence: &GuardEvidence,
    ) -> Option<String>;

    /// Final fail-closed pre-send gate returning either verified text or a safe fallback + codes.
    fn check_pre_send(
        &self,
        profile: &ProfileId,
        agent: &AgentId,
        text: &str,
        evidence: &GuardEvidence,
    ) -> GuardVerdict;
}
