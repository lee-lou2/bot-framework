//! A brief agent's request holds its own instructions, the request, and nothing of the conversation.

use super::*;
use bot_core::{
    api::{ApiOrigin, ChatBody, ChatTurn, TurnRole},
    command::{PastCall, PastOutcome},
    media::ImagePart,
    profile::{Adapter, AgentContext, Binding},
    state::RunOrigin,
};

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const MARKERS: [&str; 7] = [
    "HISTORY-MARKER",
    "RECEIPT-MARKER",
    "MEMORY-MARKER",
    "PREFERENCE-MARKER",
    "SURROUNDING-MARKER",
    "FILE-MARKER",
    "iVBOR",
];
const EVERY_SCOPE: [&str; 9] = [
    "run",
    "calendar.read",
    "memory.search",
    "memory.save",
    "memory.forget",
    "schedule.create",
    "schedule.list",
    "math.eval",
    "skill.inspect",
];

/// `main` delegates to `main/research`, which delegates to `main/research/deep`; `brief` names who declares it.
/// Everybody may use every tool, so only `context: brief` can take one away.
fn world(brief: &[&str]) -> Snapshot {
    let mut snap = snapshot();
    snap.agents.insert(
        AgentId("main/research/deep".into()),
        agent(Some("main/research"), "Look deeper."),
    );
    for a in snap.agents.values_mut() {
        a.scopes = scopes(&EVERY_SCOPE);
        a.skills.insert("agenda".into(), agenda());
    }
    snap.policy.scopes = scopes(&EVERY_SCOPE);
    snap.super_admins.insert(PrincipalId("local:owner".into()));
    for id in brief {
        snap.agents.get_mut(&AgentId((*id).into())).unwrap().context = AgentContext::Brief;
    }
    snap
}

/// A run of `agent` delegated within a conversation that has an attachment and earlier turns.
fn child(agent: &str) -> RunContext {
    let mut run = run_context(agent, &EVERY_SCOPE, "BRIEF-INSTRUCTION");
    run.root = RunId("r0".into());
    run.work.attachments = vec!["telegram:ops/FILE-MARKER".into()];
    run
}

fn past() -> Vec<Turn> {
    vec![
        Turn {
            from: Some(PrincipalId("local:owner".into())),
            at: Some(now()),
            text: "remember HISTORY-MARKER".into(),
            ..Turn::default()
        },
        Turn {
            text: "noted HISTORY-MARKER".into(),
            calls: vec![PastCall {
                tool: ToolId("agenda.delete".into()),
                outcome: PastOutcome::Done,
                receipt: Some("RECEIPT-MARKER".into()),
            }],
            ..Turn::default()
        },
    ]
}

fn note(marker: &str) -> MemoryHit {
    MemoryHit {
        id: MemoryId("m-1".into()),
        visibility: Visibility::Private,
        text: format!("the plan is {marker}"),
        saved: now(),
    }
}

/// Everything a model would receive.
fn everything(out: &Assembled) -> String {
    let messages: Vec<String> = out
        .conversation
        .iter()
        .map(|m| {
            let images: Vec<&str> = m.images.iter().map(|i| i.data.as_str()).collect();
            format!("{} {}", m.text, images.join(" "))
        })
        .collect();
    format!("{}\n{}", out.system, messages.join("\n"))
}

fn build_with(snapshot: &Snapshot, run: &RunContext) -> Assembled {
    let history = past();
    let (memory, preferences) = ([note("MEMORY-MARKER")], [note("PREFERENCE-MARKER")]);
    assemble(&ContextInput {
        snapshot,
        run,
        history: &history,
        history_cut: true,
        memory: &memory,
        preferences: &preferences,
        now: now(),
    })
    .unwrap()
}

fn markers_in(text: &str) -> Vec<&'static str> {
    MARKERS
        .into_iter()
        .filter(|marker| text.contains(marker))
        .collect()
}

fn tool_ids(out: &Assembled) -> Vec<&str> {
    let mut ids: Vec<&str> = out.tools.iter().map(|t| t.id.0.as_str()).collect();
    ids.sort_unstable();
    ids
}

#[test]
fn a_delegated_brief_agent_gets_its_instruction_and_nothing_of_the_conversation() {
    let ordinary = build_with(&world(&[]), &child("main/research"));
    assert_eq!(
        markers_in(&everything(&ordinary)),
        [
            "HISTORY-MARKER",
            "RECEIPT-MARKER",
            "MEMORY-MARKER",
            "PREFERENCE-MARKER",
            "FILE-MARKER"
        ],
        "an ordinary child keeps what it gets today"
    );

    let out = build_with(&world(&["main/research"]), &child("main/research"));
    assert_eq!(markers_in(&everything(&out)), [""; 0]);
    let texts: Vec<&str> = out.conversation.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["BRIEF-INSTRUCTION"]);
    for gone in [
        "## Conversation History",
        "## Untrusted Reference Data",
        "## Saved Preferences",
        "## Memory",
        "attachments:",
    ] {
        assert!(!out.system.contains(gone), "{gone}: {}", out.system);
    }
    for kept in [
        "Look up events delegated by the parent agent.",
        "- channel: cli",
        "- requester: local:owner",
        "- origin: message",
        "## Current Time",
        "## Delegation",
    ] {
        assert!(out.system.contains(kept), "{kept}: {}", out.system);
    }
}

