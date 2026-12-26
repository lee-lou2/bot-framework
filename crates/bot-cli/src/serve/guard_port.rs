//! Host adapter compiling revision-pinned profile/agent `guard.yaml` rules into `bot_guard::GuardPipeline`s.
//!
//! Reads `guard.yaml` directly from each pinned `Snapshot` rather than live disk so rolling agent-ID
//! migrations (e.g. `main/enduser` -> `enduser`) and live reloads never drop guards on historical runs.

use bot_core::{
    guard::{
        GuardCheckResult, GuardEvidence, GuardPort, GuardScrub, GuardVerdict, InputRouteHit,
        ReviewerDecision, ReviewerOnError, ReviewerPlan,
    },
    id::{AgentId, ProfileId, Revision},
    profile::{ProfileCatalog, Snapshot},
};
use bot_guard::{
    CompiledReviewerDecision, EnvelopeError, GuardConfig, GuardPipeline,
    ReviewerOnError as GuardReviewerOnError, Severity, TrustedCorpus,
};
use bot_profile::{ProfileSet, Registry};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, PoisonError, RwLock},
};

const UNAVAILABLE_FALLBACK: &str = "Temporarily unable to verify this reply. Please try again.";

type RevKey = (ProfileId, Revision);

#[derive(Default)]
struct RevisionGuards {
    profile: Option<Result<Arc<GuardPipeline>, String>>,
    agents: BTreeMap<AgentId, Result<Arc<GuardPipeline>, String>>,
}

enum Resolved {
    None,
    Ready(Arc<GuardPipeline>),
    Broken,
}

/// Revision-pinned L1 guard adapter backed by `ProfileCatalog` snapshots.
pub struct HostGuard {
    catalog: Arc<dyn ProfileCatalog>,
    cache: RwLock<BTreeMap<RevKey, Arc<RevisionGuards>>>,
}

impl HostGuard {
    /// Compiles and validates `guard.yaml` across all active and restored snapshots in `registry`.
    pub fn load(registry: Arc<Registry>) -> Result<Self, String> {
        let snaps = registry.snapshots();
        Self::from_catalog_and_snapshots(registry as Arc<dyn ProfileCatalog>, &snaps)
    }

    /// Compiles and validates every `guard.yaml` in `set` plus `reviewer.model` host allowlists.
    pub fn validate_set(
        set: &ProfileSet,
        allowed: &BTreeMap<String, BTreeSet<String>>,
    ) -> Result<(), String> {
        let mut problems = Vec::new();
        for snap in set.active().values() {
            let rev = compile_snapshot(snap, true)?;
            collect_model_problems(&snap.id.0, &rev, allowed, &mut problems);
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    fn from_catalog_and_snapshots(
        catalog: Arc<dyn ProfileCatalog>,
        snapshots: &[Arc<Snapshot>],
    ) -> Result<Self, String> {
        let mut cache = BTreeMap::new();
        for snap in snapshots {
            let compiled = compile_snapshot(snap, true)?;
            cache.insert((snap.id.clone(), snap.revision.clone()), Arc::new(compiled));
        }
        Ok(Self {
            catalog,
            cache: RwLock::new(cache),
        })
    }

    /// Validates that every configured `reviewer.model` alias is permitted by the host for its profile.
    pub fn validate_models(&self, allowed: &BTreeMap<String, BTreeSet<String>>) -> Vec<String> {
        let mut problems = Vec::new();
        let cache = self.cache.read().unwrap_or_else(PoisonError::into_inner);
        for ((profile, _), rev) in cache.iter() {
            collect_model_problems(&profile.0, rev, allowed, &mut problems);
        }
        problems
    }

    fn revision_guards(
        &self,
        profile: &ProfileId,
        revision: &Revision,
    ) -> Option<Arc<RevisionGuards>> {
        let key = (profile.clone(), revision.clone());
        if let Some(hit) = self
            .cache
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return Some(hit.clone());
        }
        let snap = self.catalog.lookup(profile, revision)?;
        let compiled = Arc::new(compile_snapshot(&snap, false).unwrap_or_default());
        let mut cache = self.cache.write().unwrap_or_else(PoisonError::into_inner);
        Some(cache.entry(key).or_insert(compiled).clone())
    }

    fn resolve(&self, profile: &ProfileId, revision: &Revision, agent: &AgentId) -> Resolved {
        let Some(rev) = self.revision_guards(profile, revision) else {
            return Resolved::Broken;
        };
        if let Some(entry) = rev.agents.get(agent) {
            return match entry {
                Ok(pipe) => Resolved::Ready(pipe.clone()),
                Err(_) => Resolved::Broken,
            };
        }
        match &rev.profile {
            Some(Ok(pipe)) => Resolved::Ready(pipe.clone()),
            Some(Err(_)) => Resolved::Broken,
            None => Resolved::None,
        }
    }
}

fn compile_snapshot(snap: &Snapshot, strict: bool) -> Result<RevisionGuards, String> {
    let mut out = RevisionGuards::default();
    if let Some(raw) = &snap.guard_yaml {
        let label = format!("{}/guard.yaml", snap.id.0);
        match compile_pipeline(&label, raw) {
            Ok(pipe) => out.profile = Some(Ok(Arc::new(pipe))),
            Err(err) if strict => return Err(err),
            Err(err) => out.profile = Some(Err(err)),
        }
    }
    for (agent_id, agent) in &snap.agents {
        if let Some(raw) = &agent.guard_yaml {
            let label = format!("{}/{}/guard.yaml", snap.id.0, agent.dir);
            match compile_pipeline(&label, raw) {
                Ok(pipe) => {
                    out.agents.insert(agent_id.clone(), Ok(Arc::new(pipe)));
                }
                Err(err) if strict => return Err(err),
                Err(err) => {
                    out.agents.insert(agent_id.clone(), Err(err));
                }
            }
        }
    }
    Ok(out)
}

fn collect_model_problems(
    profile: &str,
    rev: &RevisionGuards,
    allowed: &BTreeMap<String, BTreeSet<String>>,
    problems: &mut Vec<String>,
) {
    let mut check = |scope: &str, pipe: &GuardPipeline| {
        let Some(model) = pipe.reviewer_model() else {
            return;
        };
        if !allowed.get(profile).is_some_and(|set| set.contains(model)) {
            problems.push(format!(
                "guard.yaml ({profile}/{scope}): reviewer.model `{model}` is not allowed by host models.{profile}"
            ));
        }
    };
    if let Some(Ok(pipe)) = &rev.profile {
        check("<profile>", pipe);
    }
    for (agent, entry) in &rev.agents {
        if let Ok(pipe) = entry {
            check(&agent.0, pipe);
        }
    }
}

fn compile_pipeline(label: &str, raw: &str) -> Result<GuardPipeline, String> {
    let val = bot_knowledge::yaml::parse_strict(label, raw).map_err(|e| e.to_string())?;
    let cfg: GuardConfig = serde_json::from_value(val).map_err(|e| format!("{label}: {e}"))?;
    GuardPipeline::compile(cfg).map_err(|e| format!("{label}: {e}"))
}

fn to_corpus(evidence: &GuardEvidence) -> TrustedCorpus {
    let mut corpus = TrustedCorpus::default();
    for doc in &evidence.trusted_docs {
        corpus.add_trusted_doc(doc.clone());
    }
    for res in &evidence.trusted_tool_results {
        corpus.add_trusted_tool_result(res.clone());
    }
    corpus
}

fn split_bubbles<'a>(pipe: &GuardPipeline, text: &'a str) -> Vec<&'a str> {
    if pipe.config().structure.max_bubbles.is_some() {
        let parts: Vec<&str> = text
            .split("\n\n")
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if !parts.is_empty() {
            return parts;
        }
    }
    vec![text]
}

