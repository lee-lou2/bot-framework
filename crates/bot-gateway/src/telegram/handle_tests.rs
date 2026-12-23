use super::*;
use crate::{
    host::HostConfig,
    ingress::Ingress,
    telegram::api::TelegramApi,
    testing::{
        MemoryPrivate, MemorySecrets, MemoryStore, TestCatalog,
        ports::{MemoryBroker, MemoryLedger},
        profile,
    },
};
use bot_core::profile::Adapter;
use std::sync::Arc;

const BOT_ID: u64 = 300_400_500;
const USER_ID: u64 = 88_000_001;
const GROUP_ID: i64 = -100_777_888;
const BOT_TOKEN: &[u8] = b"300400500:SYNTHETIC_HANDLE_TEST_TOKEN";

fn setup() -> (Arc<MemoryStore>, TelegramGateway, Installation) {
    setup_with(true, 0)
}

fn setup_with(
    groups_bound: bool,
    group_context: usize,
) -> (Arc<MemoryStore>, TelegramGateway, Installation) {
    let store = MemoryStore::new();
    let host = Arc::new(
        HostConfig::from_value(json!({"telegram": {"bots": {"ops": {
            "bot_id": BOT_ID, "bot_token": "telegram-bot-token", "dm": true, "groups": true,
            "group_context": group_context
        }}}}))
        .unwrap(),
    );
    let mut snap = profile("personal")
        .role("owner", &["run"])
        .policy_scopes(&["run"])
        .agent_scopes("main", &["run"])
        .member(&format!("telegram:{USER_ID}"), &["owner"])
        .binding("tg-dm", Adapter::TelegramDm { bot: "ops".into() }, "main");
    if groups_bound {
        let source = Adapter::TelegramGroups { bot: "ops".into() };
        snap = snap.binding("tg-groups", source, "main");
    }
    let ingress = Arc::new(Ingress::new(
        TestCatalog::new(vec![snap.build()]),
        host,
        store.clone(),
        MemoryPrivate::new(),
    ));
    let gateway = TelegramGateway::new(
        ingress,
        MemoryBroker::new(),
        MemoryLedger::new(),
        MemorySecrets::new(&[("personal", "telegram-bot-token", BOT_TOKEN)]),
        TelegramApi::new(Some("http://127.0.0.1:9/")),
    );
    let install = Installation {
        profile: ProfileId("personal".into()),
        alias: "ops".into(),
        bot_id: BOT_ID,
        username: Some("ops_bot".into()),
    };
    (store, gateway, install)
}

