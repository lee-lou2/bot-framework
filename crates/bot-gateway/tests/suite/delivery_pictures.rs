//! A reply with a picture keeps its text whatever happens to the file.

use crate::delivery_support::{Rig, rig, settled, to_channel};
use crate::support::{
    telegram::{FakeTelegram, GROUP_ID, USER_ID, group_and_dm_profile, host_with_groups},
    ux::UxStore,
};
use axum::http::StatusCode;
use bot_core::{
    intake::PushTransportId,
    state::{Conversation, ConversationKind},
};
use bot_gateway::{
    delivery::Deliverer,
    ingress::Ingress,
    telegram::{TelegramGateway, api::TelegramApi},
    testing::{
        MemoryPrivate, MemorySecrets, TestCatalog,
        ports::{MemoryBroker, MemoryLedger, MemoryOutbox, outgoing},
        slack::Scripted,
    },
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::net::TcpListener;

const BOT_TOKEN_NAME: &str = "telegram-bot-token";
const NOTE: &str = "A file could not be attached to this reply.";
const UNSURE: &str = "A file may not have been attached to this reply.";

const SLOT: &str = "files.getUploadURLExternal";
const BYTES: &str = "upload";
const COMPLETE: &str = "files.completeUploadExternal";
/// What a sender gives an upload in these tests, and a server that takes far longer.
const BUDGET: Duration = Duration::from_secs(1);
const STALL: Duration = Duration::from_secs(5);

fn shot(text: &str) -> Value {
    json!({"text": text, "attachments": [{"name": "picture-1.png", "type": "image/png", "data": "iVBORw0K"}]})
}

fn bare() -> Value {
    let mut body = shot("x");
    body.as_object_mut().unwrap().remove("text");
    body
}

fn status(status: u16, retry_after: Option<u64>) -> Scripted {
    Scripted::Raw {
        status,
        retry_after,
        body: "no".into(),
    }
}

fn stalls() -> Scripted {
    Scripted::Delayed {
        delay: STALL,
        body: json!({"ok": true}),
    }
}

fn missing_scope() -> Scripted {
    Scripted::Json(json!({"ok": false, "error": "missing_scope"}))
}

/// A server that takes a connection and closes it without answering.
async fn hangs_up() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    url
}

/// Every way an upload can fail while nothing is published yet, with the retry it leaves a body without text.
async fn before_publishing() -> Vec<(&'static str, &'static str, Scripted, &'static str)> {
    let lost = hangs_up().await;
    let slot_of_a_lost_server =
        Scripted::Json(json!({"ok": true, "upload_url": lost, "file_id": "F9"}));
    let retried = "notsent:BeforeWrite:0";
    vec![
        ("slot 500", SLOT, status(500, None), retried),
        ("slot connection lost", SLOT, Scripted::Drop, retried),
        ("slot timed out", SLOT, stalls(), retried),
        (
            "slot rate limited",
            SLOT,
            status(429, Some(30)),
            "notsent:RateLimited:30",
        ),
        (
            "slot without a url",
            SLOT,
            Scripted::Json(json!({"ok": true})),
            retried,
        ),
        ("upload refused", BYTES, status(404, None), retried),
        (
            "upload connection lost",
            SLOT,
            slot_of_a_lost_server,
            retried,
        ),
        ("upload timed out", BYTES, stalls(), retried),
    ]
}

async fn send_hurried(rig: &Rig, body: Value) {
    to_channel(rig, 1, body);
    rig.impatient(BUDGET).tick().await.unwrap();
}

