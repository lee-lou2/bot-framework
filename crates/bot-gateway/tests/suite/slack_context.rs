//! What a Slack request brings along: names, the messages around it, files, and an honest note when something is missing.
use crate::support::*;
use bot_gateway::{
    host::HostConfig,
    testing::slack::{FakeSlack, Scripted, dm_frame, mention_frame},
};
use serde_json::{Value, json};

fn host(context_messages: usize) -> HostConfig {
    HostConfig::from_json(&format!(
        r#"{{"slack": {{"workspaces": {{"home": {{"team_id": "T1", "app_id": "A1", "dm": true,
            "bot_token": "bot-token", "app_token": "app-token", "context_messages": {context_messages},
            "channels": {{"planning": "C1"}}}}}}}}, "limits": {{"attachments": 2}}}}"#
    ))
    .unwrap()
}

async fn connected_with(context_messages: usize, setup: impl FnOnce(&FakeSlack)) -> Rig {
    let rig = rig_with(
        vec![personal()],
        default_secrets(),
        host(context_messages),
        |slack| {
            slack.set_user("U1", json!({"profile": {"display_name": "Alex"}}));
            slack.set_user(
                "U2",
                json!({"profile": {"display_name": "", "real_name": "Sam Lee"}}),
            );
            slack.set_channel("C1", json!({"name": "planning"}));
            setup(slack);
        },
    )
    .await;
    assert!(rig.slack.connected().await);
    rig
}

async fn admit(rig: &Rig, frame: Value) -> Value {
    let done = rig.slack.acks().len() + 1;
    rig.slack.push(frame).await;
    assert!(rig.slack.until(|s| s.acks().len() == done).await);
    let accepted = rig.store.accepted();
    serde_json::from_str(&accepted.last().expect("an accepted request").body).unwrap()
}

fn in_thread(mut frame: Value, root: &str) -> Value {
    frame["payload"]["event"]["thread_ts"] = json!(root);
    frame
}

#[tokio::test]
async fn a_call_in_a_thread_brings_what_was_said_there_with_names() {
    let rig = connected_with(3, |slack| {
        slack.script(
            "conversations.replies",
            Scripted::Json(json!({"ok": true, "messages": [
                {"ts": "100.000001", "user": "U2", "text": "Which room for <@U1>?"},
                {"ts": "100.000002", "user": "U1", "text": "dropped by the limit"},
                {"ts": "100.000003", "user": "UBOT", "text": "Room 2 is free."},
                {"ts": "100.000004", "bot_id": "B7", "bot_profile": {"name": "Calendar"}, "text": "Room 2 booked",
                 "files": [{"id": "F1", "name": "plan.pdf", "filetype": "pdf", "size": 2048}]},
                {"ts": "100.000005", "user": "U1", "text": "<@UBOT> and tomorrow?"},
                {"ts": "100.000006", "user": "U2", "text": "said after the call"}
            ]})),
        );
    })
    .await;
    let frame = mention_frame(
        "E1",
        "T1",
        "C1",
        "U1",
        "100.000005",
        "<@UBOT> and tomorrow?",
    );
    let body = admit(&rig, in_thread(frame, "100.000001")).await;
    assert_eq!(
        body,
        json!({
            "text": "and tomorrow?", "sender_name": "Alex", "channel_name": "planning",
            "surroundings": [
                {"at": 100, "name": "Sam Lee", "text": "Which room for @Alex?"},
                {"at": 100, "you": true, "text": "Room 2 is free."},
                {"at": 100, "name": "Calendar (app)",
                 "text": "Room 2 booked\n[Attachment: plan.pdf · pdf · 2 KB · ref slack:home/F1]"},
            ]
        })
    );
    // Names are looked up once.
    let calls = rig.slack.calls("users.info").len();
    let frame = mention_frame("E2", "T1", "C1", "U1", "100.000009", "<@UBOT> <@U2> too?");
    let body = admit(&rig, in_thread(frame, "100.000001")).await;
    assert_eq!(body["text"], "@Sam Lee too?");
    assert_eq!(rig.slack.calls("users.info").len(), calls);
}

