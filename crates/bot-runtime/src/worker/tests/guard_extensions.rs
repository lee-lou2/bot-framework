//! Worker unit tests for pre-LLM input fast-path routes and L2 cross-family reviewer mediation.

use super::fakes::{Rig, ScriptedModel, agent_run, lock, rig, say};
use crate::{Outcome, model::ModelError};
use bot_core::{
    guard::{
        GuardCheckResult, GuardEvidence, GuardPort, GuardScrub, GuardVerdict, InputRouteHit,
        ReviewerDecision, ReviewerPlan,
    },
    id::{AgentId, ProfileId, Revision},
    trace::{Val, key},
};
use serde_json::Value;
use std::sync::Arc;

fn finished_text(r: &Rig) -> String {
    let state = lock(&r.runs.state);
    let finish = state.finished.last().expect("run should have finished");
    serde_json::from_str::<Value>(&finish.result.0).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned()
}

struct InputAndReviewerGuard {
    route_hit: Option<InputRouteHit>,
    reviewer_reply: Option<ReviewerDecision>,
    hard_token: &'static str,
}

impl GuardPort for InputAndReviewerGuard {
    fn enabled(&self, _: &ProfileId, _: &Revision, _: &AgentId) -> bool {
        true
    }
    fn check_input(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        _: &str,
    ) -> Option<InputRouteHit> {
        self.route_hit.clone()
    }
    fn scrub(&self, _: &ProfileId, _: &Revision, _: &AgentId, raw: &str) -> GuardScrub {
        GuardScrub {
            text: raw.to_owned(),
            applied_codes: Vec::new(),
        }
    }
    fn check_draft(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        text: &str,
        _: &GuardEvidence,
    ) -> GuardCheckResult {
        let bad = text.contains(self.hard_token);
        GuardCheckResult {
            ok: !bad,
            has_hard_violation: bad,
            violation_codes: if bad {
                vec!["hard_tok".into()]
            } else {
                Vec::new()
            },
            repair_prompt: String::new(),
        }
    }
    fn salvage(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        _: &str,
        _: &GuardEvidence,
    ) -> Option<String> {
        None
    }
    fn reviewer_plan(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        _: &str,
        _: &GuardEvidence,
        _: bool,
    ) -> Option<ReviewerPlan> {
        self.reviewer_reply.as_ref().map(|_| ReviewerPlan {
            model: "assistant".into(),
            system: "Review".into(),
            prompt: "Audit".into(),
            timeout_secs: 12,
            on_error: bot_core::guard::ReviewerOnError::FailOpen,
        })
    }
    fn parse_reviewer_reply(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        _: &str,
    ) -> Option<ReviewerDecision> {
        self.reviewer_reply.clone()
    }
    fn check_pre_send(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        text: &str,
        _: &GuardEvidence,
    ) -> GuardVerdict {
        if text.contains(self.hard_token) {
            GuardVerdict::Block {
                fallback: "Fallback".into(),
                violation_codes: vec!["hard_tok".into()],
            }
        } else {
            GuardVerdict::Allow(text.to_owned())
        }
    }
}