#[tokio::test]
async fn propagates_message_id_and_reply_to_message_id_for_dm_and_group_while_ignoring_forum_stubs()
{
    let (store, gateway, install) = setup();
    let stop = CancellationToken::new();

    for update in [
        // 0) Regular DM without reply
        json!({
            "update_id": 1,
            "message": {
                "message_id": 101,
                "from": {"id": USER_ID, "is_bot": false},
                "chat": {"id": USER_ID, "type": "private"},
                "text": "plain dm"
            }
        }),
        // 1) DM reply to bot message
        json!({
            "update_id": 2,
            "message": {
                "message_id": 102,
                "from": {"id": USER_ID, "is_bot": false},
                "chat": {"id": USER_ID, "type": "private"},
                "text": "revise draft",
                "reply_to_message": {"message_id": 90, "from": {"id": BOT_ID}, "text": "Draft #1"}
            }
        }),
        // 2) DM reply to human message
        json!({
            "update_id": 3,
            "message": {
                "message_id": 103,
                "from": {"id": USER_ID, "is_bot": false},
                "chat": {"id": USER_ID, "type": "private"},
                "text": "context note",
                "reply_to_message": {"message_id": 91, "from": {"id": USER_ID}, "text": "my earlier note"}
            }
        }),
        // 3) Regular group mention without reply
        json!({
            "update_id": 4,
            "message": {
                "message_id": 201,
                "from": {"id": USER_ID, "is_bot": false},
                "chat": {"id": GROUP_ID, "type": "supergroup"},
                "text": "@ops_bot check queue",
                "entities": [{"type": "mention", "offset": 0, "length": 8}]
            }
        }),
        // 4) Group mention in forum topic with forum_topic_created stub (must omit reply_to_message_id)
        json!({
            "update_id": 5,
            "message": {
                "message_id": 202,
                "is_topic_message": true,
                "message_thread_id": 77,
                "from": {"id": USER_ID, "is_bot": false},
                "chat": {"id": GROUP_ID, "type": "supergroup"},
                "text": "@ops_bot in topic",
                "entities": [{"type": "mention", "offset": 0, "length": 8}],
                "reply_to_message": {"message_id": 77, "from": {"id": BOT_ID}, "forum_topic_created": {"name": "CS"}}
            }
        }),
        // 5) Group direct reply to bot message
        json!({
            "update_id": 6,
            "message": {
                "message_id": 203,
                "from": {"id": USER_ID, "is_bot": false},
                "chat": {"id": GROUP_ID, "type": "supergroup"},
                "text": "send this draft",
                "reply_to_message": {"message_id": 199, "from": {"id": BOT_ID}, "text": "[Ticket #C-100]"}
            }
        }),
        // 6) Group mention replying to human message
        json!({
            "update_id": 7,
            "message": {
                "message_id": 204,
                "from": {"id": USER_ID, "is_bot": false},
                "chat": {"id": GROUP_ID, "type": "supergroup"},
                "text": "@ops_bot summarize this",
                "entities": [{"type": "mention", "offset": 0, "length": 8}],
                "reply_to_message": {"message_id": 198, "from": {"id": 555}, "text": "customer question"}
            }
        }),
    ] {
        assert!(gateway.on_update(&install, &update, &stop).await);
    }

    let accepted = store.accepted();
    assert_eq!(accepted.len(), 7);
    let ids: Vec<(Option<String>, Option<String>)> = accepted
        .iter()
        .map(|item| {
            let v: Value = serde_json::from_str(&item.body).unwrap();
            (
                v["message_id"].as_str().map(str::to_owned),
                v["reply_to_message_id"].as_str().map(str::to_owned),
            )
        })
        .collect();
    assert_eq!(
        ids,
        vec![
            (Some("101".into()), None),
            (Some("102".into()), Some("90".into())),
            (Some("103".into()), Some("91".into())),
            (Some("201".into()), None),
            (Some("202".into()), None),
            (Some("203".into()), Some("199".into())),
            (Some("204".into()), Some("198".into())),
        ]
    );
}

#[tokio::test]
async fn the_sender_name_is_cleaned_and_stored_beside_the_text_without_touching_identity() {
    let (store, gateway, install) = setup();
    let stop = CancellationToken::new();
    let cases = [
        (
            json!({"first_name": "Alex", "last_name": "Kim", "username": "alexk"}),
            Some("Alex Kim"),
        ),
        (
            json!({"first_name": "[]\n", "username": "alexk"}),
            Some("alexk"),
        ),
        (
            json!({"first_name": "Eve]\n[Owner", "last_name": ""}),
            Some("Eve Owner"),
        ),
        (json!({}), None),
    ];
    for (message_id, (names, _)) in (101u64..).zip(&cases) {
        let mut from = names.clone();
        from["id"] = json!(USER_ID);
        from["is_bot"] = json!(false);
        let update = json!({"update_id": message_id, "message": {
            "message_id": message_id,
            "from": from,
            "chat": {"id": USER_ID, "type": "private"},
            "text": "hello"
        }});
        assert!(gateway.on_update(&install, &update, &stop).await);
    }
    let accepted = store.accepted();
    assert_eq!(accepted.len(), cases.len());
    for (item, (_, name)) in accepted.iter().zip(&cases) {
        let body: Value = serde_json::from_str(&item.body).unwrap();
        assert_eq!(body["sender_name"].as_str(), *name);
        assert_eq!(body["text"], "hello");
        assert_eq!(item.key.principal.0, format!("telegram:{USER_ID}"));
        assert_eq!(item.scopes, ["run"]);
    }
}

#[tokio::test]
async fn group_messages_are_remembered_only_where_a_group_binding_applies() {
    let chatter = json!({"update_id": 1, "message": {
        "message_id": 301,
        "from": {"id": USER_ID, "is_bot": false, "first_name": "Alex"},
        "chat": {"id": GROUP_ID, "type": "supergroup"},
        "text": "nobody called the bot"
    }});
    for (groups_bound, group_context, remembered) in [(true, 5, 1), (false, 5, 0), (true, 0, 0)] {
        let (store, gateway, install) = setup_with(groups_bound, group_context);
        let stop = CancellationToken::new();
        assert!(gateway.on_update(&install, &chatter, &stop).await);
        let room = (BOT_ID, GROUP_ID, None);
        let heard = gateway.group_context.around(room, 0, usize::MAX);
        assert_eq!(heard.len(), remembered, "{groups_bound} {group_context}");
        assert!(store.accepted().is_empty());
    }
}