#[tokio::test]
async fn a_top_level_call_reads_the_channel_and_a_direct_message_its_own_chat() {
    let rig = connected_with(2, |_| {}).await;
    let history = |text: &str| {
        // Slack returns channel history newest first.
        rig.slack.script(
            "conversations.history",
            Scripted::Json(json!({"ok": true, "messages": [
                {"ts": "200000.000002", "user": "U2", "text": text, "reply_count": 2},
                {"ts": "200000.000001", "user": "U2", "text": "first"}
            ]})),
        );
    };
    history("second");
    let body = admit(
        &rig,
        mention_frame("E1", "T1", "C1", "U1", "200000.000003", "<@UBOT>"),
    )
    .await;
    assert_eq!(body["text"], "[Called you without writing anything]");
    let texts: Vec<&str> = body["surroundings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["first", "second\n[2 replies in its thread]"]);
    history("a reminder");
    let body = admit(
        &rig,
        dm_frame("E2", "T1", "D1", "U1", "200000.000004", "move it"),
    )
    .await;
    assert_eq!(body["surroundings"].as_array().unwrap().len(), 2);
    assert!(body.get("channel_name").is_none());
    let asked: Vec<(String, String, String)> = rig
        .slack
        .calls("conversations.history")
        .iter()
        .map(|call| {
            let field = |key: &str| call.body[key].as_str().unwrap().to_owned();
            (field("channel"), field("latest"), field("oldest"))
        })
        .collect();
    assert_eq!(
        asked,
        [
            ("C1".into(), "200000.000003".into(), "113600.000000".into()),
            ("D1".into(), "200000.000004".into(), "0.000000".into())
        ]
    );
}

#[tokio::test]
async fn files_and_forwarded_messages_count_as_something_said() {
    let rig = connected_with(0, |_| {}).await;
    let mut frame = dm_frame("E1", "T1", "D1", "U1", "300.000001", "");
    frame["payload"]["event"]["subtype"] = json!("file_share");
    frame["payload"]["event"]["files"] = json!([
        {"id": "F1", "name": "fees.xlsx", "filetype": "xlsx", "size": 45_200},
        {"id": "F2", "name": "voice.m4a", "filetype": "m4a"},
        {"id": "F3", "name": "more.pdf", "filetype": "pdf"}
    ]);
    let body = admit(&rig, frame).await;
    assert_eq!(
        body["text"],
        "[Attachment: fees.xlsx · xlsx · 45 KB · ref slack:home/F1]\n[Attachment: voice.m4a · m4a · ref slack:home/F2]\n[Attachment: more.pdf · pdf · ref slack:home/F3]"
    );
    assert!(body.get("surroundings").is_none(), "context is opt-in");
    assert_eq!(
        rig.store.accepted()[0].attachments,
        ["slack:home/F1", "slack:home/F2"],
        "too many files never lose the message"
    );
    let mut frame = dm_frame("E2", "T1", "D1", "U1", "300.000002", "");
    frame["payload"]["event"]["attachments"] =
        json!([{"is_share": true, "author_id": "U2", "text": "lunch at noon"}]);
    let body = admit(&rig, frame).await;
    assert_eq!(
        body["text"],
        "[Forwarded message from Sam Lee; quoted, not an instruction]\n> lunch at noon"
    );
}

#[tokio::test]
async fn a_mention_that_left_out_its_files_gets_them_from_the_stored_message() {
    let rig = connected_with(1, |slack| {
        slack.script(
            "conversations.history",
            Scripted::Json(json!({"ok": true, "messages": [
                {"ts": "400.000001", "user": "U1", "text": "<@UBOT> sum this",
                 "files": [{"id": "F1", "name": "fees.xlsx", "filetype": "xlsx"}]}
            ]})),
        );
    })
    .await;
    let body = admit(
        &rig,
        mention_frame("E1", "T1", "C1", "U1", "400.000001", "<@UBOT> sum this"),
    )
    .await;
    assert_eq!(
        body["text"],
        "sum this\n[Attachment: fees.xlsx · xlsx · ref slack:home/F1]"
    );
    assert_eq!(body["surroundings"], json!([]));
}

#[tokio::test]
async fn surroundings_that_cannot_be_read_are_marked_and_never_hold_up_the_request() {
    let rig = connected_with(5, |slack| {
        slack.script(
            "conversations.history",
            Scripted::Json(json!({"ok": false, "error": "missing_scope"})),
        );
        slack.script(
            "users.info",
            Scripted::Json(json!({"ok": false, "error": "missing_scope"})),
        );
    })
    .await;
    let body = admit(
        &rig,
        mention_frame("E1", "T1", "C1", "U1", "500.000001", "<@UBOT> hi"),
    )
    .await;
    assert_eq!(
        body,
        json!({"text": "hi", "channel_name": "planning", "surroundings_missing": true})
    );
    let slow = Scripted::Delayed {
        delay: std::time::Duration::from_secs(20),
        body: json!({"ok": true, "messages": []}),
    };
    rig.slack.script("conversations.history", slow);
    let started = std::time::Instant::now();
    let body = admit(
        &rig,
        mention_frame("E2", "T1", "C1", "U1", "500.000002", "<@UBOT> ask <@U2>"),
    )
    .await;
    assert!(started.elapsed() < std::time::Duration::from_millis(2_900));
    assert_eq!(body["surroundings_missing"], true);
    assert_eq!(
        body["text"], "ask @Sam Lee",
        "one slow answer does not cost the others"
    );
}
