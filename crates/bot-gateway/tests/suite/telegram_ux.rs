//! Telegram progress feedback tests: failure notices and the typing indicator across run states.
use crate::support::telegram::{
    FakeTelegram, GROUP_ID, TelegramRig, USER_ID, dm_message, group_message,
};
use axum::http::StatusCode;
use bot_core::{id::RunId, state::RunState};
use serde_json::{Value, json};
use std::time::Duration;

const DEFAULT_NOTICE: &str = "Sorry, I couldn't finish that request. Please try again.";

fn accepted_runs(rig: &TelegramRig) -> Vec<RunId> {
    let accepted = rig.store.inner.accepted();
    accepted.into_iter().map(|item| item.run).collect()
}

/// Waits until every accepted run shows 👀, so a later state change is seen as a transition.
async fn watched(rig: &TelegramRig) -> Vec<RunId> {
    let runs = accepted_runs(rig);
    assert!(
        rig.tg
            .until(|tg| tg.calls("setMessageReaction").len() >= runs.len())
            .await
    );
    runs
}

/// Gives the 20 ms watchers several polls to do something they should not.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(150)).await;
}

fn topic_mention(message_id: u64) -> Value {
    let mut message = group_message(message_id, USER_ID, "@ops_bot check the queue");
    message["is_topic_message"] = json!(true);
    message["message_thread_id"] = json!(77);
    message
}

#[tokio::test]
async fn a_dead_run_is_reported_once_and_as_a_reply_in_groups() {
    let mut rig = TelegramRig::start(json!({})).await;
    let messages = vec![dm_message(10, "hello"), topic_mention(20)];
    rig.receive(messages.clone()).await;
    for run in watched(&rig).await {
        rig.store.set_progress(&run, RunState::Dead);
    }
    assert!(rig.tg.until(|tg| tg.bodies("sendMessage").len() >= 2).await);
    // A redelivered update converges on the same runs and must not repeat the notice.
    rig.receive(messages).await;
    settle().await;

    let mut sent = rig.tg.bodies("sendMessage");
    sent.sort_by_key(|body| body["chat_id"].as_i64());
    let link_preview = json!({"is_disabled": true});
    assert_eq!(
        sent,
        [
            json!({
                "chat_id": GROUP_ID,
                "text": DEFAULT_NOTICE,
                "link_preview_options": link_preview,
                "message_thread_id": 77,
                "reply_parameters": {"message_id": 20, "allow_sending_without_reply": true}
            }),
            json!({
                "chat_id": USER_ID,
                "text": DEFAULT_NOTICE,
                "link_preview_options": link_preview
            }),
        ]
    );
    for message_id in [10, 20] {
        assert!(
            rig.tg
                .bodies("setMessageReaction")
                .iter()
                .any(|body| body["message_id"] == message_id && body["reaction"] == json!([]))
        );
    }
}

#[tokio::test]
async fn finished_and_cancelled_runs_send_no_failure_notice() {
    let mut rig = TelegramRig::start(json!({})).await;
    rig.receive(vec![dm_message(10, "one"), dm_message(11, "two")])
        .await;
    let runs = watched(&rig).await;
    rig.store.set_progress(&runs[0], RunState::Succeeded);
    rig.store.set_progress(&runs[1], RunState::Cancelled);
    assert!(
        rig.tg
            .until(|tg| tg.bodies("setMessageReaction").len() >= 4)
            .await
    );
    settle().await;
    assert!(rig.tg.calls("sendMessage").is_empty());
}

#[tokio::test]
async fn a_run_that_died_before_the_first_poll_is_still_reported() {
    let mut rig =
        TelegramRig::start(json!({"failure_notice": "잠시 후 다시 말씀해 주세요."})).await;
    rig.store.accept_as(RunState::Dead);
    rig.receive(vec![dm_message(10, "hello")]).await;
    assert!(rig.tg.until(|tg| !tg.calls("sendMessage").is_empty()).await);
    settle().await;
    let sent = rig.tg.bodies("sendMessage");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["text"], "잠시 후 다시 말씀해 주세요.");
    assert!(
        rig.tg.calls("setMessageReaction").is_empty(),
        "a finished run never starts progress feedback"
    );
}

#[tokio::test]
async fn an_unsent_notice_is_retried_but_an_uncertain_one_is_not() {
    let mut rig = TelegramRig::start(json!({})).await;
    rig.tg.fail_next(
        "sendMessage",
        StatusCode::UNAUTHORIZED,
        json!({"ok": false, "error_code": 401, "description": "Unauthorized"}),
    );
    rig.receive(vec![dm_message(10, "hello")]).await;
    rig.store
        .set_progress(&accepted_runs(&rig)[0], RunState::Dead);
    assert!(rig.tg.until(|tg| tg.calls("sendMessage").len() >= 2).await);
    settle().await;
    assert_eq!(
        rig.tg.calls("sendMessage").len(),
        2,
        "one refusal, one send"
    );

    rig.tg.fail_next(
        "sendMessage",
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"ok": false, "error_code": 500, "description": "Internal"}),
    );
    rig.receive(vec![dm_message(11, "again")]).await;
    rig.store
        .set_progress(&accepted_runs(&rig)[1], RunState::Dead);
    assert!(rig.tg.until(|tg| tg.calls("sendMessage").len() >= 3).await);
    settle().await;
    assert_eq!(rig.tg.calls("sendMessage").len(), 3, "it may have arrived");
}

#[tokio::test]
async fn typing_continues_for_a_delegated_child_and_pauses_when_people_must_act() {
    let mut rig = TelegramRig::start(json!({})).await;
    rig.receive(vec![dm_message(10, "research this")]).await;
    let run = watched(&rig).await.remove(0);
    for (case, child, approval, typing) in [
        ("child working", Some("main/research"), false, true),
        (
            "child awaiting approval",
            Some("main/research"),
            true,
            false,
        ),
        ("run awaiting approval", None, true, false),
        ("operator hold", None, false, false),
        ("child working again", Some("main/research"), false, true),
    ] {
        rig.store
            .set_progress_detail(&run, RunState::Waiting, child, None);
        rig.store.set_waiting_approval(&run, approval);
        settle().await;
        let before = rig.tg.calls("sendChatAction").len();
        if typing {
            let resumed = |tg: &FakeTelegram| tg.calls("sendChatAction").len() > before;
            assert!(rig.tg.until(resumed).await, "{case}");
        } else {
            settle().await;
            assert_eq!(rig.tg.calls("sendChatAction").len(), before, "{case}");
        }
    }
}
