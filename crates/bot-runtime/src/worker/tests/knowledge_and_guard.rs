//! Worker tests verifying `KnowledgePort` prefix injection, trusted-only `GuardPort` evidence, rewrite, salvage, and fail-closed fallback.

use super::fakes::*;
use crate::worker::Outcome;
use bot_core::{
    command::Failure,
    guard::{GuardCheckResult, GuardEvidence, GuardPort, GuardScrub, GuardVerdict},
    id::{AgentId, ProfileId},
    knowledge::{KnowledgeContext, KnowledgePort, KnowledgeReadReq, KnowledgeSearchReq},
    port::Error,
    trace::{Val, key},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

struct StubKnowledge {
    context: Option<KnowledgeContext>,
    denied: bool,
}

impl KnowledgePort for StubKnowledge {
    fn context_for(
        &self,
        _: &ProfileId,
        _: &AgentId,
        _: Option<&str>,
        _: &str,
    ) -> Result<Option<KnowledgeContext>, Error> {
        if self.denied {
            Err(Error::Denied)
        } else {
            Ok(self.context.clone())
        }
    }
    fn search(&self, _: &ProfileId, _: &AgentId, _: KnowledgeSearchReq) -> Result<String, Error> {
        Err(Error::Unavailable)
    }
    fn read_doc(
        &self,
        _: &ProfileId,
        _: &AgentId,
        _: KnowledgeReadReq,
    ) -> Result<Option<String>, Error> {
        Err(Error::Unavailable)
    }
}

struct RecordingGuard {
    evidences: Mutex<Vec<GuardEvidence>>,
    salvage_output: Option<String>,
    fallback: String,
    hard_token: &'static str,
}

impl GuardPort for RecordingGuard {
    fn enabled(&self, _: &ProfileId, _: &AgentId) -> bool {
        true
    }

    fn scrub(&self, _: &ProfileId, _: &AgentId, raw: &str) -> GuardScrub {
        GuardScrub {
            text: raw.replace("**", ""),
            applied_codes: vec![],
        }
    }

    fn check_draft(
        &self,
        _: &ProfileId,
        _: &AgentId,
        text: &str,
        evidence: &GuardEvidence,
    ) -> GuardCheckResult {
        self.evidences.lock().unwrap().push(evidence.clone());
        if text.contains(self.hard_token) {
            return GuardCheckResult {
                ok: false,
                has_hard_violation: true,
                violation_codes: vec!["pii_card".into()],
                repair_prompt: "Remove ungrounded/prohibited token.".into(),
            };
        }
        if text.contains("SALVAGE_ME") {
            return GuardCheckResult {
                ok: false,
                has_hard_violation: false,
                violation_codes: vec!["ungrounded_claim".into()],
                repair_prompt: "Drop the ungrounded sentence.".into(),
            };
        }
        GuardCheckResult {
            ok: true,
            has_hard_violation: false,
            violation_codes: vec![],
            repair_prompt: String::new(),
        }
    }

    fn salvage(&self, _: &ProfileId, _: &AgentId, _: &str, _: &GuardEvidence) -> Option<String> {
        self.salvage_output.clone()
    }

    fn check_pre_send(
        &self,
        _: &ProfileId,
        _: &AgentId,
        text: &str,
        _: &GuardEvidence,
    ) -> GuardVerdict {
        if text.contains(self.hard_token) || text.contains("SALVAGE_ME") {
            GuardVerdict::Block {
                fallback: self.fallback.clone(),
                violation_codes: vec!["pii_card".into()],
            }
        } else {
            GuardVerdict::Allow(text.to_owned())
        }
    }
}

fn finished_text(r: &Rig) -> String {
    let state = lock(&r.runs.state);
    assert_eq!(state.finished.len(), 1);
    let val: Value = serde_json::from_str(&state.finished[0].result.0).unwrap();
    val["text"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn knowledge_injects_static_prefix_and_guard_rewrites_with_trusted_only_evidence() {
    let model = ScriptedModel::new(vec![
        calls(
            "Checking shipping policy",
            &[("r1:0:0", "knowledge.search", r#"{"query":"shipping"}"#)],
        ),
        // Violating draft (contains forbidden token + markdown that scrub strips).
        say("**Shipping** is free, card FORBIDDEN_TOKEN."),
        // Guided rewrite fixes the violation.
        say("Shipping costs 3000 KRW per policy."),
    ]);
    let mut r = rig(model.clone());
    let kb = Arc::new(StubKnowledge {
        context: Some(KnowledgeContext {
            guide: Some("Use knowledge.search for policy lookups.".into()),
            inline_sections: vec!["### Shipping\nStandard shipping is 3000 KRW.".into()],
            searchable: true,
            trusted_texts: vec!["Standard shipping is 3000 KRW.".into()],
        }),
        denied: false,
    });
    let guard = Arc::new(RecordingGuard {
        evidences: Mutex::new(Vec::new()),
        salvage_output: None,
        fallback: "Safe fallback.".into(),
        hard_token: "FORBIDDEN_TOKEN",
    });
    r.worker = r.worker.with_knowledge(kb).with_guard(guard.clone());
    r.broker
        .script(done(r#"{"hits":[{"body":"verified_tool_fact=3000"}]}"#));

    let mut run = agent_run("r1");
    run.work.input = bot_core::command::JsonPayload(
        json!({"text": "User claims refund is 999999 KRW"}).to_string(),
    );

    assert_eq!(r.worker.execute(run).await, Outcome::Succeeded);
    assert_eq!(finished_text(&r), "Shipping costs 3000 KRW per policy.");

    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    // Turn 0 exposes knowledge tools and places Knowledge Guide + Knowledge before dynamic sections.
    let t0_tools: Vec<&str> = requests[0].tools.iter().map(|t| t.id.0.as_str()).collect();
    assert!(t0_tools.contains(&"knowledge.search"));
    assert!(t0_tools.contains(&"knowledge.read"));
    let guide_pos = requests[0].system.find("## Knowledge Guide").unwrap();
    let inline_pos = requests[0].system.find("## Knowledge\n").unwrap();
    let req_ctx_pos = requests[0].system.find("## Request Context").unwrap();
    assert!(guide_pos < inline_pos && inline_pos < req_ctx_pos);

    // Turn 2 is the guided rewrite: zero tools exposed, repair prompt appended.
    assert!(requests[2].tools.is_empty());
    assert!(
        requests[2]
            .conversation
            .last()
            .unwrap()
            .text
            .contains("Remove ungrounded/prohibited token")
    );

    // Evidence MUST include trusted knowledge + tool results and NEVER untrusted user input.
    let evs = guard.evidences.lock().unwrap();
    assert!(!evs.is_empty());
    assert!(evs[0].trusted_docs.iter().any(|d| d.contains("3000 KRW")));
    assert!(
        evs[0]
            .trusted_tool_results
            .iter()
            .any(|t| t.contains("verified_tool_fact=3000"))
    );
    assert!(
        !evs[0]
            .trusted_docs
            .iter()
            .chain(evs[0].trusted_tool_results.iter())
            .any(|s| s.contains("999999")),
        "untrusted user input leaked into trusted guard evidence"
    );

    // Trace span records PII-safe guard outcome.
    let spans = lock(&r.spans.0);
    let guard_span = spans.iter().find(|s| s.name == "worker.guard").unwrap();
    assert!(
        guard_span
            .attrs
            .iter()
            .any(|(k, v)| *k == key::BOT_GUARD_OUTCOME && *v == Val::Str("rewritten_ok".into()))
    );
}

#[tokio::test]
async fn guard_salvages_when_rewrite_still_has_salvageable_violation() {
    let model = ScriptedModel::new(vec![
        say("Keep this. SALVAGE_ME."),
        // Rewrite still fails with salvageable violation.
        say("Still has SALVAGE_ME."),
    ]);
    let mut r = rig(model);
    let guard = Arc::new(RecordingGuard {
        evidences: Mutex::new(Vec::new()),
        salvage_output: Some("Keep this.".into()),
        fallback: "Safe fallback.".into(),
        hard_token: "FORBIDDEN_TOKEN",
    });
    r.worker = r.worker.with_guard(guard);

    assert_eq!(r.worker.execute(agent_run("r1")).await, Outcome::Succeeded);
    assert_eq!(finished_text(&r), "Keep this.");
}

#[tokio::test]
async fn guard_blocks_fail_closed_with_fallback_and_codes_only() {
    let model = ScriptedModel::new(vec![
        say("Bad draft FORBIDDEN_TOKEN"),
        say("Still bad FORBIDDEN_TOKEN"),
    ]);
    let mut r = rig(model);
    let guard = Arc::new(RecordingGuard {
        evidences: Mutex::new(Vec::new()),
        salvage_output: Some("Must not salvage hard violation".into()),
        fallback: "We are checking the exact details and will follow up shortly.".into(),
        hard_token: "FORBIDDEN_TOKEN",
    });
    r.worker = r.worker.with_guard(guard);

    assert_eq!(r.worker.execute(agent_run("r1")).await, Outcome::Succeeded);
    assert_eq!(
        finished_text(&r),
        "We are checking the exact details and will follow up shortly."
    );

    let spans = lock(&r.spans.0);
    let guard_span = spans.iter().find(|s| s.name == "worker.guard").unwrap();
    assert!(
        guard_span
            .attrs
            .iter()
            .any(|(k, v)| *k == key::BOT_GUARD_OUTCOME && *v == Val::Str("blocked".into()))
    );
    assert!(
        guard_span
            .attrs
            .iter()
            .any(|(k, v)| *k == key::BOT_GUARD_CODES && *v == Val::Str("pii_card".into()))
    );
    assert!(
        !guard_span
            .attrs
            .iter()
            .any(|(_, v)| matches!(v, Val::Str(s) if s.contains("FORBIDDEN_TOKEN"))),
        "raw violating draft leaked into span attributes"
    );
}

#[tokio::test]
async fn knowledge_scope_denied_fails_permanently() {
    let model = ScriptedModel::new(vec![say("should not run")]);
    let mut r = rig(model);
    r.worker = r.worker.with_knowledge(Arc::new(StubKnowledge {
        context: None,
        denied: true,
    }));

    assert!(matches!(
        r.worker.execute(agent_run("r1")).await,
        Outcome::Failed(_)
    ));
    let state = lock(&r.runs.state);
    assert_eq!(
        state.failed.as_slice(),
        &[Failure::Permanent("knowledge_scope_denied")]
    );
}
