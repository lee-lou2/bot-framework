//! A brief agent may not reach stored data through a built-in, whatever it was offered; its other tools work.

use super::*;
use bot_core::port::ModelCall;

const SCOPES: [&str; 9] = [
    "run",
    "calendar.read",
    "memory.search",
    "memory.save",
    "memory.forget",
    "schedule.create",
    "schedule.list",
    "schedule.cancel",
    "math.eval",
];

/// Calls of the built-ins that reach memories, schedules and earlier requests, plus a profile tool and arithmetic.
const STORED: [(&str, &str); 7] = [
    ("memory.search", r#"{"query":"plan"}"#),
    ("memory.save", r#"{"text":"keep this"}"#),
    ("memory.forget", r#"{"id":"m-1"}"#),
    (
        "schedule.create",
        r#"{"instruction":"later","at":"2030-01-01T00:00:00Z"}"#,
    ),
    ("schedule.list", "{}"),
    ("schedule.cancel", r#"{"id":"s-1"}"#),
    ("request.stop", "{}"),
];

fn snapshot_of(revision: &str, brief: &[&str]) -> Arc<Snapshot> {
    let mut builder = base(revision)
        .role("owner", &SCOPES)
        .policy_scopes(&SCOPES)
        .agent_scopes("main", &SCOPES)
        .agent_scopes("main/research", &SCOPES)
        .tool(
            "main/research",
            "agenda.list",
            tool(Risk::Read, &["calendar.read"]),
        );
    for agent in brief {
        builder = builder.brief(agent);
    }
    builder.build()
}

/// A world with run `child` of `main/research`, pinned at `r1`.
fn world(brief: &[&str]) -> World {
    let w = World::new();
    w.publish(snapshot_of("r1", brief));
    let mut run = run_context(
        "personal",
        "child",
        1,
        "local:owner",
        "main/research",
        &SCOPES,
    );
    run.root = RunId("r1".into());
    w.ledger.add_run(run);
    w
}

fn attempt_call(w: &World, call: &str, tool: &str, args: &str) -> Result<CallResult, Error> {
    w.call_on(&w.broker, "child", 1, call, tool, args)
}

fn recorded(w: &World, call: &str) -> bool {
    let attempt = w.tool_call("child", 1, call, "agenda.list", "{}").attempt;
    block_on(bot_core::ledger::CallLedger::lookup(
        &*w.ledger,
        attempt,
        CallId(call.into()),
    ))
    .unwrap()
    .is_some()
}

#[test]
fn stored_data_tools_are_refused_to_a_brief_agent_and_leave_no_record() {
    let w = world(&["main/research"]);
    for (n, (tool, args)) in STORED.iter().enumerate() {
        let call = format!("c{n}");
        assert!(
            matches!(attempt_call(&w, &call, tool, args), Err(Error::Denied)),
            "{tool}"
        );
        assert!(!recorded(&w, &call), "{tool}");
    }
    let refused = w
        .audit
        .verdicts()
        .into_iter()
        .filter(|(action, verdict)| action == "call.refuse" && verdict == "brief_agent")
        .count();
    assert_eq!(refused, STORED.len());
    assert!(w.runner.jobs().is_empty());
    // Its own tool and arithmetic still work.
    done(attempt_call(&w, "a1", "agenda.list", "{}"));
    done(attempt_call(
        &w,
        "a2",
        "math.eval",
        r#"{"expression":"2+2"}"#,
    ));
}

#[test]
fn an_ordinary_agent_keeps_those_tools() {
    let w = world(&[]);
    done(attempt_call(
        &w,
        "c1",
        "memory.search",
        r#"{"query":"plan"}"#,
    ));
    done(attempt_call(&w, "c2", "schedule.list", "{}"));
    assert!(
        !w.audit
            .verdicts()
            .iter()
            .any(|(_, verdict)| verdict == "brief_agent")
    );
}

#[test]
fn a_child_of_a_brief_agent_is_refused_like_its_parent() {
    let w = World::new();
    w.publish(
        base("r1")
            .role("owner", &SCOPES)
            .policy_scopes(&SCOPES)
            .agent_scopes("main/research/deep", &SCOPES)
            .brief("main/research")
            .build(),
    );
    let mut run = run_context(
        "personal",
        "deep",
        1,
        "local:owner",
        "main/research/deep",
        &SCOPES,
    );
    run.root = RunId("r1".into());
    w.ledger.add_run(run);
    let refused = w.call_on(&w.broker, "deep", 1, "c1", "schedule.list", "{}");
    assert!(matches!(refused, Err(Error::Denied)));
}

#[test]
fn brief_in_either_the_runs_revision_or_the_current_one_is_enough() {
    for (pinned, current) in [(&["main/research"][..], &[][..]), (&[], &["main/research"])] {
        let w = world(pinned);
        w.publish(snapshot_of("r2", current));
        let refused = attempt_call(&w, "c1", "memory.search", r#"{"query":"plan"}"#);
        assert!(
            matches!(refused, Err(Error::Denied)),
            "{pinned:?} {current:?}"
        );
    }
}

#[test]
fn a_refused_brief_agent_is_not_told_whether_a_destination_exists() {
    let args = r#"{"instruction":"later","at":"2030-01-01T00:00:00Z","destination":{"binding":"team","conversation":{"kind":"channel","id":"C9"}}}"#;
    let word = |brief: &[&str]| {
        let w = world(brief);
        let call = w.tool_call("child", 1, "c1", "schedule.create", args);
        match block_on(w.broker.call_for_model(call)) {
            Ok(ModelCall::Refused(reason)) => reason.word(),
            _ => panic!("expected a refusal"),
        }
    };
    assert_eq!(word(&["main/research"]), "denied");
    assert_eq!(
        word(&[]),
        "destination_unsupported",
        "an ordinary agent is told why"
    );
}