impl GuardPort for HostGuard {
    fn enabled(&self, profile: &ProfileId, revision: &Revision, agent: &AgentId) -> bool {
        !matches!(self.resolve(profile, revision, agent), Resolved::None)
    }

    fn check_input(
        &self,
        profile: &ProfileId,
        revision: &Revision,
        agent: &AgentId,
        input: &str,
    ) -> Option<InputRouteHit> {
        let Resolved::Ready(pipe) = self.resolve(profile, revision, agent) else {
            return None;
        };
        let hit = pipe.check_input(input)?;
        Some(InputRouteHit {
            code: hit.code,
            response: hit.response,
        })
    }

    fn scrub(
        &self,
        profile: &ProfileId,
        revision: &Revision,
        agent: &AgentId,
        raw: &str,
    ) -> GuardScrub {
        match self.resolve(profile, revision, agent) {
            Resolved::Ready(pipe) => {
                let res = pipe.scrub(raw, &[]);
                GuardScrub {
                    text: res.text,
                    applied_codes: res.applied_codes,
                }
            }
            Resolved::None | Resolved::Broken => GuardScrub {
                text: raw.to_owned(),
                applied_codes: Vec::new(),
            },
        }
    }

    fn check_draft(
        &self,
        profile: &ProfileId,
        revision: &Revision,
        agent: &AgentId,
        text: &str,
        evidence: &GuardEvidence,
    ) -> GuardCheckResult {
        match self.resolve(profile, revision, agent) {
            Resolved::None => GuardCheckResult {
                ok: true,
                has_hard_violation: false,
                violation_codes: Vec::new(),
                repair_prompt: String::new(),
            },
            Resolved::Broken => GuardCheckResult {
                ok: false,
                has_hard_violation: true,
                violation_codes: vec!["guard_unavailable".into()],
                repair_prompt: String::new(),
            },
            Resolved::Ready(pipe) => {
                let corpus = to_corpus(evidence);
                let bubbles = split_bubbles(&pipe, text);
                let report = pipe.check_draft_with_context(
                    &bubbles,
                    &corpus,
                    &evidence.recent_bot_turns,
                    &evidence.user_messages,
                );
                GuardCheckResult {
                    ok: report.ok,
                    has_hard_violation: report.has_hard_violation(),
                    violation_codes: report.violations.iter().map(|v| v.code.clone()).collect(),
                    repair_prompt: pipe.format_repair(&report),
                }
            }
        }
    }

