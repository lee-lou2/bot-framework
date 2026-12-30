//! Unit tests for `tool_exposure` (`direct`/`deferred`/`auto`) and deterministic `tool.search` schema activation.

use super::*;
use crate::{
    context::{ContextInput, assemble},
    model::{DoneCall, Exchange},
};
use bot_core::{
    command::{JsonPayload, Target, Work},
    id::*,
    profile::{AUTO_DEFER_THRESHOLD, Agent, Document, Policy, Skill, Snapshot, Tool, ToolExposure},
    state::{Conversation, ConversationKind, IntakeMeta, Risk, RunContext, RunOrigin},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::SystemTime,
};
use tokio::sync::watch;

fn make_snapshot(tool_count: usize, exposure: ToolExposure) -> Snapshot {
    let mut tools = BTreeMap::new();
    for i in 0..tool_count {
        let id = ToolId(format!("ops.tool-{i:03}"));
        tools.insert(
            id,
            Tool {
                server: "ops".into(),
                class: Risk::Read,
                scopes: BTreeSet::from(["ops.read".into()]),
                env: BTreeSet::new(),
                secrets: BTreeMap::new(),
                egress: BTreeSet::new(),
                input: JsonPayload(
                    r#"{"type":"object","properties":{"id":{"type":"string","description":"Record identifier for lookup"}}}"#.into(),
                ),
                description: Some(format!("Inspect operational record #{i:03}")),
                revision: Revision("t1".into()),
                effects: false,
                external: false,
                destination: None,
                definition: None,
                mcp_name: None,
                timeout_secs: None,
            },
        );
    }
    let skill = Skill {
        description: Some("Operations catalog".into()),
        instructions: Document {
            relative_path: "skills/ops/SKILL.md".into(),
            text: "Use ops tools carefully.".into(),
        },
        tools,
    };
    let agent = Agent {
        dir: "agents/main".into(),
        description: String::new(),
        parent: None,
        model: "assistant".into(),
        instructions: "Help the user.".into(),
        env: BTreeMap::new(),
        scopes: BTreeSet::from(["run".into(), "ops.read".into()]),
        builtin: BTreeSet::new(),
        skills: BTreeMap::from([("ops".into(), skill)]),
        knowledge: vec![],
        memory_seeds: vec![],
        triggers: vec![],
        tool_exposure: exposure,
        context: Default::default(),
        reply_split: false,
        parallel_reads: false,
        guard_yaml: None,
    };
    Snapshot {
        id: ProfileId("p".into()),
        revision: Revision("r1".into()),
        policy_revision: Revision("p1".into()),
        timezone: "UTC".into(),
        model: "assistant".into(),
        agents: BTreeMap::from([(AgentId("main".into()), agent)]),
        bindings: BTreeMap::new(),
        roles: BTreeMap::new(),
        members: BTreeMap::new(),
        features: Default::default(),
        levels: Default::default(),
        member_names: Default::default(),
        super_admins: BTreeSet::new(),
        policy: Policy {
            scopes: BTreeSet::from(["run".into(), "ops.read".into()]),
            agents: BTreeMap::new(),
            approve: BTreeSet::new(),
        },
        secrets: vec![],
        guard_yaml: None,
    }
}

fn make_run() -> RunContext {
    RunContext {
        attempt: Attempt {
            profile: ProfileId("p".into()),
            run: RunId("run-1".into()),
            claim: Some(ClaimEpoch(1)),
            generation: Generation(1),
        },
        root: RunId("run-1".into()),
        agent: AgentId("main".into()),
        principal: PrincipalId("local:owner".into()),
        origin: RunOrigin::Message,
        conversation: Conversation {
            kind: ConversationKind::Cli,
            id: "c1".into(),
            thread: None,
        },
        scopes: BTreeSet::from(["run".into(), "ops.read".into()]),
        private_memory_read: false,
        work: Work {
            revision: Revision("r1".into()),
            target: Target::Agent {
                agent: AgentId("main".into()),
                instruction: "check record 42".into(),
            },
            input: JsonPayload("{}".into()),
            attachments: vec![],
            steps: vec![],
            pass_pos: None,
        },
        approver: Some(PrincipalId("local:owner".into())),
        trigger: None,
        binding: BindingId("cli".into()),
        api: None,
        intake: IntakeMeta::default(),
    }
}

#[test]
fn auto_exposure_defers_above_threshold_and_slashes_upfront_schemas() {
    let run = make_run();
    // At threshold (16), `Auto` stays direct.
    let at_snap = make_snapshot(AUTO_DEFER_THRESHOLD, ToolExposure::Auto);
    let at_ctx = assemble(&ContextInput {
        snapshot: &at_snap,
        run: &run,
        history: &[],
        history_cut: false,
        memory: &[],
        preferences: &[],
        now: SystemTime::UNIX_EPOCH,
    })
    .unwrap();
    let builtins = 1; // request.stop, which `run` covers
    assert_eq!(at_ctx.tools.len(), AUTO_DEFER_THRESHOLD + builtins);
    assert!(at_ctx.deferred_tools.is_empty());
    assert!(!at_ctx.system.contains("## Deferred Tools"));

    // At 115 tools (real large-agent scale), `Auto` exposes only `tool.search` upfront.
    let large_snap = make_snapshot(115, ToolExposure::Auto);
    let large_ctx = assemble(&ContextInput {
        snapshot: &large_snap,
        run: &run,
        history: &[],
        history_cut: false,
        memory: &[],
        preferences: &[],
        now: SystemTime::UNIX_EPOCH,
    })
    .unwrap();
    let upfront: Vec<&str> = large_ctx.tools.iter().map(|t| t.id.0.as_str()).collect();
    assert_eq!(upfront, [TOOL_SEARCH_TOOL, "request.stop"]);
    assert_eq!(large_ctx.deferred_tools.len(), 115);
    assert!(large_ctx.system.contains("## Deferred Tools"));
    assert!(
        large_ctx
            .system
            .contains("- ops (115 tools): Operations catalog")
    );
}

#[test]
fn discovered_tools_activate_deterministically_and_ignore_unlisted_ids() {
    let snap = make_snapshot(4, ToolExposure::Deferred);
    let run = make_run();
    let assembled = assemble(&ContextInput {
        snapshot: &snap,
        run: &run,
        history: &[],
        history_cut: false,
        memory: &[],
        preferences: &[],
        now: SystemTime::UNIX_EPOCH,
    })
    .unwrap();
    assert_eq!(assembled.tools.len(), 2);
    let exchange = Exchange {
        text: String::new(),
        calls: vec![DoneCall {
            call: CallId("c1".into()),
            tool: ToolId(TOOL_SEARCH_TOOL.into()),
            args: JsonPayload(r#"{"query":"tool-002"}"#.into()),
            end: CallEnd::Done(JsonPayload(
                r#"{"matched":[{"id":"ops.tool-002"},{"id":"evil.unauthorized"}]}"#.into(),
            )),
        }],
        state: None,
    };
    let (_tx, rx) = watch::channel(false);
    let req = assembled.into_request(
        run.attempt.clone(),
        vec![exchange],
        crate::model::Limits::default(),
        rx,
        None,
        None,
    );
    let ids: Vec<&str> = req.tools.iter().map(|t| t.id.0.as_str()).collect();
    assert_eq!(ids, vec![TOOL_SEARCH_TOOL, "request.stop", "ops.tool-002"]);
}
