//! Telegram group context tests: which surrounding messages travel with a request that calls the bot, and when they stop.
use crate::support::telegram::{BOT_ID, TelegramRig, USER_ID, dm_message, group_message};
use bot_core::{port::Error, state::RunState};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

const STRANGER: u64 = 999_999;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A group message sent `age` seconds ago by `name`.
fn said(message_id: u64, user_id: u64, name: &str, age: u64, text: &str) -> Value {
    let mut message = group_message(message_id, user_id, text);
    message["from"]["first_name"] = json!(name);
    message["date"] = json!(now() - age);
    message
}

fn bodies(rig: &TelegramRig) -> Vec<Value> {
    let accepted = rig.store.inner.accepted();
    accepted
        .iter()
        .map(|item| serde_json::from_str(&item.body).unwrap())
        .collect()
}

/// `name: text` of every surrounding message sent along with the request.
fn context(body: &Value) -> Vec<String> {
    let items = body["surroundings"].as_array().cloned();
    items
        .unwrap_or_default()
        .iter()
        .map(|item| {
            format!(
                "{}: {}",
                item["name"].as_str().unwrap(),
                item["text"].as_str().unwrap()
            )
        })
        .collect()
}

#[tokio::test]
async fn a_call_brings_the_surrounding_messages_oldest_first_and_only_when_enabled() {
    let chatter = || {
        let mut other_bot = said(12, 555, "Feed Bot", 80, "deploy finished");
        other_bot["from"]["is_bot"] = json!(true);
        let mut topic = said(13, USER_ID, "Alex", 70, "topic chatter");
        topic["is_topic_message"] = json!(true);
        topic["message_thread_id"] = json!(77);
        let mut photo = said(14, STRANGER, "Sam", 60, "");
        photo.as_object_mut().unwrap().remove("text");
        photo["photo"] = json!([{"file_id": "PHOTO_1", "width": 10, "height": 10}]);
        vec![
            said(10, USER_ID, "Alex", 100, "the new layout\nlooks heavy"),
            said(11, STRANGER, "Sam]", 90, "agreed"),
            other_bot,
            topic,
            photo,
            said(15, USER_ID, "Alex", 0, "@ops_bot what do you think?"),
        ]
    };
    let mut rig = TelegramRig::start(json!({"group_context": 50})).await;
    rig.receive(chatter()).await;
    let body = bodies(&rig).remove(0);
    assert_eq!(
        context(&body),
        [
            "Alex: the new layout looks heavy",
            "Sam: agreed",
            "Sam: [Attachment: photo · ref telegram:ops/PHOTO_1]"
        ]
    );
    let sent_at = body["surroundings"][0]["at"].as_u64().unwrap();
    assert!(now() - sent_at >= 100, "Telegram's own send time");
    assert_eq!(body["text"], "what do you think?");
    let accepted = rig.store.inner.accepted();
    assert_eq!(accepted.len(), 1, "chatter never starts a run");
    assert_eq!(accepted[0].target, "agent main what do you think?");

    let mut off = TelegramRig::start(json!({})).await;
    off.receive(chatter()).await;
    assert!(bodies(&off)[0].get("surroundings").is_none());
}

#[tokio::test]
async fn what_was_said_before_an_answer_can_still_be_asked_about() {
    let mut rig = TelegramRig::start(json!({"group_context": 50})).await;
    rig.receive(vec![
        said(10, STRANGER, "Sam", 50, "closing day is January 15"),
        said(11, USER_ID, "Alex", 40, "@ops_bot what does plan A cost?"),
    ])
    .await;
    let first = rig.store.inner.accepted()[0].run.clone();
    rig.store.set_progress(&first, RunState::Succeeded);
    rig.receive(vec![said(
        12,
        USER_ID,
        "Alex",
        0,
        "@ops_bot when was closing day again?",
    )])
    .await;
    assert_eq!(
        context(&bodies(&rig)[1]),
        [
            "Sam: closing day is January 15",
            "Alex: what does plan A cost?"
        ],
        "a call is kept the way the bot received it, so history can recognise it"
    );
}

#[tokio::test]
async fn context_is_bounded_by_count_age_length_and_the_intake_body_limit() {
    let mut rig = TelegramRig::start(json!({"group_context": 2})).await;
    let day = 24 * 60 * 60;
    rig.receive(vec![
        said(10, STRANGER, "Sam", day + 60, "yesterday"),
        said(11, STRANGER, "Sam", 40, "one"),
        said(12, STRANGER, "Sam", 30, "two"),
        said(13, STRANGER, "Sam", 20, &"가".repeat(1_500)),
        said(14, USER_ID, "Alex", 0, "@ops_bot summarize"),
    ])
    .await;
    let seen = context(&bodies(&rig)[0]);
    assert_eq!(seen[0], "Sam: two");
    assert_eq!(seen[1], format!("Sam: {}…", "가".repeat(1_000)));
    assert_eq!(seen.len(), 2);

    let mut rig =
        TelegramRig::start_with_limits(json!({"group_context": 50}), json!({"body_bytes": 1_000}))
            .await;
    let mut messages: Vec<Value> = (10..40)
        .map(|id| said(id, STRANGER, "Sam", 100 - id, &format!("message {id}")))
        .collect();
    messages.push(said(40, USER_ID, "Alex", 0, "@ops_bot summarize"));
    rig.receive(messages).await;
    let body = bodies(&rig).remove(0);
    assert!(body.to_string().len() <= 1_000, "the call must still fit");
    let seen = context(&body);
    assert!((5..30).contains(&seen.len()), "{}", seen.len());
    assert_eq!(seen.last().unwrap(), "Sam: message 39", "newest are kept");
}

#[tokio::test]
async fn a_retried_update_sends_the_same_context_once() {
    let mut rig = TelegramRig::start(json!({"group_context": 1})).await;
    rig.receive(vec![said(10, STRANGER, "Sam", 50, "look at this")])
        .await;
    rig.store.inner.fail_next(Error::Unavailable);
    let call = json!({"ok": true, "result": [
        {"update_id": 2, "message": said(11, USER_ID, "Alex", 0, "@ops_bot thoughts?")}
    ]});
    let mut offset = Some(2);
    for _ in 0..2 {
        rig.tg.push_updates(call.clone());
        rig.gateway
            .poll_once(&rig.install, &mut offset, &rig.stop)
            .await
            .unwrap();
    }
    assert_eq!(offset, Some(3));
    assert_eq!(context(&bodies(&rig)[0]), ["Sam: look at this"]);
}

#[tokio::test]
async fn direct_messages_never_carry_group_context() {
    let mut rig = TelegramRig::start(json!({"group_context": 50})).await;
    rig.receive(vec![
        said(10, USER_ID, "Alex", 10, "group chatter"),
        dm_message(11, "hello"),
    ])
    .await;
    let accepted = rig.store.inner.accepted();
    assert_eq!(accepted.len(), 1);
    assert_eq!(
        accepted[0].conversation,
        format!("direct:{BOT_ID}/{USER_ID}:")
    );
    assert!(bodies(&rig)[0].get("surroundings").is_none());
}