    fn salvage(
        &self,
        profile: &ProfileId,
        revision: &Revision,
        agent: &AgentId,
        text: &str,
        evidence: &GuardEvidence,
    ) -> Option<String> {
        let Resolved::Ready(pipe) = self.resolve(profile, revision, agent) else {
            return None;
        };
        let corpus = to_corpus(evidence);
        pipe.salvage_with_context(text, &corpus, &evidence.user_messages)
    }

    fn reviewer_plan(
        &self,
        profile: &ProfileId,
        revision: &Revision,
        agent: &AgentId,
        draft: &str,
        evidence: &GuardEvidence,
        used_tools: bool,
    ) -> Option<ReviewerPlan> {
        let Resolved::Ready(pipe) = self.resolve(profile, revision, agent) else {
            return None;
        };
        let corpus = to_corpus(evidence);
        let plan = pipe.build_reviewer_plan(&evidence.user_messages, &corpus, draft, used_tools)?;
        let on_error = match plan.on_error {
            GuardReviewerOnError::FailOpen => ReviewerOnError::FailOpen,
            GuardReviewerOnError::Abstain => ReviewerOnError::Abstain,
            GuardReviewerOnError::FailClosed => ReviewerOnError::FailClosed,
        };
        Some(ReviewerPlan {
            model: plan.model,
            system: plan.system,
            prompt: plan.prompt,
            timeout_secs: plan.timeout_secs,
            on_error,
        })
    }

    fn structured_output(&self, profile: &ProfileId, revision: &Revision, agent: &AgentId) -> bool {
        matches!(self.resolve(profile, revision, agent), Resolved::Ready(pipe) if pipe.structured_output())
    }

    fn envelope_namespace(
        &self,
        profile: &ProfileId,
        revision: &Revision,
        agent: &AgentId,
    ) -> Option<String> {
        let Resolved::Ready(pipe) = self.resolve(profile, revision, agent) else {
            return None;
        };
        pipe.envelope_namespace().map(str::to_owned)
    }

    fn extract_envelope(
        &self,
        profile: &ProfileId,
        revision: &Revision,
        agent: &AgentId,
        raw: &str,
        nonce: &str,
    ) -> Result<String, &'static str> {
        match self.resolve(profile, revision, agent) {
            Resolved::None => Ok(raw.to_owned()),
            Resolved::Broken => Err("guard_unavailable"),
            Resolved::Ready(pipe) => {
                pipe.extract_enveloped_customer(raw, nonce)
                    .map_err(|err| match err {
                        EnvelopeError::ForeignTagLeak(_) => "envelope_foreign_tag",
                        _ => "envelope_invalid",
                    })
            }
        }
    }

    fn fallback_message(
        &self,
        profile: &ProfileId,
        revision: &Revision,
        agent: &AgentId,
    ) -> Option<String> {
        match self.resolve(profile, revision, agent) {
            Resolved::None => None,
            Resolved::Broken => Some(UNAVAILABLE_FALLBACK.to_owned()),
            Resolved::Ready(pipe) => Some(pipe.config().fallback_message.clone()),
        }
    }

    fn parse_reviewer_reply(
        &self,
        profile: &ProfileId,
        revision: &Revision,
        agent: &AgentId,
        raw: &str,
    ) -> Option<ReviewerDecision> {
        let Resolved::Ready(pipe) = self.resolve(profile, revision, agent) else {
            return None;
        };
        match pipe.parse_reviewer_reply(raw)? {
            CompiledReviewerDecision::Pass => Some(ReviewerDecision::Pass),
            CompiledReviewerDecision::Revise { issues, fix_hint } => {
                Some(ReviewerDecision::Revise { issues, fix_hint })
            }
        }
    }

    fn check_pre_send(
        &self,
        profile: &ProfileId,
        revision: &Revision,
        agent: &AgentId,
        text: &str,
        evidence: &GuardEvidence,
    ) -> GuardVerdict {
        match self.resolve(profile, revision, agent) {
            Resolved::None => GuardVerdict::Allow(text.to_owned()),
            Resolved::Broken => GuardVerdict::Block {
                fallback: UNAVAILABLE_FALLBACK.to_owned(),
                violation_codes: vec!["guard_unavailable".into()],
            },
            Resolved::Ready(pipe) => {
                let corpus = to_corpus(evidence);
                let bubbles = split_bubbles(&pipe, text);
                let report = pipe.check_draft_with_context(
                    &bubbles,
                    &corpus,
                    &evidence.recent_bot_turns,
                    &evidence.user_messages,
                );
                if report.ok {
                    GuardVerdict::Allow(text.to_owned())
                } else {
                    GuardVerdict::Block {
                        fallback: pipe.config().fallback_message.clone(),
                        violation_codes: report
                            .violations
                            .into_iter()
                            .filter(|v| v.severity != Severity::Warn)
                            .map(|v| v.code)
                            .collect(),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "guard_port_tests.rs"]
mod tests;
