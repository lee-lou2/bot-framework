//! Integration tests for configurable Slack `ack_after_secs` slow-run check-ins and customizable `gateway.copy`.
use bot_core::{
    id::BindingId,
    state::{Conversation, ConversationKind, RunState},
};
use bot_gateway::{
    delivery::Sender,
    host::HostConfig,
    reply::ReplyBody,
    testing::{
        ports::outgoing,
        slack::{dm_frame, mention_frame},
    },
};
use std::time::Duration;

use crate::support::{personal, settle, ux::ux_rig_with_host};

fn custom_host(ack_after_secs: u64, copy_json: &str) -> HostConfig {
    HostConfig::from_json(&format!(
        r#"{{
            "slack": {{
                "workspaces": {{
                    "home": {{
                        "team_id": "T1",
                        "app_id": "A1",
                        "dm": true,
                        "bot_token": "bot-token",
                        "app_token": "app-token",
                        "ack_after_secs": {ack_after_secs},
                        "channels": {{"planning": "C1", "ops": "C2"}}
                    }}
                }}
            }},
            "copy": {copy_json},
            "limits": {{"per_principal_per_min": 50}}
        }}"#
    ))
    .unwrap()
}

#[tokio::test]
async fn ack_after_secs_skips_fast_dms_and_posts_custom_check_in_for_slow_dms() {
    let host = custom_host(
        1,
        r#"{
            "⏳ {doing}": "{doing}",
            "Drafting reply": "Checking on that for you.",
            "Running tool: {tool}": "Looking up records..."
        }"#,
    );
    let rig = ux_rig_with_host(
        vec![personal()],
        host,
        Some((Duration::from_millis(25), Duration::from_secs(30))),
    )
    .await;

    // 1) Fast DM finishing well before `ack_after_secs` (1s) never posts a check-in message.
    rig.slack
        .push(dm_frame("E-fast", "T1", "D1", "U1", "10.1", "quick"))
        .await;
    assert!(
        rig.slack
            .until(|s| s.acks().contains(&"E-fast".into()))
            .await
    );
    assert!(
        rig.slack
            .until(|s| !s.calls("reactions.add").is_empty())
            .await
    );
    let fast_run = rig.store.inner.accepted()[0].run.clone();
    tokio::time::sleep(Duration::from_millis(120)).await;
    rig.store.set_progress(&fast_run, RunState::Succeeded);
    assert!(
        rig.slack
            .until(|s| s
                .calls("reactions.add")
                .iter()
                .any(|c| c.body["name"] == "white_check_mark"))
            .await
    );
    assert!(
        rig.slack.calls("chat.postMessage").is_empty(),
        "fast DM must not post any check-in message"
    );

    // 2) Slow DM crossing `ack_after_secs` (1s) posts custom check-in copy without forced hourglass,
    //    updates when tool runs, and deletes cleanly before the real reply arrives.
    rig.slack
        .push(dm_frame("E-slow", "T1", "D1", "U1", "10.2", "slow"))
        .await;
    assert!(
        rig.slack
            .until(|s| s.acks().contains(&"E-slow".into()))
            .await
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        rig.slack.calls("chat.postMessage").is_empty(),
        "must not post before ack_after_secs elapses"
    );
    assert!(
        rig.slack
            .until(|s| !s.calls("chat.postMessage").is_empty())
            .await
    );
    let check_in = rig.slack.calls("chat.postMessage").remove(0);
    assert_eq!(check_in.body["text"], "Checking on that for you.");
    assert!(check_in.body.get("thread_ts").is_none());

    let slow_run = rig.store.inner.accepted()[1].run.clone();
    rig.store
        .set_progress_detail(&slow_run, RunState::Leased, None, Some("agenda.list"));
    assert!(
        rig.slack
            .until(|s| !s.calls("chat.update").is_empty())
            .await
    );
    let update = rig.slack.calls("chat.update").remove(0);
    assert_eq!(update.body["ts"], check_in.reply["ts"]);
    assert_eq!(update.body["text"], "Looking up records...");

    let mut item = outgoing(
        "personal",
        1,
        "direct",
        "slack:home/U1",
        Conversation {
            kind: ConversationKind::Direct,
            id: "D1".into(),
            thread: None,
        },
        r#"{"text":"final answer"}"#,
    );
    item.key.run = slow_run.clone();
    item.binding = BindingId("direct".into());
    let body = ReplyBody {
        text: Some("final answer".into()),
        approval: None,
        attachments: vec![],
    };
    let _ = rig
        .gateway
        .sender()
        .send(&personal().build(), &item, &body)
        .await;
    rig.store.set_progress(&slow_run, RunState::Succeeded);
    settle().await;
    let calls = rig.slack.all_calls();
    let del_pos = calls
        .iter()
        .rposition(|c| c.method == "chat.delete" && c.body["ts"] == check_in.reply["ts"])
        .expect("check-in message deleted");
    let answer_pos = calls
        .iter()
        .rposition(|c| c.method == "chat.postMessage" && c.body["text"] == "final answer")
        .expect("final answer posted");
    assert!(
        del_pos < answer_pos,
        "check-in must be deleted before real answer"
    );
}

#[tokio::test]
async fn fixed_check_in_copy_skips_redundant_updates_and_thread_stream_uses_custom_copy() {
    let host = custom_host(
        1,
        r#"{
            "⏳ {doing}": "One moment while I check.",
            "Drafting reply": "Preparing summary",
            "Running tool: {tool}": "Reading workspace data"
        }"#,
    );
    let rig = ux_rig_with_host(
        vec![personal()],
        host,
        Some((Duration::from_millis(25), Duration::from_secs(30))),
    )
    .await;

    // 1) Fixed DM check-in without `{doing}` posts once and skips redundant `chat.update` when tool changes.
    rig.slack
        .push(dm_frame("E-dm", "T1", "D1", "U1", "20.1", "check"))
        .await;
    assert!(
        rig.slack
            .until(|s| !s.calls("chat.postMessage").is_empty())
            .await
    );
    let posted = rig.slack.calls("chat.postMessage").remove(0);
    assert_eq!(posted.body["text"], "One moment while I check.");
    let dm_run = rig.store.inner.accepted()[0].run.clone();
    rig.store
        .set_progress_detail(&dm_run, RunState::Leased, None, Some("agenda.list"));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        rig.slack.calls("chat.update").is_empty(),
        "identical fixed check-in text must not emit redundant chat.update calls"
    );

    // 2) Channel thread stream uses customized copy cleanly without raw tool IDs or English defaults.
    rig.slack
        .push(mention_frame(
            "E-ch",
            "T1",
            "C1",
            "U1",
            "30.1",
            "<@UBOT> report",
        ))
        .await;
    assert!(
        rig.slack
            .until(|s| !s.calls("chat.startStream").is_empty())
            .await
    );
    let started = rig.slack.calls("chat.startStream").remove(0);
    assert_eq!(started.body["chunks"][0]["title"], "Preparing summary");
    let ch_run = rig.store.inner.accepted()[1].run.clone();
    rig.store
        .set_progress_detail(&ch_run, RunState::Leased, None, Some("agenda.list"));
    assert!(
        rig.slack
            .until(|s| s
                .calls("chat.appendStream")
                .iter()
                .any(|c| c.body["chunks"][0]["title"] == "Reading workspace data"))
            .await
    );
}
