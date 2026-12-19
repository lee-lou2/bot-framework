//! Worker tests ensuring guided rewrites under opt-in nonce envelopes strip the envelope prompt and reject leaked tags.

use super::fakes::{Rig, agent_run, lock, rig};
use crate::{
    Outcome,
    model::{ModelRequest, ModelRunner, ModelStep, RunnerKind, StepFuture},
};
use bot_core::{
    guard::{GuardCheckResult, GuardEvidence, GuardPort, GuardScrub, GuardVerdict},
    id::{AgentId, ProfileId, Revision},
};
use serde_json::Value;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

fn finish_json(r: &Rig) -> Value {
    let state = lock(&r.runs.state);
    let finish = state.finished.last().expect("run should finish");
    serde_json::from_str(&finish.result.0).unwrap()
}

struct RewriteModel {
    turn: AtomicUsize,
    leak_tag: bool,
    saw_env_prompt: Mutex<bool>,
}

impl ModelRunner for RewriteModel {
    fn kind(&self) -> RunnerKind {
        RunnerKind::Step
    }
    fn step(&self, req: ModelRequest) -> StepFuture<'_> {
        let n = self.turn.fetch_add(1, Ordering::SeqCst);
        let leak_tag = self.leak_tag;
        if n == 0 {
            let nonce = req
                .system
                .split("<acme-customer-")
                .nth(1)
                .and_then(|s| s.split('>').next())
                .unwrap()
                .to_owned();
            Box::pin(async move {
                Ok(ModelStep::Final {
                    text: format!(
                        "<acme-internal-{nonce}>secret</acme-internal-{nonce}>\
                         <acme-customer-{nonce}>Cost is $999.</acme-customer-{nonce}>"
                    ),
                    usage: Default::default(),
                    outcome: Default::default(),
                })
            })
        } else {
            *lock(&self.saw_env_prompt) = req.system.contains("## Output Envelope");
            Box::pin(async move {
                let text = if leak_tag {
                    "<other-internal-1234>LEAK</other-internal-1234>Clean reply.".into()
                } else {
                    "Standard delivery takes 2 business days.".into()
                };
                Ok(ModelStep::Final {
                    text,
                    usage: Default::default(),
                    outcome: Default::default(),
                })
            })
        }
    }
}

struct RepairGuard;
impl GuardPort for RepairGuard {
    fn enabled(&self, _: &ProfileId, _: &Revision, _: &AgentId) -> bool {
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
        let ok = !text.contains("$999");
        GuardCheckResult {
            ok,
            has_hard_violation: !ok,
            violation_codes: if ok {
                Vec::new()
            } else {
                vec!["ungrounded_currency".into()]
            },
            repair_prompt: if ok {
                String::new()
            } else {
                "Remove ungrounded currency.".into()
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
    fn envelope_namespace(&self, _: &ProfileId, _: &Revision, _: &AgentId) -> Option<String> {
        Some("acme".into())
    }
    fn extract_envelope(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        raw: &str,
        nonce: &str,
    ) -> Result<String, &'static str> {
        let rest = raw
            .split_once(&format!("<acme-customer-{nonce}>"))
            .ok_or("envelope_invalid")?
            .1;
        let cust = rest
            .split_once(&format!("</acme-customer-{nonce}>"))
            .ok_or("envelope_invalid")?
            .0;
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
        _: &GuardEvidence,
    ) -> GuardVerdict {
        if text.contains("$999") {
            GuardVerdict::Block {
                fallback: "Safe fallback.".into(),
                violation_codes: vec!["ungrounded_currency".into()],
            }
        } else {
            GuardVerdict::Allow(text.to_owned())
        }
    }
}

#[tokio::test]
async fn envelope_rewrite_strips_prompt_and_rejects_leaked_tags() {
    let m1 = Arc::new(RewriteModel {
        turn: AtomicUsize::new(0),
        leak_tag: false,
        saw_env_prompt: Mutex::new(true),
    });
    let mut r1 = rig(m1.clone());
    r1.worker = r1.worker.with_guard(Arc::new(RepairGuard));
    assert_eq!(r1.worker.execute(agent_run("r1")).await, Outcome::Succeeded);
    assert!(!*lock(&m1.saw_env_prompt));
    let res1 = finish_json(&r1);
    assert_eq!(res1["text"], "Standard delivery takes 2 business days.");
    assert_eq!(res1["guard"]["outcome"], "rewritten_ok");

    let m2 = Arc::new(RewriteModel {
        turn: AtomicUsize::new(0),
        leak_tag: true,
        saw_env_prompt: Mutex::new(true),
    });
    let mut r2 = rig(m2);
    r2.worker = r2.worker.with_guard(Arc::new(RepairGuard));
    assert_eq!(r2.worker.execute(agent_run("r2")).await, Outcome::Succeeded);
    let res2 = finish_json(&r2);
    assert_eq!(res2["text"], "Safe fallback.");
    assert_eq!(res2["guard"]["outcome"], "blocked");
    assert!(!res2["text"].as_str().unwrap().contains("LEAK"));
}
