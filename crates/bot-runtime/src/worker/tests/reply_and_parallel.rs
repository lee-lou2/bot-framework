//! Worker tests for prose guard rewrites, tool-result evidence limits, `reply_split`, and bounded `parallel_reads`.

use super::fakes::*;
use crate::{host::WorkerConfig, model::Limits, worker::Outcome};
use bot_broker::testing::tool;
use bot_core::{
    command::{CallResult, JsonPayload, ToolCall},
    guard::{GuardCheckResult, GuardEvidence, GuardPort, GuardScrub, GuardVerdict},
    id::{AgentId, ApprovalId, PrincipalId, ProfileId, Revision, RunId, ToolId},
    port::{Broker, Error, ModelCall, Reply},
    profile::{Document, Skill},
    state::{ConversationKind, Risk},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

struct ProseLeakGuard;

impl GuardPort for ProseLeakGuard {
    fn enabled(&self, _: &ProfileId, _: &Revision, _: &AgentId) -> bool {
        true
    }
    fn structured_output(&self, _: &ProfileId, _: &Revision, _: &AgentId) -> bool {
        false
    }
    fn scrub(&self, _: &ProfileId, _: &Revision, _: &AgentId, raw: &str) -> GuardScrub {
        // Simulates `structure.check_duplicates: false`: keeps repeated lines verbatim.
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
        if text.contains("INTERNAL_LEAK") {
            GuardCheckResult {
                ok: false,
                has_hard_violation: true,
                violation_codes: vec!["internal_leak".into()],
                repair_prompt: "Remove internal identifiers and keep natural prose.".into(),
            }
        } else {
            GuardCheckResult {
                ok: true,
                has_hard_violation: false,
                violation_codes: Vec::new(),
                repair_prompt: String::new(),
            }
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
    fn check_pre_send(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        text: &str,
        _: &GuardEvidence,
    ) -> GuardVerdict {
        if text.contains("INTERNAL_LEAK") {
            GuardVerdict::Block {
                fallback: "Fallback".into(),
                violation_codes: vec!["internal_leak".into()],
            }
        } else {
            GuardVerdict::Allow(text.to_owned())
        }
    }
}

struct JsonOnlyGuard;

impl GuardPort for JsonOnlyGuard {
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
        _: &str,
        _: &GuardEvidence,
    ) -> GuardCheckResult {
        GuardCheckResult {
            ok: true,
            has_hard_violation: false,
            violation_codes: Vec::new(),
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
    fn check_pre_send(
        &self,
        _: &ProfileId,
        _: &Revision,
        _: &AgentId,
        text: &str,
        _: &GuardEvidence,
    ) -> GuardVerdict {
        GuardVerdict::Allow(text.to_owned())
    }
}

fn answer_texts(r: &Rig) -> (String, Vec<String>) {
    let state = lock(&r.runs.state);
    let finish = state.finished.last().expect("run finished");
    let result_text = serde_json::from_str::<Value>(&finish.result.0).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    let answers = finish
        .answers
        .iter()
        .map(|a| {
            serde_json::from_str::<Value>(&a.0).unwrap()["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    (result_text, answers)
}

#[tokio::test]
async fn prose_guard_rewrite_succeeds_and_receives_full_configured_tool_result_chars() {
    let padding = "A".repeat(13_500);
    let tail_fact = "VERIFIED_FACT_987654";
    let huge_payload = format!(r#"{{"body":"{padding}{tail_fact}"}}"#);
    let model = ScriptedModel::new(vec![
        calls("check", &[("c1", "agenda.list", "{}")]),
        say("INTERNAL_LEAK draft"),
        say("확인 결과입니다.\n확인 결과입니다.\nVERIFIED_FACT_987654"),
    ]);
    let model_ref = model.clone();
    let mut cfg = WorkerConfig {
        limits: Limits {
            tool_result_chars: 20_000,
            ..Limits::default()
        },
        ..config()
    };
    cfg.limits.tool_result_chars = 20_000;
    let mut r = rig_with(model, cfg);
    r.broker.script(done(&huge_payload));
    r.worker = r.worker.with_guard(Arc::new(ProseLeakGuard));

    assert_eq!(
        r.worker.execute(agent_run("r-prose-rewrite")).await,
        Outcome::Succeeded
    );
    let (result_text, _) = answer_texts(&r);
    assert_eq!(
        result_text,
        "확인 결과입니다.\n확인 결과입니다.\nVERIFIED_FACT_987654"
    );
    let reqs = model_ref.requests();
    assert_eq!(reqs.len(), 3);
    let rewrite_conv: String = reqs[2]
        .conversation
        .iter()
        .map(|m| m.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rewrite_conv.contains(tail_fact),
        "rewrite evidence must preserve facts up to configured tool_result_chars (20k), not truncate at 8k"
    );
}

#[tokio::test]
async fn reply_split_handles_push_bubbles_guard_order_attachments_notes_and_non_push_stripping() {
    // 1) Opt-in reply_split=true on root Direct push: guard rewrites whole draft first, then splits into <=2 bubbles.
    let model = ScriptedModel::new(vec![
        say("INTERNAL_LEAK\n<next>\nSecond"),
        say("Intro\n```xml\n<next>\n```\n<next/>\nMiddle\n<next>\nTail\n\n※ Footnote"),
    ]);
    let mut snap = snapshot();
    snap.agents
        .get_mut(&AgentId("main".into()))
        .unwrap()
        .reply_split = true;
    let mut r = rig_snapshot(snap, model);
    r.worker = r.worker.with_guard(Arc::new(ProseLeakGuard));

    let ctx = in_kind(agent_run("r-split-push"), ConversationKind::Direct);
    assert_eq!(r.worker.execute(ctx).await, Outcome::Succeeded);
    let (result_text, answers) = answer_texts(&r);
    assert_eq!(
        result_text,
        "Intro\n```xml\n<next>\n```\n\nMiddle\n\nTail\n\n※ Footnote"
    );
    assert_eq!(
        answers,
        vec![
            "Intro\n```xml\n<next>\n```".to_owned(),
            "Middle\n\nTail\n\n※ Footnote".to_owned(),
        ]
    );

    // 2) Edge case (b): 2 text bubbles + 15 large attachment files never exceed store's 16-answer cap.
    // Each 135k 3-byte UTF-8 file base64-encodes to ~540 KiB (> half of 768 KiB), forcing 1 file per answer.
    let big = "€".repeat(135_000);
    let mut with_files = String::from("Part one\n<next>\nPart two\n");
    for i in 0..15 {
        with_files.push_str(&format!(
            "\n<attachment name=\"f{i}.md\">\n{big}\n</attachment>"
        ));
    }
    let mut snap_att = snapshot();
    snap_att
        .agents
        .get_mut(&AgentId("main".into()))
        .unwrap()
        .reply_split = true;
    let r_att = rig_snapshot(snap_att, ScriptedModel::new(vec![say(&with_files)]));
    let ctx_att = in_kind(agent_run("r-split-att"), ConversationKind::Channel);
    assert_eq!(r_att.worker.execute(ctx_att).await, Outcome::Succeeded);
    {
        let state = lock(&r_att.runs.state);
        assert_eq!(
            state.finished[0].answers.len(),
            16,
            "2 text bubbles + 14 attachment answers must stay at 16 max"
        );
        assert!(state.outcomes[0].truncated);
    }

    // 3) Edge case (d): reply_split=false, CLI, HTTP, and child runs strip standalone markers cleanly.
    for (name, reply_split, kind, is_child) in [
        ("disabled-push", false, ConversationKind::Direct, false),
        ("cli", true, ConversationKind::Cli, false),
        ("http", true, ConversationKind::Http, false),
        ("child-push", true, ConversationKind::Channel, true),
    ] {
        let mut snap_s = snapshot();
        snap_s
            .agents
            .get_mut(&AgentId("main".into()))
            .unwrap()
            .reply_split = reply_split;
        let r_strip = rig_snapshot(
            snap_s,
            ScriptedModel::new(vec![say("One\n<next>\nTwo\n<next/>")]),
        );
        let mut ctx_s = in_kind(agent_run(name), kind);
        if is_child {
            ctx_s.root = RunId("parent-root".into());
        }
        assert_eq!(r_strip.worker.execute(ctx_s).await, Outcome::Succeeded);
        let (res, ans) = answer_texts(&r_strip);
        assert_eq!(res, "One\n\nTwo", "{name}");
        assert_eq!(ans, vec!["One\n\nTwo".to_owned()], "{name}");
    }

    // 4) structured_output=true never splits even when reply_split=true.
    let json_text = "{\"a\":1}\n<next>\n{\"b\":2}";
    let mut snap_j = snapshot();
    snap_j
        .agents
        .get_mut(&AgentId("main".into()))
        .unwrap()
        .reply_split = true;
    let mut r_json = rig_snapshot(snap_j, ScriptedModel::new(vec![say(json_text)]));
    r_json.worker = r_json.worker.with_guard(Arc::new(JsonOnlyGuard));
    let ctx_j = in_kind(agent_run("r-split-json"), ConversationKind::Direct);
    assert_eq!(r_json.worker.execute(ctx_j).await, Outcome::Succeeded);
    let (res_j, ans_j) = answer_texts(&r_json);
    assert_eq!(res_j, json_text);
    assert_eq!(ans_j, vec![json_text.to_owned()]);
}

struct ConcurrencyBroker {
    active: AtomicUsize,
    peak: AtomicUsize,
    seen: Mutex<Vec<String>>,
    delay: Duration,
}

impl ConcurrencyBroker {
    fn new(delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
            delay,
        })
    }
}

impl Broker for ConcurrencyBroker {
    fn call(&self, call: ToolCall) -> Reply<'_, CallResult> {
        Box::pin(async move {
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            lock(&self.seen).push(call.call.0.clone());
            tokio::time::sleep(self.delay).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(CallResult::Done(JsonPayload(format!(
                r#"{{"id":"{}"}}"#,
                call.call.0
            ))))
        })
    }
    fn call_for_model(&self, call: ToolCall) -> Reply<'_, ModelCall> {
        Box::pin(async move { self.call(call).await.map(ModelCall::Returned) })
    }
    fn decide(&self, _: ApprovalId, _: PrincipalId, _: bool) -> Reply<'_, ()> {
        Box::pin(async { Err(Error::Unavailable) })
    }
}

fn snapshot_for_parallel(parallel_reads: bool) -> bot_core::profile::Snapshot {
    let mut snap = snapshot();
    let main = snap.agents.get_mut(&AgentId("main".into())).unwrap();
    main.parallel_reads = parallel_reads;
    main.scopes.extend([
        "calendar.write".to_owned(),
        "web.read".to_owned(),
        "memory.search".to_owned(),
    ]);
    let mut ext_read = tool(Risk::Read, &["web.read"]);
    ext_read.external = true;
    main.skills.insert(
        "extra".into(),
        Skill {
            description: None,
            instructions: Document {
                relative_path: "skills/extra/SKILL.md".into(),
                text: String::new(),
            },
            tools: BTreeMap::from([
                (
                    ToolId("extra.write".into()),
                    tool(Risk::Write, &["calendar.write"]),
                ),
                (ToolId("extra.web".into()), ext_read),
            ]),
        },
    );
    snap
}

#[tokio::test]
async fn parallel_reads_caps_concurrency_at_two_preserves_order_and_falls_back_for_unsafe_batches()
{
    let batch = &[
        ("c1", "agenda.list", "{}"),
        ("c2", "agenda.list", "{}"),
        ("c3", "agenda.list", "{}"),
        ("c4", "agenda.list", "{}"),
    ];

    // 1) Opt-in parallel_reads=true with 4 pure reads runs with peak concurrency == 2 in exact order.
    let model = ScriptedModel::new(vec![calls("reads", batch), say("done")]);
    let model_ref = model.clone();
    let mut r = rig_snapshot(snapshot_for_parallel(true), model);
    let broker = ConcurrencyBroker::new(Duration::from_millis(60));
    let mut deps = (*r.worker.deps).clone();
    deps.broker = broker.clone();
    r.worker = crate::worker::Worker::new(deps, config());

    assert_eq!(
        r.worker.execute(agent_run("r-par-4")).await,
        Outcome::Succeeded
    );
    assert_eq!(
        broker.peak.load(Ordering::SeqCst),
        2,
        "parallel_reads must overlap in chunks of at most 2"
    );
    let second_turn = &model_ref.requests()[1];
    let call_ids: Vec<&str> = second_turn.exchanges[0]
        .calls
        .iter()
        .map(|c| c.call.0.as_str())
        .collect();
    assert_eq!(call_ids, ["c1", "c2", "c3", "c4"]);

    // 2) Default parallel_reads=false runs strictly sequentially (peak == 1).
    let mut r_seq = rig_snapshot(
        snapshot_for_parallel(false),
        ScriptedModel::new(vec![calls("reads", &batch[..2]), say("ok")]),
    );
    let seq_broker = ConcurrencyBroker::new(Duration::from_millis(40));
    let mut deps = (*r_seq.worker.deps).clone();
    deps.broker = seq_broker.clone();
    r_seq.worker = crate::worker::Worker::new(deps, config());
    assert_eq!(
        r_seq.worker.execute(agent_run("r-seq")).await,
        Outcome::Succeeded
    );
    assert_eq!(seq_broker.peak.load(Ordering::SeqCst), 1);

    // 3) Mixed batches containing write, external, or memory.* stay strictly sequential (peak == 1).
    for (name, second_tool) in [
        ("mixed-write", "extra.write"),
        ("mixed-external", "extra.web"),
        ("mixed-memory", "memory.search"),
    ] {
        let mut r_mix = rig_snapshot(
            snapshot_for_parallel(true),
            ScriptedModel::new(vec![
                calls(
                    "mix",
                    &[("c1", "agenda.list", "{}"), ("c2", second_tool, "{}")],
                ),
                say("ok"),
            ]),
        );
        let mix_broker = ConcurrencyBroker::new(Duration::from_millis(40));
        let mut deps = (*r_mix.worker.deps).clone();
        deps.broker = mix_broker.clone();
        r_mix.worker = crate::worker::Worker::new(deps, config());
        let mut ctx = agent_run(name);
        ctx.scopes.extend([
            "calendar.write".to_owned(),
            "web.read".to_owned(),
            "memory.search".to_owned(),
        ]);
        assert_eq!(
            r_mix.worker.execute(ctx).await,
            Outcome::Succeeded,
            "{name}"
        );
        assert_eq!(
            mix_broker.peak.load(Ordering::SeqCst),
            1,
            "{name} must run sequentially"
        );
    }

    // 4) Mixed batch containing `delegate` stays sequential (never overlaps read with delegate).
    let mut r_del = rig_snapshot(
        snapshot_for_parallel(true),
        ScriptedModel::new(vec![calls(
            "del",
            &[
                ("c1", "agenda.list", "{}"),
                (
                    "c2",
                    "delegate",
                    r#"{"agent":"main/research","instruction":"go"}"#,
                ),
            ],
        )]),
    );
    let del_broker = ConcurrencyBroker::new(Duration::from_millis(40));
    let mut deps = (*r_del.worker.deps).clone();
    deps.broker = del_broker.clone();
    r_del.worker = crate::worker::Worker::new(deps, config());
    assert_eq!(
        r_del.worker.execute(agent_run("r-del")).await,
        Outcome::Parked
    );
    assert_eq!(del_broker.peak.load(Ordering::SeqCst), 1);
    assert_eq!(lock(&r_del.delegation.requests).len(), 1);
}
