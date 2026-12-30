use super::*;
use bot_core::{
    command::JsonPayload,
    id::{ProfileId, Revision, ToolId},
    profile::{Agent, Document, Policy, Skill, Tool},
    state::Risk,
};
use std::collections::{BTreeMap, BTreeSet};

fn snapshot_with_timeout(timeout_secs: Option<u32>) -> Snapshot {
    let tool = Tool {
        server: "srv".into(),
        revision: Revision("r1".into()),
        class: Risk::Read,
        scopes: BTreeSet::from(["slow.read".to_owned()]),
        input: JsonPayload("{}".into()),
        description: None,
        env: BTreeSet::new(),
        secrets: BTreeMap::new(),
        egress: BTreeSet::new(),
        effects: false,
        external: false,
        destination: None,
        definition: None,
        mcp_name: None,
        timeout_secs,
    };
    let skill = Skill {
        description: None,
        instructions: Document {
            relative_path: "skills/slow/SKILL.md".into(),
            text: String::new(),
        },
        tools: BTreeMap::from([(ToolId("slow.run".into()), tool)]),
    };
    let research = Agent {
        dir: "agents/research".into(),
        description: String::new(),
        parent: Some(AgentId("main".into())),
        model: "fast".into(),
        instructions: String::new(),
        env: BTreeMap::new(),
        scopes: BTreeSet::from(["run".to_owned(), "slow.read".to_owned()]),
        builtin: BTreeSet::new(),
        skills: BTreeMap::from([("slow".to_owned(), skill)]),
        knowledge: vec![],
        memory_seeds: vec![],
        triggers: vec![],
        tool_exposure: Default::default(),
        context: Default::default(),
        reply_split: false,
        parallel_reads: false,
        guard_yaml: None,
    };
    Snapshot {
        id: ProfileId("personal".into()),
        revision: Revision("r1".into()),
        policy_revision: Revision("p1".into()),
        timezone: "UTC".into(),
        model: "fast".into(),
        agents: BTreeMap::from([(AgentId("main/research".into()), research)]),
        bindings: BTreeMap::new(),
        roles: BTreeMap::new(),
        members: BTreeMap::new(),
        features: Default::default(),
        levels: Default::default(),
        member_names: Default::default(),
        super_admins: BTreeSet::new(),
        policy: Policy {
            scopes: BTreeSet::from(["run".to_owned(), "slow.read".to_owned()]),
            agents: BTreeMap::new(),
            approve: BTreeSet::new(),
        },
        secrets: vec![],
        guard_yaml: None,
    }
}

#[test]
fn loop_limits_stay_unchanged_for_default_and_short_tools() {
    let base = Limits::default();
    let agent = AgentId("main/research".into());
    for secs in [None, Some(30), Some(60)] {
        assert_eq!(
            loop_limits(base, &snapshot_with_timeout(secs), &agent),
            base
        );
    }
    assert_eq!(
        loop_limits(
            base,
            &snapshot_with_timeout(Some(360)),
            &AgentId("main".into()),
        ),
        base
    );
}

#[test]
fn loop_limits_stretch_idle_and_total_for_long_declared_tools_and_clamp_to_max() {
    let base = Limits::default();
    let agent = AgentId("main/research".into());
    let stretched = loop_limits(base, &snapshot_with_timeout(Some(360)), &agent);
    assert_eq!(stretched.idle, Duration::from_secs(420));
    assert_eq!(stretched.total, Duration::from_secs(660));

    let clamped = loop_limits(base, &snapshot_with_timeout(Some(9999)), &agent);
    assert_eq!(
        clamped.idle,
        Duration::from_secs(u64::from(MAX_TOOL_CALL_SECS) + 60)
    );
    assert_eq!(
        clamped.total,
        Duration::from_secs(u64::from(MAX_TOOL_CALL_SECS) + 300)
    );

    let generous = Limits {
        idle: Duration::from_secs(1000),
        total: Duration::from_secs(2000),
        ..Default::default()
    };
    assert_eq!(
        loop_limits(generous, &snapshot_with_timeout(Some(360)), &agent),
        generous
    );
}
