//! Tests for pictures a tool hands over: the lines in the stored result, numbering, the run's cap, and replay.

use super::*;
use crate::ports::Ran;
use bot_core::{
    ledger::CallPhase,
    pictures::{Picture, PictureKind},
    state::ConversationKind,
};

const PAYLOAD: &str = r#"{"content":[{"text":"ok","type":"text"}],"isError":false}"#;

fn pictured(count: usize) -> Ran {
    let picture = |n: usize| Picture {
        kind: PictureKind::Png,
        data: vec![n as u8; 3],
    };
    Ran::Pictured(
        JsonPayload(PAYLOAD.into()),
        (0..count).map(picture).collect(),
    )
}

/// A world whose run `chat` posts to a push conversation.
fn chat_world() -> World {
    let w = World::new();
    let mut run = owner_run("chat", 1);
    run.conversation.kind = ConversationKind::Direct;
    w.ledger.add_run(run);
    w
}

fn list(w: &World, run: &str, call: &str) -> String {
    done(w.call_on(&w.broker, run, 1, call, "agenda.list", "{}"))
}

fn lines(payload: &str) -> Vec<String> {
    let value: serde_json::Value = serde_json::from_str(payload).unwrap();
    value["content"].as_array().unwrap()[1..]
        .iter()
        .flat_map(|item| item["text"].as_str().unwrap().lines().map(str::to_owned))
        .collect()
}

#[test]
fn the_result_ends_with_one_line_per_picture_and_a_replay_returns_it_without_rerunning() {
    let w = chat_world();
    w.runner.script(pictured(2));
    let first = list(&w, "chat", "c1");
    assert_eq!(
        lines(&first),
        [
            "[picture 1 goes to the person with your reply]",
            "[picture 2 goes to the person with your reply]"
        ]
    );
    assert!(matches!(&w.ledger.phase("chat", "c1"), CallPhase::Done(p) if p.0 == first));
    assert_eq!(list(&w, "chat", "c1"), first, "replay is byte identical");
    assert_eq!(w.runner.jobs().len(), 1);
    assert_eq!(w.ledger.pictures().len(), 2, "a replay holds nothing again");

    w.runner.script(pictured(1));
    assert_eq!(
        lines(&list(&w, "chat", "c2")),
        ["[picture 3 goes to the person with your reply]"],
        "numbers run across calls"
    );
}

#[test]
fn a_run_holds_at_most_eight_and_says_how_many_it_left_out() {
    let w = chat_world();
    for (call, count) in [("c1", 4), ("c2", 3)] {
        w.runner.script(pictured(count));
        list(&w, "chat", call);
    }
    w.runner.script(pictured(3));
    assert_eq!(
        lines(&list(&w, "chat", "c3")),
        [
            "[picture 8 goes to the person with your reply]",
            "[2 pictures were left out: a reply can carry at most 8]"
        ]
    );
    w.runner.script(pictured(1));
    assert_eq!(
        lines(&list(&w, "chat", "c4")),
        ["[a picture was left out: a reply can carry at most 8]"]
    );
    assert_eq!(w.ledger.pictures().len(), 8);
}

#[test]
fn a_conversation_that_cannot_carry_pictures_says_so() {
    let w = World::new();
    w.runner.script(pictured(1));
    assert_eq!(
        lines(&done(w.call("c1", "agenda.list", "{}"))),
        ["[picture 1 stays behind: only chat replies carry pictures]"]
    );
}

#[test]
fn a_held_step_keeps_the_pictures_back_with_the_result() {
    let w = chat_world();
    w.effects
        .set_unresolved(&[("s1", bot_core::state::EffectState::Started, None)]);
    w.runner.script(pictured(1));
    assert!(is_held(&w.call_on(
        &w.broker,
        "chat",
        1,
        "c1",
        "agenda.sync",
        "{}"
    )));
    assert!(w.ledger.pictures().is_empty());
}

#[test]
fn a_follow_up_wake_keeps_both_the_lines_and_the_schedule() {
    let w = World::new();
    let mut report = tool(Risk::Write, &["upload.write", "schedule.create"]);
    report.effects = true;
    w.publish(
        base("r1")
            .role("owner", &["run", "upload.write", "schedule.create"])
            .policy_scopes(&["run", "upload.write", "schedule.create"])
            .tool("main", "report.upload", report)
            .build(),
    );
    let mut run = run_context(
        "personal",
        "chat",
        1,
        "local:owner",
        "main",
        &["run", "upload.write", "schedule.create"],
    );
    run.conversation.kind = ConversationKind::Channel;
    w.ledger.add_run(run);
    let wake = r#"{"_meta":{"bot/wake":{"at":"2030-01-01T12:00:00Z","instruction":"again"}},"content":[],"isError":false}"#;
    w.runner.script(Ran::Pictured(
        JsonPayload(wake.into()),
        match pictured(1) {
            Ran::Pictured(_, pictures) => pictures,
            _ => unreachable!(),
        },
    ));
    let payload = done(w.call_on(&w.broker, "chat", 1, "c1", "report.upload", "{}"));
    assert_eq!(
        payload,
        r#"{"content":[{"text":"[picture 1 goes to the person with your reply]","type":"text"}],"isError":false}"#
    );
    assert_eq!(w.schedules.wakes().len(), 1);
    assert_eq!(w.ledger.pictures().len(), 1);
}