fn posted(rig: &Rig) -> Vec<String> {
    rig.slack
        .calls("chat.postMessage")
        .iter()
        .map(|call| call.body["blocks"][0]["text"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn slack_failing_before_the_file_is_published_still_delivers_the_text() {
    for (case, method, reply, _) in before_publishing().await {
        let rig = rig().await;
        rig.slack.script(method, reply);
        send_hurried(&rig, shot("the answer")).await;
        assert_eq!(posted(&rig), [format!("the answer\n\n{NOTE}")], "{case}");
        assert!(
            settled(&rig)[0].starts_with("confirmed:C1:"),
            "{case}: {:?}",
            settled(&rig)
        );
        assert!(rig.slack.calls(COMPLETE).is_empty(), "{case}");
    }
}

#[tokio::test]
async fn a_slack_file_on_its_own_is_tried_again_after_a_failure_before_publishing() {
    for (case, method, reply, retried) in before_publishing().await {
        let rig = rig().await;
        rig.slack.script(method, reply);
        send_hurried(&rig, bare()).await;
        assert_eq!(settled(&rig), [retried], "{case}");
        assert!(posted(&rig).is_empty(), "{case}");
        assert!(rig.slack.calls(COMPLETE).is_empty(), "{case}");
    }
}

#[tokio::test]
async fn slack_refusing_the_upload_still_delivers_the_text_and_says_a_file_is_missing() {
    for method in [SLOT, COMPLETE] {
        let rig = rig().await;
        rig.slack.script(method, missing_scope());
        to_channel(&rig, 1, shot("**Here** it is"));
        rig.deliverer.tick().await.unwrap();
        assert_eq!(
            posted(&rig),
            [format!("**Here** it is\n\n{NOTE}")],
            "{method}"
        );
        assert!(settled(&rig)[0].starts_with("confirmed:C1:"), "{method}");
    }
}

#[tokio::test]
async fn slack_refusing_files_on_their_own_says_so_once() {
    let rig = rig().await;
    rig.slack.script(SLOT, missing_scope());
    rig.slack.script(SLOT, missing_scope());
    to_channel(&rig, 1, json!({"text": "both pages"}));
    to_channel(&rig, 2, bare());
    to_channel(&rig, 3, bare());
    rig.deliverer.tick().await.unwrap();
    assert_eq!(posted(&rig), ["both pages".to_owned(), NOTE.to_owned()]);
    let outcomes = settled(&rig);
    assert!(
        outcomes.iter().all(|o| o.starts_with("confirmed:C1:")),
        "{outcomes:?}"
    );
    assert_eq!(
        outcomes[1], outcomes[2],
        "the second file points at the line"
    );
}

#[tokio::test]
async fn an_unclear_completion_posts_nothing_more() {
    let rig = rig().await;
    rig.slack.script(
        COMPLETE,
        Scripted::Json(json!({"ok": false, "error": "internal_error"})),
    );
    to_channel(&rig, 1, shot("maybe"));
    rig.deliverer.tick().await.unwrap();
    assert_eq!(settled(&rig), ["held"]);
    assert!(posted(&rig).is_empty());
}

#[tokio::test]
async fn a_slack_file_comment_is_written_in_slacks_own_markup() {
    let rig = rig().await;
    to_channel(
        &rig,
        1,
        shot("## Title\n**bold** [docs](https://example.com) <!here>"),
    );
    rig.deliverer.tick().await.unwrap();
    let done = &rig.slack.calls(COMPLETE)[0].body;
    assert_eq!(
        done["initial_comment"],
        "*Title*\n*bold* <https://example.com|docs> &lt;!here>"
    );
}

/// One delivery of `body` into the group, by a sender that gives an upload carrying the text `BUDGET`.
async fn telegram_delivers(tg: &FakeTelegram, body: &Value) -> Arc<MemoryOutbox> {
    let ingress = Arc::new(Ingress::new(
        TestCatalog::new(vec![group_and_dm_profile(true)]),
        host_with_groups(json!({})),
        UxStore::new(),
        MemoryPrivate::new(),
    ));
    let gateway = TelegramGateway::new(
        ingress.clone(),
        MemoryBroker::new(),
        MemoryLedger::new(),
        MemorySecrets::new(&[(
            "personal",
            BOT_TOKEN_NAME,
            crate::support::telegram::BOT_TOKEN.as_bytes(),
        )]),
        TelegramApi::new(Some(&tg.base)),
    );
    gateway.plan().await.unwrap();
    let outbox = MemoryOutbox::new();
    let sender = gateway.sender().with_upload_budget(BUDGET);
    let deliverer = Deliverer::new(outbox.clone(), ingress, Arc::new(sender));
    let mut item = outgoing(
        "personal",
        1,
        "tg-groups",
        &format!("telegram:{USER_ID}"),
        Conversation {
            kind: ConversationKind::Channel,
            id: format!("{}/{GROUP_ID}", crate::support::telegram::BOT_ID),
            thread: None,
        },
        &body.to_string(),
    );
    item.transport = PushTransportId::TELEGRAM;
    outbox.push(item);
    deliverer.tick().await.unwrap();
    outbox
}

fn said(tg: &FakeTelegram) -> Vec<String> {
    tg.bodies("sendMessage")
        .iter()
        .map(|body| body["text"].as_str().unwrap().to_owned())
        .collect()
}

fn refusal(code: u16) -> Value {
    json!({"ok": false, "error_code": code, "description": "no"})
}

#[tokio::test]
async fn telegram_refusing_the_captioned_picture_still_delivers_the_text() {
    for code in [
        StatusCode::BAD_REQUEST,
        StatusCode::FORBIDDEN,
        StatusCode::PAYLOAD_TOO_LARGE,
    ] {
        let tg = FakeTelegram::start().await;
        tg.fail_next("sendPhoto", code, refusal(code.as_u16()));
        if code == StatusCode::BAD_REQUEST {
            tg.fail_next("sendDocument", code, refusal(code.as_u16()));
        }
        let outbox = telegram_delivers(&tg, &shot("here it is")).await;
        assert!(outbox.settled()[0].1.starts_with("confirmed:"), "{code}");
        assert_eq!(tg.calls("sendPhoto").len(), 1, "{code}");
        assert_eq!(said(&tg), [format!("here it is\n\n{NOTE}")], "{code}");
    }
}

#[tokio::test]
async fn telegram_leaving_a_captioned_upload_unclear_still_delivers_the_text() {
    for case in ["413 page", "500", "connection lost", "timed out"] {
        let tg = FakeTelegram::start().await;
        match case {
            "413 page" => tg.garble_next(
                "sendPhoto",
                StatusCode::PAYLOAD_TOO_LARGE,
                "<html>too large</html>",
            ),
            "500" => tg.fail_next("sendPhoto", StatusCode::INTERNAL_SERVER_ERROR, refusal(500)),
            "connection lost" => tg.drop_next("sendPhoto"),
            _ => tg.stall_next("sendPhoto", STALL),
        }
        let outbox = telegram_delivers(&tg, &shot("here it is")).await;
        assert!(
            outbox.settled()[0].1.starts_with("confirmed:"),
            "{case}: {:?}",
            outbox.settled()
        );
        assert_eq!(said(&tg), [format!("here it is\n\n{UNSURE}")], "{case}");
    }
}

#[tokio::test]
async fn telegram_rate_limiting_the_picture_leaves_the_reply_to_be_sent_again() {
    let tg = FakeTelegram::start().await;
    tg.fail_next(
        "sendPhoto",
        StatusCode::TOO_MANY_REQUESTS,
        json!({"ok": false, "error_code": 429, "parameters": {"retry_after": 7}}),
    );
    let outbox = telegram_delivers(&tg, &shot("here it is")).await;
    assert_eq!(outbox.settled()[0].1, "notsent:RateLimited:7");
    assert!(said(&tg).is_empty());
}

#[tokio::test]
async fn an_unclear_upload_of_a_picture_on_its_own_is_not_repeated() {
    let tg = FakeTelegram::start().await;
    tg.drop_next("sendPhoto");
    let outbox = telegram_delivers(&tg, &bare()).await;
    assert_eq!(outbox.settled()[0].1, "held");
    assert!(said(&tg).is_empty());
}