#[tokio::test]
async fn input_route_fast_path_skips_model_and_records_span() {
    let model = ScriptedModel::new(vec![say("must never be called")]);
    let model_ref = model.clone();
    let mut r = rig(model);
    r.worker = r.worker.with_guard(Arc::new(InputAndReviewerGuard {
        route_hit: Some(InputRouteHit {
            code: "safety_hazard".into(),
            response: "Please stop using the product and consult a doctor.".into(),
        }),
        reviewer_reply: None,
        hard_token: "FORBIDDEN",
    }));

    assert_eq!(r.worker.execute(agent_run("r1")).await, Outcome::Succeeded);
    assert_eq!(
        finished_text(&r),
        "Please stop using the product and consult a doctor."
    );
    assert_eq!(lock(&model_ref.requests).len(), 0);
    {
        let spans = lock(&r.spans.0);
        let guard_span = spans.iter().find(|s| s.name == "worker.guard").unwrap();
        assert!(
            guard_span
                .attrs
                .iter()
                .any(|(k, v)| *k == key::BOT_GUARD_OUTCOME && *v == Val::Str("input_routed".into()))
        );
    }

    // If an input_route static response fails check_pre_send (e.g. mixed intent missing a required disclosure),
    // it must fall through to the model instead of bypassing check_pre_send.
    let model2 = ScriptedModel::new(vec![say("Verified full model reply.")]);
    let model2_ref = model2.clone();
    let mut r2 = rig(model2);
    r2.worker = r2.worker.with_guard(Arc::new(InputAndReviewerGuard {
        route_hit: Some(InputRouteHit {
            code: "safety_hazard".into(),
            response: "Static reply missing disclosure FORBIDDEN.".into(),
        }),
        reviewer_reply: None,
        hard_token: "FORBIDDEN",
    }));
    assert_eq!(
        r2.worker.execute(agent_run("r1b")).await,
        Outcome::Succeeded
    );
    assert_eq!(finished_text(&r2), "Verified full model reply.");
    assert_eq!(lock(&model2_ref.requests).len(), 1);
}

