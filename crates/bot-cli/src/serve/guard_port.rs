//! Host adapter loading profile/agent `guard.yaml` rules into compiled `bot_guard::GuardPipeline`s.

use bot_core::{
    guard::{
        GuardCheckResult, GuardEvidence, GuardPort, GuardScrub, GuardVerdict, InputRouteHit,
        ReviewerDecision, ReviewerPlan,
    },
    id::{AgentId, ProfileId},
    profile::ProfileCatalog,
};
use bot_guard::{CompiledReviewerDecision, GuardConfig, GuardPipeline, Severity, TrustedCorpus};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

/// Compiled L1 guard pipelines keyed by `(profile_id, optional_agent_id)`.
pub struct HostGuard {
    pipelines: BTreeMap<(String, Option<String>), GuardPipeline>,
}

impl HostGuard {
    /// Discovers and compiles optional `guard.yaml` files across loaded profiles and agents.
    pub fn load(
        profiles_root: &Path,
        catalog: &dyn ProfileCatalog,
    ) -> Result<Option<Self>, String> {
        let mut pipelines = BTreeMap::new();
        for (profile_id, snapshot) in catalog.active().iter() {
            let profile_dir = profiles_root.join(&profile_id.0);
            let root_guard = profile_dir.join("guard.yaml");
            if root_guard.is_file() {
                let pipeline = load_pipeline(&root_guard)?;
                pipelines.insert((profile_id.0.clone(), None), pipeline);
            }
            for agent_id in snapshot.agents.keys() {
                let agent_guard = agent_dir(&profile_dir, &agent_id.0).join("guard.yaml");
                if agent_guard.is_file() {
                    let pipeline = load_pipeline(&agent_guard)?;
                    pipelines.insert((profile_id.0.clone(), Some(agent_id.0.clone())), pipeline);
                }
            }
        }
        Ok((!pipelines.is_empty()).then_some(Self { pipelines }))
    }

    fn resolve(&self, profile: &ProfileId, agent: &AgentId) -> Option<&GuardPipeline> {
        self.pipelines
            .get(&(profile.0.clone(), Some(agent.0.clone())))
            .or_else(|| self.pipelines.get(&(profile.0.clone(), None)))
    }

    /// Validates that every configured `reviewer.model` alias is permitted by the host for its profile.
    pub fn validate_models(&self, allowed: &BTreeMap<String, BTreeSet<String>>) -> Vec<String> {
        let mut problems = Vec::new();
        for ((profile, agent), pipe) in &self.pipelines {
            let Some(model) = pipe.reviewer_model() else {
                continue;
            };
            let ok = allowed.get(profile).is_some_and(|set| set.contains(model));
            if !ok {
                let scope = agent.as_deref().unwrap_or("<profile>");
                problems.push(format!(
                    "guard.yaml ({profile}/{scope}): reviewer.model `{model}` is not allowed by host models.{profile}"
                ));
            }
        }
        problems
    }
}

fn load_pipeline(path: &Path) -> Result<GuardPipeline, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let val = bot_knowledge::yaml::parse_strict(&path.display().to_string(), &raw)
        .map_err(|e| e.to_string())?;
    let cfg: GuardConfig =
        serde_json::from_value(val).map_err(|e| format!("{}: {e}", path.display()))?;
    GuardPipeline::compile(cfg).map_err(|e| format!("{}: {e}", path.display()))
}

