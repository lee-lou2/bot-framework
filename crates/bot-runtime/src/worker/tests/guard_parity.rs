//! Worker tests for VM CLI guard evidence parity, structured `Finish.result.guard` metadata, L2 `on_error` policies, and opt-in nonce envelopes.

use super::fakes::{Rig, ScriptedModel, agent_run, lock, rig, say};
use crate::{
    Outcome,
    model::{ModelError, ModelRequest, ModelRunner, ModelStep, RunnerKind, StepFuture},
};
use bot_core::{
    command::JsonPayload,
    guard::{
        GuardCheckResult, GuardEvidence, GuardPort, GuardScrub, GuardVerdict, InputRouteHit,
        ReviewerDecision, ReviewerOnError, ReviewerPlan,
    },
    id::{AgentId, CallId, ProfileId, Revision, ToolId},
    ledger::{CallPhase, CallRecord},
    trace::{Val, key},
};
use serde_json::Value;
use std::sync::{Arc, Mutex};

struct LoopModel {
    reply: String,
    seen_system: Mutex<Vec<String>>,
}

impl LoopModel {
    fn new(reply: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            reply: reply.into(),
            seen_system: Mutex::new(Vec::new()),
        })
    }
}

impl ModelRunner for LoopModel {
    fn kind(&self) -> RunnerKind {
        RunnerKind::Loop
    }
    fn step(&self, req: ModelRequest) -> StepFuture<'_> {
        lock(&self.seen_system).push(req.system);
        let reply = self.reply.clone();
        Box::pin(async move {
            Ok(ModelStep::Final {
                text: reply,
                usage: Default::default(),
                outcome: Default::default(),
            })
        })
    }
}

struct EvidenceCheckingGuard {
    required_needle: &'static str,
    on_error: ReviewerOnError,
    enable_reviewer: bool,
    reviewer_parse: Option<ReviewerDecision>,
    envelope_ns: Option<&'static str>,
    route_hit: Option<InputRouteHit>,
    seen_evidence: Mutex<Vec<GuardEvidence>>,
}

impl Default for EvidenceCheckingGuard {
    fn default() -> Self {
        Self {
            required_needle: "",
            on_error: ReviewerOnError::FailOpen,
            enable_reviewer: false,
            reviewer_parse: None,
            envelope_ns: None,
            route_hit: None,
            seen_evidence: Mutex::new(Vec::new()),
        }
    }
}

impl GuardPort for EvidenceCheckingGuard {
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
        evidence: &GuardEvidence,
    ) -> GuardCheckResult {
        lock(&self.seen_evidence).push(evidence.clone());
        let grounded = self.required_needle.is_empty()
            || !text.contains(self.required_needle)
            || evidence
                .trusted_tool_results
                .iter()
                .any(|blob| blob.contains(self.required_needle));
        GuardCheckResult {
            ok: grounded,
            has_hard_violation: !grounded,
            violation_codes: if grounded {
                Vec::new()
            } else {
                vec!["ungrounded_currency".into()]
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
        self.enable_reviewer.then(|| ReviewerPlan {
            model: "assistant".into(),
            system: "Review".into(),
            prompt: "Audit".into(),
            timeout_secs: 10,
            on_error: self.on_error,
        })
    }
    fn parse_reviewer_reply(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        _: &str,
    ) -> Option<ReviewerDecision> {
        self.reviewer_parse.clone()
    }
    fn envelope_namespace(&self, _: &ProfileId, _: &Revision, _: &AgentId) -> Option<String> {
        self.envelope_ns.map(str::to_owned)
    }
    fn extract_envelope(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        raw: &str,
        nonce: &str,
    ) -> Result<String, &'static str> {
        let Some(ns) = self.envelope_ns else {
            return Ok(raw.to_owned());
        };
        let open_i = format!("<{ns}-internal-{nonce}>");
        let close_i = format!("</{ns}-internal-{nonce}>");
        let open_c = format!("<{ns}-customer-{nonce}>");
        let close_c = format!("</{ns}-customer-{nonce}>");
        if !raw.contains(&open_i) || !raw.contains(&close_i) {
            return Err("envelope_invalid");
        }
        let Some(rest) = raw.split_once(&open_c).map(|(_, r)| r) else {
            return Err("envelope_invalid");
        };
        let Some((cust, _)) = rest.split_once(&close_c) else {
            return Err("envelope_invalid");
        };
        if cust.contains(&format!("<{ns}-")) {
            return Err("envelope_foreign_tag");
        }
        Ok(cust.trim().to_owned())
    }
    fn fallback_message(&self, _: &ProfileId, _: &Revision, _: &AgentId) -> Option<String> {
        Some("Safe fallback.".into())
    }
    fn check_pre_send(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        text: &str,
        evidence: &GuardEvidence,
    ) -> GuardVerdict {
        let grounded = self.required_needle.is_empty()
            || !text.contains(self.required_needle)
            || evidence
                .trusted_tool_results
                .iter()
                .any(|blob| blob.contains(self.required_needle));
        if grounded {
            GuardVerdict::Allow(text.to_owned())
        } else {
            GuardVerdict::Block {
                fallback: "Safe fallback.".into(),
                violation_codes: vec!["ungrounded_currency".into()],
            }
        }
    }
}