#[tokio::test]
async fn l2_reviewer_revises_cleanly_and_rejects_l1_regressing_rewrites() {
    let model = ScriptedModel::new(vec![
        say("Initial draft missing coupon deduction."),
        say(r#"{"verdict":"revise","issues":["coupon"],"fix_hint":"Deduct 90,000 KRW"}"#),
        say("After deducting the 90,000 KRW coupon, the total is 99,000 KRW."),
    ]);
    let mut r = rig(model);
    r.worker = r.worker.with_guard(Arc::new(InputAndReviewerGuard {
        route_hit: None,
        reviewer_reply: Some(ReviewerDecision::Revise {
            issues: vec!["coupon".into()],
            fix_hint: "Deduct 90,000 KRW".into(),
        }),
        hard_token: "FORBIDDEN",
    }));
    assert_eq!(r.worker.execute(agent_run("r1")).await, Outcome::Succeeded);
    assert_eq!(
        finished_text(&r),
        "After deducting the 90,000 KRW coupon, the total is 99,000 KRW."
    );
    {
        let spans = lock(&r.spans.0);
        let guard_span = spans.iter().find(|s| s.name == "worker.guard").unwrap();
        assert!(guard_span.attrs.iter().any(|(k, v)| {
            *k == key::BOT_GUARD_OUTCOME && *v == Val::Str("reviewer_revised_ok".into())
        }));
    }

    // Reviewer rewrite introducing an L1 hard violation must not replace the L1-verified draft.
    let model2 = ScriptedModel::new(vec![
        say("Clean verified draft."),
        say(r#"{"verdict":"revise","issues":["x"],"fix_hint":"Edit"}"#),
        say("Broken rewrite with FORBIDDEN token."),
    ]);
    let mut r2 = rig(model2);
    r2.worker = r2.worker.with_guard(Arc::new(InputAndReviewerGuard {
        route_hit: None,
        reviewer_reply: Some(ReviewerDecision::Revise {
            issues: vec!["x".into()],
            fix_hint: "Edit".into(),
        }),
        hard_token: "FORBIDDEN",
    }));
    assert_eq!(r2.worker.execute(agent_run("r2")).await, Outcome::Succeeded);
    assert_eq!(finished_text(&r2), "Clean verified draft.");
}

#[tokio::test]
async fn l2_reviewer_respects_timeout_and_trips_circuit_breaker_after_transient_failures() {
    let model = ScriptedModel::new(vec![
        say("Draft 1"),
        Err(ModelError::Timeout),
        say("Draft 2"),
        Err(ModelError::Timeout),
        say("Draft 3"),
        Err(ModelError::Timeout),
        // Breaker is now open: run 4 must skip the reviewer call entirely.
        say("Draft 4"),
    ]);
    let model_ref = model.clone();
    let mut r = rig(model);
    r.worker = r.worker.with_guard(Arc::new(InputAndReviewerGuard {
        route_hit: None,
        reviewer_reply: Some(ReviewerDecision::Pass),
        hard_token: "FORBIDDEN",
    }));

    for id in ["cb1", "cb2", "cb3", "cb4"] {
        assert_eq!(r.worker.execute(agent_run(id)).await, Outcome::Succeeded);
    }
    assert_eq!(finished_text(&r), "Draft 4");
    let reqs = model_ref.requests();
    // 3 runs x (1 primary + 1 reviewer) + 1 run x (1 primary, reviewer skipped) = 7 requests.
    assert_eq!(reqs.len(), 7);
    // Reviewer request limits must honor ReviewerPlan::timeout_secs (12s).
    assert_eq!(reqs[1].limits.total, std::time::Duration::from_secs(12));
}

struct StructuredGuard {
    reviewer_reply: Option<ReviewerDecision>,
    hard_token: &'static str,
    fallback: &'static str,
}

impl GuardPort for StructuredGuard {
    fn enabled(&self, _: &ProfileId, _: &Revision, _: &AgentId) -> bool {
        true
    }
    fn structured_output(&self, _: &ProfileId, _: &Revision, _: &AgentId) -> bool {
        true
    }
    fn scrub(&self, _: &ProfileId, _: &Revision, _: &AgentId, raw: &str) -> GuardScrub {
        GuardScrub {
            text: raw.to_owned(),
            applied_codes: Vec::new(),
        }
    }
    fn check_draft(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        text: &str,
        _: &GuardEvidence,
    ) -> GuardCheckResult {
        let bad = !self.hard_token.is_empty() && text.contains(self.hard_token);
        GuardCheckResult {
            ok: !bad,
            has_hard_violation: bad,
            violation_codes: if bad {
                vec!["hard_tok".into()]
            } else {
                Vec::new()
            },
            repair_prompt: if bad {
                "Revise the draft to remove forbidden token.\nPreserve the exact required JSON output schema; output ONLY valid JSON with no markdown fences or prose.".into()
            } else {
                String::new()
            },
        }
    }
    fn salvage(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        _: &str,
        _: &GuardEvidence,
    ) -> Option<String> {
        None
    }
    fn reviewer_plan(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        _: &str,
        _: &GuardEvidence,
        _: bool,
    ) -> Option<ReviewerPlan> {
        self.reviewer_reply.as_ref().map(|_| ReviewerPlan {
            model: "assistant".into(),
            system: "Review".into(),
            prompt: "Audit".into(),
            timeout_secs: 15,
            on_error: bot_core::guard::ReviewerOnError::FailOpen,
        })
    }
    fn parse_reviewer_reply(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        _: &str,
    ) -> Option<ReviewerDecision> {
        self.reviewer_reply.clone()
    }
    fn check_pre_send(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        text: &str,
        _: &GuardEvidence,
    ) -> GuardVerdict {
        if !self.hard_token.is_empty() && text.contains(self.hard_token) {
            GuardVerdict::Block {
                fallback: self.fallback.to_owned(),
                violation_codes: vec!["hard_tok".into()],
            }
        } else {
            GuardVerdict::Allow(text.to_owned())
        }
    }
}

#[tokio::test]
async fn l1_guided_rewrite_preserves_structured_json_and_rejects_prose_rewrites() {
    let invalid_draft = r#"{"mode":"draft_needs_edit","suggestions":[{"reply_text":"FORBIDDEN"}]}"#;
    let fenced_fixed = "```json\n{\"mode\":\"draft_needs_edit\",\"suggestions\":[{\"reply_text\":\"clean\"}]}\n```";
    let model = ScriptedModel::new(vec![say(invalid_draft), say(fenced_fixed)]);
    let mut r = rig(model);
    r.worker = r.worker.with_guard(Arc::new(StructuredGuard {
        reviewer_reply: None,
        hard_token: "FORBIDDEN",
        fallback: r#"{"mode":"cannot_recommend","suggestions":[]}"#,
    }));
    assert_eq!(
        r.worker.execute(agent_run("l1s1")).await,
        Outcome::Succeeded
    );
    assert_eq!(
        finished_text(&r),
        r#"{"mode":"draft_needs_edit","suggestions":[{"reply_text":"clean"}]}"#
    );
    {
        let spans = lock(&r.spans.0);
        let guard_span = spans.iter().find(|s| s.name == "worker.guard").unwrap();
        assert!(guard_span.attrs.iter().any(|(k, v)| {
            *k == key::BOT_GUARD_OUTCOME && *v == Val::Str("rewritten_ok".into())
        }));
    }

    // If the L1 rewrite drops JSON structure into plain prose (even without the forbidden token),
    // reject it so check_pre_send fails closed with the structured JSON fallback instead of shipping prose.
    let model2 = ScriptedModel::new(vec![
        say(invalid_draft),
        say("Hello, we are checking your shipping schedule."),
    ]);
    let mut r2 = rig(model2);
    r2.worker = r2.worker.with_guard(Arc::new(StructuredGuard {
        reviewer_reply: None,
        hard_token: "FORBIDDEN",
        fallback: r#"{"mode":"cannot_recommend","suggestions":[]}"#,
    }));
    assert_eq!(
        r2.worker.execute(agent_run("l1s2")).await,
        Outcome::Succeeded
    );
    assert_eq!(
        finished_text(&r2),
        r#"{"mode":"cannot_recommend","suggestions":[]}"#
    );
    {
        let spans = lock(&r2.spans.0);
        let guard_span = spans.iter().find(|s| s.name == "worker.guard").unwrap();
        assert!(
            guard_span
                .attrs
                .iter()
                .any(|(k, v)| *k == key::BOT_GUARD_OUTCOME && *v == Val::Str("blocked".into()))
        );
    }
}

#[tokio::test]
async fn l2_reviewer_preserves_structured_json_and_rejects_prose_rewrites() {
    let valid_draft = r#"{"mode":"draft_needs_edit","suggestions":[{"reply_text":"initial"}]}"#;
    let fenced_revised = "```json\n{\"mode\":\"draft_needs_edit\",\"suggestions\":[{\"reply_text\":\"revised\"}]}\n```";
    let model = ScriptedModel::new(vec![
        say(valid_draft),
        say(r#"{"verdict":"revise","issues":["date"],"fix_hint":"Remove unconfirmed date"}"#),
        say(fenced_revised),
    ]);
    let model_ref = model.clone();
    let mut r = rig(model);
    r.worker = r.worker.with_guard(Arc::new(StructuredGuard {
        reviewer_reply: Some(ReviewerDecision::Revise {
            issues: vec!["date".into()],
            fix_hint: "Remove unconfirmed date".into(),
        }),
        hard_token: "",
        fallback: r#"{"mode":"cannot_recommend","suggestions":[]}"#,
    }));
    assert_eq!(r.worker.execute(agent_run("sr1")).await, Outcome::Succeeded);
    assert_eq!(
        finished_text(&r),
        r#"{"mode":"draft_needs_edit","suggestions":[{"reply_text":"revised"}]}"#
    );
    let rewrite_req = &model_ref.requests()[2];
    let repair_msg = &rewrite_req.conversation.last().unwrap().text;
    assert!(
        repair_msg.contains("valid JSON") && !repair_msg.contains("customer-facing reply itself"),
        "structured_output repair prompt must demand JSON: {repair_msg}"
    );

    // If the model still ignores instructions and outputs plain prose, reject the rewrite
    // fail-safe and preserve the original L1-verified JSON draft.
    let model2 = ScriptedModel::new(vec![
        say(valid_draft),
        say(r#"{"verdict":"revise","issues":["date"],"fix_hint":"Remove unconfirmed date"}"#),
        say("Hello, we are checking your shipping schedule."),
    ]);
    let mut r2 = rig(model2);
    r2.worker = r2.worker.with_guard(Arc::new(StructuredGuard {
        reviewer_reply: Some(ReviewerDecision::Revise {
            issues: vec!["date".into()],
            fix_hint: "Remove unconfirmed date".into(),
        }),
        hard_token: "",
        fallback: r#"{"mode":"cannot_recommend","suggestions":[]}"#,
    }));
    assert_eq!(
        r2.worker.execute(agent_run("sr2")).await,
        Outcome::Succeeded
    );
    assert_eq!(finished_text(&r2), valid_draft);
}
