//! Worker step tests verifying deferred `tool.search` discovery across turns and compaction retries.

use super::fakes::*;
use crate::{
    model::{ModelError, ModelStep},
    worker::Outcome,
};
use bot_core::{id::AgentId, profile::ToolExposure};

fn deferred_snapshot() -> bot_core::profile::Snapshot {
    let mut snap = snapshot();
    snap.agents
        .get_mut(&AgentId("main".into()))
        .unwrap()
        .tool_exposure = ToolExposure::Deferred;
    snap
}

#[tokio::test]
async fn deferred_tool_search_activates_discovered_schema_on_the_next_turn() {
    let model = ScriptedModel::new(vec![
        calls(
            "Searching tools",
            &[("r1:0:0", "tool.search", r#"{"query":"agenda"}"#)],
        ),
        calls("Listing events", &[("r1:1:0", "agenda.list", "{}")]),
        say("You have 1 event."),
    ]);
    let r = rig_snapshot(deferred_snapshot(), model.clone());
    r.broker.script(done(
        r#"{"matched":[{"id":"agenda.list"}],"total_available":1}"#,
    ));
    r.broker.script(done(r#"{"events":["standup"]}"#));

    assert_eq!(r.worker.execute(agent_run("r1")).await, Outcome::Succeeded);

    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    let t0_ids: Vec<&str> = requests[0].tools.iter().map(|t| t.id.0.as_str()).collect();
    assert_eq!(t0_ids, vec!["tool.search", "request.stop", "delegate"]);
    let t1_ids: Vec<&str> = requests[1].tools.iter().map(|t| t.id.0.as_str()).collect();
    assert_eq!(
        t1_ids,
        vec!["tool.search", "request.stop", "delegate", "agenda.list"]
    );
}

#[tokio::test]
async fn context_limit_compaction_keeps_previously_discovered_tool_schemas() {
    let long_search = format!(
        r#"{{"matched":[{{"id":"agenda.list","description":"{}"}}],"total_available":1}}"#,
        "x".repeat(200)
    );
    let model = ScriptedModel::new(vec![
        calls(
            "Searching",
            &[("r1:0:0", "tool.search", r#"{"query":"agenda"}"#)],
        ),
        calls("Listing", &[("r1:1:0", "agenda.list", "{}")]),
        Err(ModelError::Failed {
            code: "context_limit",
            transient: false,
        }),
        Ok(ModelStep::Final {
            text: "Done after compaction".into(),
            outcome: Default::default(),
            usage: Default::default(),
        }),
    ]);
    let r = rig_snapshot(deferred_snapshot(), model.clone());
    r.broker.script(done(&long_search));
    r.broker.script(done(r#"{"events":["standup"]}"#));

    assert_eq!(r.worker.execute(agent_run("r1")).await, Outcome::Succeeded);

    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    // Request #3 is the compacted retry: turn-0 tool.search payload was stubbed, yet `agenda.list` stays active.
    assert!(
        requests[3].tools.iter().any(|t| t.id.0 == "agenda.list"),
        "compaction dropped previously discovered schema: {:?}",
        requests[3]
            .tools
            .iter()
            .map(|t| &t.id.0)
            .collect::<Vec<_>>()
    );
}