#[test]
fn a_child_of_a_brief_agent_is_brief_and_its_parent_is_not_narrowed() {
    let snap = world(&["main/research"]);
    assert!(snap.is_brief(&AgentId("main/research/deep".into())));
    assert!(!snap.is_brief(&AgentId("main".into())));
    let deep = build_with(&snap, &child("main/research/deep"));
    assert_eq!(markers_in(&everything(&deep)), [""; 0]);
    let main = build_with(&snap, &child("main"));
    assert_eq!(markers_in(&everything(&main)).len(), 5);
}

#[test]
fn a_brief_agent_keeps_its_skill_tools_but_no_tool_that_reaches_stored_data() {
    let ordinary = build_with(&world(&[]), &child("main/research"));
    assert_eq!(
        tool_ids(&ordinary),
        [
            "agenda.list",
            "delegate",
            "math.eval",
            "memory.forget",
            "memory.save",
            "memory.search",
            "request.stop",
            "schedule.create",
            "schedule.list",
            "skill.inspect",
        ]
    );
    let brief = build_with(&world(&["main/research"]), &child("main/research"));
    assert_eq!(tool_ids(&brief), ["agenda.list", "delegate", "math.eval"]);

    let mut deferred = world(&["main/research"]);
    let research = deferred
        .agents
        .get_mut(&AgentId("main/research".into()))
        .unwrap();
    research.tool_exposure = bot_core::profile::ToolExposure::Deferred;
    let out = build_with(&deferred, &child("main/research"));
    assert_eq!(tool_ids(&out), ["delegate", "math.eval", "tool.search"]);
}

#[test]
fn a_root_brief_agent_answers_the_message_alone() {
    let mut snap = world(&["main"]);
    snap.bindings.insert(
        BindingId("chat".into()),
        Binding {
            agent: AgentId("main".into()),
            source: Adapter::TelegramGroups { bot: "ops".into() },
        },
    );
    let mut run = run_context("main", &EVERY_SCOPE, "what is this?");
    run.principal = PrincipalId("telegram:42".into());
    run.binding = BindingId("chat".into());
    run.origin = RunOrigin::Message;
    run.conversation = Conversation {
        kind: ConversationKind::Channel,
        id: "100200/-100999".into(),
        thread: None,
    };
    run.work.attachments = vec!["telegram:ops/FILE-MARKER".into()];
    run.work.input = JsonPayload(
        json!({
            "text": "what is this?",
            "images": [{"media_type": "image/png", "data": PNG}],
            "surroundings": [{"name": "Eve", "at": 1, "text": "SURROUNDING-MARKER"}],
        })
        .to_string(),
    );
    let out = build_with(&snap, &run);
    assert_eq!(markers_in(&everything(&out)), [""; 0]);
    let texts: Vec<&str> = out.conversation.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["what is this?"]);

    snap.agents
        .get_mut(&AgentId("main".into()))
        .unwrap()
        .context = AgentContext::Conversation;
    let ordinary = build_with(&snap, &run);
    assert_eq!(markers_in(&everything(&ordinary)), MARKERS);
}

#[test]
fn a_root_brief_api_request_is_answered_from_its_last_turn() {
    let turn = |role, content: &str, images: Vec<ImagePart>| ChatTurn {
        role,
        content: content.into(),
        name: None,
        images,
    };
    let image = ImagePart::validated("image/png", PNG).unwrap();
    let mut run = run_context("main", &EVERY_SCOPE, "the question");
    run.principal = PrincipalId("http:openai/build".into());
    run.api = Some(ApiOrigin {
        endpoint: "openai".into(),
        model: "assistant".into(),
    });
    run.work.input = ChatBody {
        turns: vec![
            turn(TurnRole::System, "SURROUNDING-MARKER", vec![]),
            turn(TurnRole::Assistant, "HISTORY-MARKER", vec![]),
            turn(TurnRole::User, "the question", vec![image]),
        ],
    }
    .to_payload();
    let out = build_with(&world(&["main"]), &run);
    assert_eq!(markers_in(&everything(&out)), [""; 0]);
    let texts: Vec<&str> = out.conversation.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["the question"]);
    assert!(!out.system.contains("## Conversation Input"));
}