fn agent_dir(profile_dir: &Path, agent_id: &str) -> PathBuf {
    let mut path = profile_dir.to_path_buf();
    for seg in agent_id.split('/') {
        path = path.join("agents").join(seg);
    }
    path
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
        let parts: Vec<&'a str> = text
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
    fn enabled(&self, profile: &ProfileId, agent: &AgentId) -> bool {
        self.resolve(profile, agent).is_some()
    }

    fn check_input(
        &self,
        profile: &ProfileId,
        agent: &AgentId,
        input: &str,
    ) -> Option<InputRouteHit> {
        let pipe = self.resolve(profile, agent)?;
        let hit = pipe.check_input(input)?;
        Some(InputRouteHit {
            code: hit.code,
            response: hit.response,
        })
    }

    fn scrub(&self, profile: &ProfileId, agent: &AgentId, raw: &str) -> GuardScrub {
        match self.resolve(profile, agent) {
            Some(pipe) => {
                let res = pipe.scrub(raw, &[]);
                GuardScrub {
                    text: res.text,
                    applied_codes: res.applied_codes,
                }
            }
            None => GuardScrub {
                text: raw.to_owned(),
                applied_codes: Vec::new(),
            },
        }
    }

    fn check_draft(
        &self,
        profile: &ProfileId,
        agent: &AgentId,
        text: &str,
        evidence: &GuardEvidence,
    ) -> GuardCheckResult {
        let Some(pipe) = self.resolve(profile, agent) else {
            return GuardCheckResult {
                ok: true,
                has_hard_violation: false,
                violation_codes: Vec::new(),
                repair_prompt: String::new(),
            };
        };
        let corpus = to_corpus(evidence);
        let bubbles = split_bubbles(pipe, text);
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

    fn salvage(
        &self,
        profile: &ProfileId,
        agent: &AgentId,
        text: &str,
        evidence: &GuardEvidence,
    ) -> Option<String> {
        let pipe = self.resolve(profile, agent)?;
        let corpus = to_corpus(evidence);
        pipe.salvage_with_context(text, &corpus, &evidence.user_messages)
    }

    fn reviewer_plan(
        &self,
        profile: &ProfileId,
        agent: &AgentId,
        draft: &str,
        evidence: &GuardEvidence,
        used_tools: bool,
    ) -> Option<ReviewerPlan> {
        let pipe = self.resolve(profile, agent)?;
        let corpus = to_corpus(evidence);
        let plan = pipe.build_reviewer_plan(&evidence.user_messages, &corpus, draft, used_tools)?;
        Some(ReviewerPlan {
            model: plan.model,
            system: plan.system,
            prompt: plan.prompt,
        })
    }

    fn parse_reviewer_reply(
        &self,
        profile: &ProfileId,
        agent: &AgentId,
        raw: &str,
    ) -> Option<ReviewerDecision> {
        let pipe = self.resolve(profile, agent)?;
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
        agent: &AgentId,
        text: &str,
        evidence: &GuardEvidence,
    ) -> GuardVerdict {
        let Some(pipe) = self.resolve(profile, agent) else {
            return GuardVerdict::Allow(text.to_owned());
        };
        let corpus = to_corpus(evidence);
        let bubbles = split_bubbles(pipe, text);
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

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::{
        id::Revision,
        profile::{Agent, Policy, Snapshot},
    };
    use std::{collections::BTreeSet, sync::Arc};

    struct OneProfile(BTreeMap<ProfileId, Arc<Snapshot>>);
    impl ProfileCatalog for OneProfile {
        fn active(&self) -> Arc<BTreeMap<ProfileId, Arc<Snapshot>>> {
            Arc::new(self.0.clone())
        }
        fn current(&self, id: &ProfileId) -> Option<Arc<Snapshot>> {
            self.0.get(id).cloned()
        }
        fn lookup(&self, id: &ProfileId, _: &Revision) -> Option<Arc<Snapshot>> {
            self.0.get(id).cloned()
        }
    }

    #[test]
    fn loads_guard_yaml_blocks_ungrounded_currency_and_allows_verified_facts() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        fs::create_dir_all(profiles.join("support")).unwrap();
        fs::write(
            profiles.join("support/guard.yaml"),
            r#"strip_mild_markdown: true
fallback_message: "Checking with our team shortly."
facts:
  check_currency: true
leaks:
  tool_names:
    - knowledge.search
"#,
        )
        .unwrap();
        let snap = Snapshot {
            id: ProfileId("support".into()),
            revision: Revision("r1".into()),
            policy_revision: Revision("p1".into()),
            timezone: "UTC".into(),
            model: "assistant".into(),
            root: AgentId("main".into()),
            agents: BTreeMap::from([(
                AgentId("main".into()),
                Agent {
                    description: String::new(),
                    parent: None,
                    model: "assistant".into(),
                    instructions: String::new(),
                    env: BTreeMap::new(),
                    scopes: BTreeSet::new(),
                    builtin: BTreeSet::new(),
                    skills: BTreeMap::new(),
                    knowledge: vec![],
                    memory_seeds: vec![],
                    triggers: vec![],
                    tool_exposure: Default::default(),
                },
            )]),
            bindings: BTreeMap::new(),
            roles: BTreeMap::new(),
            members: BTreeMap::new(),
            super_admins: BTreeSet::new(),
            policy: Policy {
                scopes: BTreeSet::new(),
                agents: BTreeMap::new(),
                approve: BTreeSet::new(),
            },
            secrets: vec![],
        };
        let catalog = OneProfile(BTreeMap::from([(
            ProfileId("support".into()),
            Arc::new(snap),
        )]));

        let guard = HostGuard::load(&profiles, &catalog)
            .unwrap()
            .expect("guard loaded");
        let pid = ProfileId("support".into());
        let aid = AgentId("main".into());
        assert!(guard.enabled(&pid, &aid));

        let evidence = GuardEvidence {
            trusted_docs: vec!["배송비는 3,000원입니다.".into()],
            trusted_tool_results: vec![],
            recent_bot_turns: vec![],
            user_messages: vec![],
        };
        // Verified figure passes cleanly.
        assert!(matches!(
            guard.check_pre_send(&pid, &aid, "배송비는 3,000원이에요.", &evidence),
            GuardVerdict::Allow(_)
        ));
        // Ungrounded figure + tool leak blocks fail-closed to fallback.
        let blocked = guard.check_pre_send(
            &pid,
            &aid,
            "knowledge.search 결과 배송비는 5,000원입니다.",
            &evidence,
        );
        match blocked {
            GuardVerdict::Block {
                fallback,
                violation_codes,
            } => {
                assert_eq!(fallback, "Checking with our team shortly.");
                assert!(violation_codes.iter().any(|c| c == "ungrounded_currency"));
                assert!(violation_codes.iter().any(|c| c == "internal_leak_tool"));
            }
            GuardVerdict::Allow(other) => panic!("expected block, got allow: {other}"),
        }
    }

    #[test]
    fn scrub_preserves_bubbles_and_enforces_max_bubbles() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        fs::create_dir_all(profiles.join("chat")).unwrap();
        fs::write(
            profiles.join("chat/guard.yaml"),
            r#"strip_mild_markdown: true
structure:
  max_bubbles: 2
"#,
        )
        .unwrap();
        let snap = Snapshot {
            id: ProfileId("chat".into()),
            revision: Revision("r1".into()),
            policy_revision: Revision("p1".into()),
            timezone: "UTC".into(),
            model: "assistant".into(),
            root: AgentId("main".into()),
            agents: BTreeMap::from([(
                AgentId("main".into()),
                Agent {
                    description: String::new(),
                    parent: None,
                    model: "assistant".into(),
                    instructions: String::new(),
                    env: BTreeMap::new(),
                    scopes: BTreeSet::new(),
                    builtin: BTreeSet::new(),
                    skills: BTreeMap::new(),
                    knowledge: vec![],
                    memory_seeds: vec![],
                    triggers: vec![],
                    tool_exposure: Default::default(),
                },
            )]),
            bindings: BTreeMap::new(),
            roles: BTreeMap::new(),
            members: BTreeMap::new(),
            super_admins: BTreeSet::new(),
            policy: Policy {
                scopes: BTreeSet::new(),
                agents: BTreeMap::new(),
                approve: BTreeSet::new(),
            },
            secrets: vec![],
        };
        let catalog = OneProfile(BTreeMap::from([(ProfileId("chat".into()), Arc::new(snap))]));
        let guard = HostGuard::load(&profiles, &catalog).unwrap().unwrap();
        let pid = ProfileId("chat".into());
        let aid = AgentId("main".into());
        let ev = GuardEvidence::default();

        // Scrub keeps `\n\n` bubble breaks while stripping mild markdown.
        let scrubbed = guard.scrub(&pid, &aid, "**확인**했어요.\n\n오늘 출고 예정이에요.");
        assert_eq!(scrubbed.text, "확인했어요.\n\n오늘 출고 예정이에요.");
        assert!(guard.check_draft(&pid, &aid, &scrubbed.text, &ev).ok);

        // 3 bubbles exceeds max_bubbles: 2.
        let too_many = guard.check_draft(&pid, &aid, "첫째.\n\n둘째.\n\n셋째.", &ev);
        assert!(!too_many.ok);
        assert!(
            too_many
                .violation_codes
                .iter()
                .any(|c| c == "too_many_bubbles")
        );
    }
}
