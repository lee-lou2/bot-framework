//! Cross-crate contract: names, times, and surrounding messages written by the Telegram gateway survive PostgreSQL and reach the prompt.

use crate::process_support::Schema;
use bot_core::{
    command::{Finish, JsonPayload, RunOutcome},
    id::{ProfileId, Revision},
    port::RunStore,
    profile::{ActiveRevisions, Adapter, ProfileBundles, Snapshot},
};
use bot_gateway::{
    host::HostConfig,
    ingress::Ingress,
    telegram::{Installation, TelegramGateway, api::TelegramApi},
    testing::{
        MemoryPrivate, MemorySecrets, TestCatalog,
        ports::{MemoryBroker, MemoryLedger},
        profile,
    },
};
use bot_runtime::context::{Assembled, ContextInput, assemble};
use bot_store::{Config, Store};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

const BOT_ID: u64 = 200_300_400;
const MEMBER: u64 = 77_000_001;
const STRANGER: u64 = 77_000_002;
const GROUP: i64 = -100_555_666;

async fn store(schema: &Schema) -> Arc<Store> {
    let connected = Store::connect(&schema.url(), Config::default()).await;
    let store = Arc::new(connected.unwrap());
    store.migrate().await.unwrap();
    let profiles = BTreeMap::from([(ProfileId("personal".into()), Revision("r1".into()))]);
    let bundles = ProfileBundles::pinned_revisions(&*store, &profiles)
        .await
        .unwrap();
    store
        .replace_live(
            None,
            Revision("set-1".into()),
            profiles,
            vec![],
            BTreeMap::new(),
            bundles,
        )
        .await
        .unwrap();
    store
}

fn message(message_id: u64, user: u64, name: &str, sent: SystemTime, text: &str) -> Value {
    json!({"update_id": message_id, "message": {
        "message_id": message_id,
        "date": sent.duration_since(UNIX_EPOCH).unwrap().as_secs(),
        "from": {"id": user, "is_bot": false, "first_name": name},
        "chat": {"id": GROUP, "type": "supergroup"},
        "text": text
    }})
}

/// Claims the next run, assembles its prompt as the worker would, and answers it.
async fn answer(store: &Store, snapshot: &Snapshot, reply: &str) -> Assembled {
    let run = store.claim().await.unwrap().unwrap();
    let history = store.history(run.attempt.clone(), 20).await.unwrap();
    let assembled = assemble(&ContextInput {
        snapshot,
        run: &run,
        history: &history,
        history_cut: false,
        memory: &[],
        preferences: &[],
        now: SystemTime::now(),
    })
    .unwrap();
    let body = JsonPayload(json!({"text": reply}).to_string());
    let done = Finish {
        result: body.clone(),
        answers: vec![body],
    };
    store
        .finish_with(run.attempt, done, RunOutcome::default())
        .await
        .unwrap();
    assembled
}

#[tokio::test]
async fn a_group_discussion_reaches_the_prompt_with_names_and_times() {
    let Some(schema) = Schema::create() else {
        return;
    };
    let store = store(&schema).await;
    let snapshot = profile("personal")
        .revision("r1")
        .binding(
            "tg-groups",
            Adapter::TelegramGroups { bot: "ops".into() },
            "main",
        )
        .role("owner", &["run"])
        .member(&format!("telegram:{MEMBER}"), &["owner"])
        .policy_scopes(&["run"])
        .agent_scopes("main", &["run"])
        .build();
    let host = json!({"telegram": {"bots": {"ops": {
        "bot_id": BOT_ID, "bot_token": "telegram-bot-token", "groups": true, "group_context": 20
    }}}});
    let gateway = TelegramGateway::new(
        Arc::new(Ingress::new(
            TestCatalog::new([snapshot.clone()]),
            Arc::new(HostConfig::from_value(host).unwrap()),
            store.clone(),
            MemoryPrivate::new(),
        )),
        MemoryBroker::new(),
        MemoryLedger::new(),
        MemorySecrets::new(&[]),
        TelegramApi::new(Some("http://127.0.0.1:9/")),
    );
    let install = Installation {
        profile: ProfileId("personal".into()),
        alias: "ops".into(),
        bot_id: BOT_ID,
        username: Some("ops_bot".into()),
    };
    let stop = CancellationToken::new();
    let now = SystemTime::now();
    let earlier = now - Duration::from_secs(600);
    for update in [
        message(1, STRANGER, "Sam", earlier, "the new layout looks heavy"),
        message(2, MEMBER, "Alex", now, "@ops_bot what do you think?"),
    ] {
        assert!(gateway.on_update(&install, &update, &stop).await);
    }
    let first = answer(&store, &snapshot, "It does look heavy.").await;
    assert!(
        first
            .system
            .contains("- requester_name: \"Alex\" (self-chosen, unverified)"),
        "{}",
        first.system
    );
    let [around, question] = &first.conversation[..] else {
        panic!("{:?}", first.conversation);
    };
    assert_eq!(question.text, "what do you think?");
    assert!(
        around.text.contains("\n- [Sam · ")
            && around.text.contains("] \"the new layout looks heavy\"\n"),
        "{}",
        around.text
    );

    let follow_up = message(3, MEMBER, "Alex", now, "@ops_bot and the colors?");
    assert!(gateway.on_update(&install, &follow_up, &stop).await);
    let second = answer(&store, &snapshot, "Fine.").await;
    let texts: Vec<&str> = second
        .conversation
        .iter()
        .map(|m| m.text.as_str())
        .collect();
    assert!(
        texts[0].starts_with("[Alex · ") && texts[0].ends_with("] what do you think?"),
        "{texts:?}"
    );
    assert_eq!(texts[1], "It does look heavy.");
    assert_eq!(*texts.last().unwrap(), "and the colors?");
}
