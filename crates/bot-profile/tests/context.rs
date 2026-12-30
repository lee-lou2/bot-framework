//! `context` in AGENT.md front matter: parsing, validation, delegated children, bundle round trip, and unchanged
//! bytes for profiles without it.
mod support;

use bot_core::{
    id::{AgentId, ProfileId},
    profile::AgentContext,
};
use bot_profile::{Limits, from_bundle};
use support::{Files, base, codes, edit, ok, snapshot};

const RESEARCH: &str = "agents/main/agents/research/AGENT.md";
const BODY: &str = "Handle schedule lookups delegated by the parent agent.\n";
/// Computed before `context` existed: a profile without it must keep these bytes.
const PLAIN_REVISION: &str = "287638d7ae856fc245cfc789ff3a5671596e562adf0f8a1c3fe9aea15d7a5835";
const PLAIN_POLICY: &str = "cd7cb3fad8d02d8f82172bb4268f8ca3aea048ea71ad18f3c093082ef6d8f4f2";

/// The research agent with the given front matter lines.
fn research(front: &str) -> Files {
    edit(
        base(),
        RESEARCH,
        BODY,
        &format!("---\ndescription: Reads schedules\ntool_exposure: auto\n{front}---\n{BODY}"),
    )
}

fn id(agent: &str) -> AgentId {
    AgentId(agent.into())
}

#[test]
fn a_profile_without_context_keeps_its_revision_bytes() {
    let snap = snapshot(&research(""));
    assert_eq!(snap.revision.0, PLAIN_REVISION);
    assert_eq!(snap.policy_revision.0, PLAIN_POLICY);
    for agent in snap.agents.values() {
        assert_eq!(agent.context, AgentContext::Conversation);
    }
    assert!(!snap.is_brief(&id("main/research")));
}

#[test]
fn brief_is_declared_per_agent_and_round_trips_through_the_bundle() {
    let files = research("context: brief\n");
    let set = ok(&files);
    let profile = ProfileId("personal".into());
    let snap = set.profile(&profile).unwrap();
    assert_eq!(
        snap.agents[&id("main/research")].context,
        AgentContext::Brief
    );
    assert_eq!(snap.agents[&id("main")].context, AgentContext::Conversation);
    assert!(snap.is_brief(&id("main/research")) && !snap.is_brief(&id("main")));
    assert_eq!(
        snap.policy_revision.0, PLAIN_POLICY,
        "permissions are unchanged"
    );

    let bundle = set.bundle(&profile).unwrap();
    let restored = from_bundle(bundle, &profile, &snap.revision, &Limits::default()).unwrap();
    assert!(restored.is_brief(&id("main/research")));

    let spelled_out = snapshot(&research("context: conversation\n"));
    assert!(!spelled_out.is_brief(&id("main/research")));
}

#[test]
fn a_brief_agent_narrows_the_runs_of_its_children() {
    let files = edit(
        research("context: brief\n"),
        "agents/main/agents/research/agents/deep/AGENT.md",
        "",
        "Look deeper.\n",
    );
    let snap = snapshot(&files);
    let deep = id("main/research/deep");
    assert_eq!(
        snap.agents[&deep].context,
        AgentContext::Conversation,
        "not inherited"
    );
    assert!(snap.is_brief(&deep), "but never given more than its parent");
}

#[test]
fn other_values_are_rejected() {
    for bad in ["context: none\n", "context: Brief\n", "context: true\n"] {
        assert_eq!(codes(&research(bad)), ["schema"], "{bad}");
    }
}

#[test]
fn reply_split_and_parallel_reads_are_non_inherited_and_bundle_round_trip() {
    let files = edit(
        research("reply_split: true\nparallel_reads: true\n"),
        "agents/main/agents/research/agents/deep/AGENT.md",
        "",
        "Look deeper.\n",
    );
    let set = ok(&files);
    let profile = ProfileId("personal".into());
    let snap = set.profile(&profile).unwrap();
    let res = &snap.agents[&id("main/research")];
    assert!(res.reply_split && res.parallel_reads);
    assert!(!snap.agents[&id("main")].reply_split && !snap.agents[&id("main")].parallel_reads);
    let deep = &snap.agents[&id("main/research/deep")];
    assert!(
        !deep.reply_split && !deep.parallel_reads,
        "reply_split and parallel_reads must not inherit to children"
    );
    assert_eq!(snap.policy_revision.0, PLAIN_POLICY);

    let bundle = set.bundle(&profile).unwrap();
    let restored = from_bundle(bundle, &profile, &snap.revision, &Limits::default()).unwrap();
    assert!(restored.agents[&id("main/research")].reply_split);
    assert!(restored.agents[&id("main/research")].parallel_reads);
}