fn finish_json(r: &Rig) -> (Value, Value) {
    let state = lock(&r.runs.state);
    let finish = state.finished.last().expect("run should finish");
    let res: Value = serde_json::from_str(&finish.result.0).unwrap();
    let ans: Value = serde_json::from_str(&finish.answers[0].0).unwrap();
    (res, ans)
}

#[tokio::test]
async fn vm_cli_loop_run_loads_broker_done_results_for_fact_grounding_and_filters_errors() {
    // 1. Must pass: completed broker tool result in ledger grounds "$42".
    let model = LoopModel::new("Your verified total is $42.");
    let mut r = rig(model);
    let guard = Arc::new(EvidenceCheckingGuard {
        required_needle: "$42",
        ..Default::default()
    });
    r.worker = r.worker.with_guard(guard.clone());
    lock(&r.ledger.calls).insert(
        "c1".into(),
        CallRecord {
            call: CallId("c1".into()),
            tool: ToolId("orders.get".into()),
            args_sha256: [0; 32],
            phase: CallPhase::Done(JsonPayload(r#"{"total":"$42"}"#.into())),
        },
    );
    assert_eq!(r.worker.execute(agent_run("r1")).await, Outcome::Succeeded);
    let (res, ans) = finish_json(&r);
    assert_eq!(res["text"], "Your verified total is $42.");
    assert_eq!(res["guard"]["outcome"], "ok");
    assert_eq!(
        ans,
        serde_json::json!({"text": "Your verified total is $42."})
    );

    // 2. Must block: error envelopes (`isError: true`) and echoed `query` fields must never ground "$42".
    let model2 = LoopModel::new("Your verified total is $42.");
    let mut r2 = rig(model2);
    r2.worker = r2.worker.with_guard(Arc::new(EvidenceCheckingGuard {
        required_needle: "$42",
        ..Default::default()
    }));
    lock(&r2.ledger.calls).insert(
        "c_err".into(),
        CallRecord {
            call: CallId("c_err".into()),
            tool: ToolId("orders.get".into()),
            args_sha256: [0; 32],
            phase: CallPhase::Done(JsonPayload(r#"{"isError":true,"total":"$42"}"#.into())),
        },
    );
    lock(&r2.ledger.calls).insert(
        "c_echo".into(),
        CallRecord {
            call: CallId("c_echo".into()),
            tool: ToolId("orders.search".into()),
            args_sha256: [0; 32],
            phase: CallPhase::Done(JsonPayload(r#"{"query":"is it $42?","hits":[]}"#.into())),
        },
    );
    assert_eq!(r2.worker.execute(agent_run("r2")).await, Outcome::Succeeded);
    let (res2, ans2) = finish_json(&r2);
    assert_eq!(res2["text"], "Safe fallback.");
    assert_eq!(res2["guard"]["outcome"], "blocked");
    assert_eq!(
        res2["guard"]["codes"],
        serde_json::json!(["ungrounded_currency"])
    );
    assert_eq!(ans2, serde_json::json!({"text": "Safe fallback."}));
}

#[tokio::test]
async fn reviewer_on_error_honors_fail_open_abstain_and_fail_closed() {
    // Abstain: delivers L1-verified text while explicitly tagging metadata and trace span as `abstained`.
    let model_abstain = ScriptedModel::new(vec![
        say("Verified shipping is 2 days."),
        Err(ModelError::Timeout),
    ]);
    let mut r1 = rig(model_abstain);
    r1.worker = r1.worker.with_guard(Arc::new(EvidenceCheckingGuard {
        enable_reviewer: true,
        on_error: ReviewerOnError::Abstain,
        ..Default::default()
    }));
    assert_eq!(r1.worker.execute(agent_run("r1")).await, Outcome::Succeeded);
    let (res1, _) = finish_json(&r1);
    assert_eq!(res1["text"], "Verified shipping is 2 days.");
    assert_eq!(res1["guard"]["outcome"], "ok");
    assert_eq!(res1["guard"]["reviewer"], "abstained");
    {
        let spans = lock(&r1.spans.0);
        let gspan = spans.iter().find(|s| s.name == "worker.guard").unwrap();
        assert!(
            gspan.attrs.iter().any(|(k, v)| {
                *k == key::BOT_GUARD_REVIEWER && *v == Val::Str("abstained".into())
            })
        );
    }

    // FailClosed: blocks delivery with fallback_message and `reviewer_unavailable` on error OR malformed reply.
    for reviewer_step in [Err(ModelError::Timeout), say("not json at all")] {
        let model_fc = ScriptedModel::new(vec![say("Verified shipping is 2 days."), reviewer_step]);
        let mut r2 = rig(model_fc);
        r2.worker = r2.worker.with_guard(Arc::new(EvidenceCheckingGuard {
            enable_reviewer: true,
            on_error: ReviewerOnError::FailClosed,
            reviewer_parse: None,
            ..Default::default()
        }));
        assert_eq!(r2.worker.execute(agent_run("r2")).await, Outcome::Succeeded);
        let (res2, ans2) = finish_json(&r2);
        assert_eq!(res2["text"], "Safe fallback.");
        assert_eq!(res2["guard"]["outcome"], "blocked");
        assert_eq!(res2["guard"]["reviewer"], "failed_closed");
        assert_eq!(
            res2["guard"]["codes"],
            serde_json::json!(["reviewer_unavailable"])
        );
        assert_eq!(ans2, serde_json::json!({"text": "Safe fallback."}));
    }
}

#[tokio::test]
async fn input_route_attaches_structured_route_code_and_disabled_guard_omits_metadata() {
    // Guard enabled with input route -> structured `route_code`.
    let mut r1 = rig(ScriptedModel::new(vec![say("unused")]));
    r1.worker = r1.worker.with_guard(Arc::new(EvidenceCheckingGuard {
        route_hit: Some(InputRouteHit {
            code: "urgent_safety".into(),
            response: "Please contact emergency support immediately.".into(),
        }),
        ..Default::default()
    }));
    assert_eq!(r1.worker.execute(agent_run("r1")).await, Outcome::Succeeded);
    let (res1, ans1) = finish_json(&r1);
    assert_eq!(res1["guard"]["outcome"], "input_routed");
    assert_eq!(res1["guard"]["route_code"], "urgent_safety");
    assert!(ans1.get("guard").is_none());

    // Guard disabled -> zero `"guard"` field (byte-identical legacy payload).
    let r2 = rig(ScriptedModel::new(vec![say("Plain reply.")]));
    assert_eq!(r2.worker.execute(agent_run("r2")).await, Outcome::Succeeded);
    let (res2, ans2) = finish_json(&r2);
    assert!(res2.get("guard").is_none());
    assert_eq!(res2, ans2);
}

#[tokio::test]
async fn opt_in_nonce_envelope_strips_internal_reasoning_and_blocks_missing_tags() {
    struct EnvelopeEchoModel {
        include_tags: bool,
    }
    impl ModelRunner for EnvelopeEchoModel {
        fn kind(&self) -> RunnerKind {
            RunnerKind::Step
        }
        fn step(&self, req: ModelRequest) -> StepFuture<'_> {
            let include_tags = self.include_tags;
            // Extract injected nonce from `## Output Envelope` system prompt instruction.
            let nonce = req
                .system
                .split("<acme-customer-")
                .nth(1)
                .and_then(|s| s.split('>').next())
                .expect("envelope instruction with nonce must be injected")
                .to_owned();
            Box::pin(async move {
                let text = if include_tags {
                    format!(
                        "<acme-internal-{nonce}>Internal note: $999 ungrounded cost</acme-internal-{nonce}>\n\
                         <acme-customer-{nonce}>Standard delivery takes 2 business days.</acme-customer-{nonce}>"
                    )
                } else {
                    "Standard delivery takes 2 business days without tags.".into()
                };
                Ok(ModelStep::Final {
                    text,
                    usage: Default::default(),
                    outcome: Default::default(),
                })
            })
        }
    }

    // Valid nonce envelope strips internal "$999" so customer text passes L1 checks.
    let mut r1 = rig(Arc::new(EnvelopeEchoModel { include_tags: true }));
    r1.worker = r1.worker.with_guard(Arc::new(EvidenceCheckingGuard {
        required_needle: "$999",
        envelope_ns: Some("acme"),
        ..Default::default()
    }));
    assert_eq!(r1.worker.execute(agent_run("r1")).await, Outcome::Succeeded);
    let (res1, ans1) = finish_json(&r1);
    assert_eq!(res1["text"], "Standard delivery takes 2 business days.");
    assert_eq!(res1["guard"]["outcome"], "ok");
    assert_eq!(res1["guard"]["envelope_stripped"], true);
    assert_eq!(
        ans1,
        serde_json::json!({"text": "Standard delivery takes 2 business days."})
    );

    // Missing envelope tags fail closed.
    let mut r2 = rig(Arc::new(EnvelopeEchoModel {
        include_tags: false,
    }));
    r2.worker = r2.worker.with_guard(Arc::new(EvidenceCheckingGuard {
        envelope_ns: Some("acme"),
        ..Default::default()
    }));
    assert_eq!(r2.worker.execute(agent_run("r2")).await, Outcome::Succeeded);
    let (res2, _) = finish_json(&r2);
    assert_eq!(res2["text"], "Safe fallback.");
    assert_eq!(res2["guard"]["outcome"], "blocked");
    assert_eq!(
        res2["guard"]["codes"],
        serde_json::json!(["envelope_invalid"])
    );
}

#[tokio::test]
async fn vm_loop_and_non_step_reviewer_enforce_fail_closed_on_error() {
    let loop_model = LoopModel::new("Standard delivery takes 2 business days.");
    let mut r = rig(loop_model);
    r.worker = r.worker.with_guard(Arc::new(EvidenceCheckingGuard {
        enable_reviewer: true,
        on_error: ReviewerOnError::FailClosed,
        ..Default::default()
    }));
    assert_eq!(r.worker.execute(agent_run("r1")).await, Outcome::Succeeded);
    let (res, _) = finish_json(&r);
    assert_eq!(res["text"], "Safe fallback.");
    assert_eq!(res["guard"]["outcome"], "blocked");
    assert_eq!(res["guard"]["reviewer"], "failed_closed");
    assert_eq!(
        res["guard"]["codes"],
        serde_json::json!(["reviewer_unavailable"])
    );
}
