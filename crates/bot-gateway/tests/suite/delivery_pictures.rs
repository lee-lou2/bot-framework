//! A reply with a picture keeps its text when a chat service refuses the file.

use crate::delivery_support::{rig, settled, to_channel};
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
use std::sync::Arc;

const BOT_TOKEN_NAME: &str = "telegram-bot-token";
const NOTE: &str = "A file could not be attached to this reply.";

fn shot(text: &str) -> Value {
    json!({"text": text, "attachments": [{"name": "picture-1.png", "type": "image/png", "data": "iVBORw0K"}]})
}

#[tokio::test]
async fn slack_refusing_the_upload_still_delivers_the_text_and_says_a_file_is_missing() {
    for method in ["files.getUploadURLExternal", "files.completeUploadExternal"] {
        let rig = rig().await;
        rig.slack.script(
            method,
            Scripted::Json(json!({"ok": false, "error": "missing_scope"})),
        );
        to_channel(&rig, 1, shot("**Here** it is"));
        rig.deliverer.tick().await.unwrap();
        let posts = rig.slack.calls("chat.postMessage");
        assert_eq!(posts.len(), 1, "{method}");
        assert_eq!(
            posts[0].body["blocks"][0]["text"],
            format!("**Here** it is\n\n{NOTE}"),
            "{method}"
        );
        assert!(settled(&rig)[0].starts_with("confirmed:C1:"), "{method}");
    }
}

#[tokio::test]
async fn an_unclear_upload_failure_posts_nothing_more_and_a_bare_file_is_just_refused() {
    let rig = rig().await;
    rig.slack.script(
        "files.completeUploadExternal",
        Scripted::Json(json!({"ok": false, "error": "internal_error"})),
    );
    to_channel(&rig, 1, shot("maybe"));
    rig.deliverer.tick().await.unwrap();
    assert_eq!(settled(&rig), ["held"]);
    assert!(rig.slack.calls("chat.postMessage").is_empty());

    let rig = self::rig().await;
    rig.slack.script(
        "files.getUploadURLExternal",
        Scripted::Json(json!({"ok": false, "error": "missing_scope"})),
    );
    let mut bare = shot("x");
    bare.as_object_mut().unwrap().remove("text");
    to_channel(&rig, 1, bare);
    rig.deliverer.tick().await.unwrap();
    assert_eq!(settled(&rig), ["rejected"]);
    assert!(rig.slack.calls("chat.postMessage").is_empty());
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
    let done = &rig.slack.calls("files.completeUploadExternal")[0].body;
    assert_eq!(
        done["initial_comment"],
        "*Title*\n*bold* <https://example.com|docs> &lt;!here>"
    );
}

#[tokio::test]
async fn telegram_refusing_the_captioned_picture_still_delivers_the_text() {
    let tg = FakeTelegram::start().await;
    for method in ["sendPhoto", "sendDocument"] {
        tg.fail_next(
            method,
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "error_code": 400, "description": "no"}),
        );
    }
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
    let deliverer = Deliverer::new(outbox.clone(), ingress, Arc::new(gateway.sender()));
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
        &shot("here it is").to_string(),
    );
    item.transport = PushTransportId::TELEGRAM;
    outbox.push(item);
    deliverer.tick().await.unwrap();
    assert!(outbox.settled()[0].1.starts_with("confirmed:"));
    assert_eq!(tg.calls("sendPhoto").len(), 1);
    assert_eq!(tg.calls("sendDocument").len(), 1);
    let messages = tg.bodies("sendMessage");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["text"], format!("here it is\n\n{NOTE}"));
}
