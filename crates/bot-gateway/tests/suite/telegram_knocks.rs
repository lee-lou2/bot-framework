//! In a Telegram group only messages that call the bot are knocks; ordinary chatter is never noted.
use crate::support::telegram::{
    BOT_TOKEN, FakeTelegram, group_and_dm_profile, group_message, host_with_groups,
};
use bot_core::{
    access::{AccessStore, Change, Feature, Knock, Rows},
    id::{PrincipalId, ProfileId},
    port::{Error, Reply},
};
use bot_gateway::{
    ingress::Ingress,
    telegram::{TelegramGateway, api::TelegramApi},
    testing::{
        MemoryPrivate, MemorySecrets, MemoryStore, TestCatalog,
        ports::{MemoryBroker, MemoryLedger},
    },
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

const STRANGER: u64 = 77_000_009;

#[derive(Default)]
struct Knocks(Mutex<Vec<(String, Option<String>)>>);

impl AccessStore for Knocks {
    fn access_versions(&self) -> Reply<'_, BTreeMap<ProfileId, u64>> {
        Box::pin(std::future::ready(Err(Error::Unavailable)))
    }

    fn access_rows<'a>(&'a self, _: &'a ProfileId) -> Reply<'a, Rows> {
        Box::pin(std::future::ready(Err(Error::Unavailable)))
    }

    fn change_access(&self, _: Change) -> Reply<'_, ()> {
        Box::pin(std::future::ready(Err(Error::Unavailable)))
    }

    fn record_knock(
        &self,
        _: ProfileId,
        principal: PrincipalId,
        name: Option<String>,
    ) -> Reply<'_, ()> {
        self.0.lock().unwrap().push((principal.0, name));
        Box::pin(std::future::ready(Ok(())))
    }

    fn recent_knocks<'a>(&'a self, _: &'a ProfileId) -> Reply<'a, Vec<Knock>> {
        Box::pin(std::future::ready(Err(Error::Unavailable)))
    }
}

#[tokio::test]
async fn only_messages_that_call_the_bot_are_knocks() {
    let tg = FakeTelegram::start().await;
    let mut snapshot = (*group_and_dm_profile(true)).clone();
    snapshot.features.insert(
        "notes".into(),
        Feature {
            title: "Notes".into(),
            read: ["notes.read".to_owned()].into(),
            write: Default::default(),
        },
    );
    let knocks = Arc::new(Knocks::default());
    let ingress = Ingress::new(
        TestCatalog::new(vec![Arc::new(snapshot)]),
        host_with_groups(json!({})),
        MemoryStore::new(),
        MemoryPrivate::new(),
    )
    .with_access(knocks.clone());
    let gateway = TelegramGateway::new(
        Arc::new(ingress),
        MemoryBroker::new(),
        MemoryLedger::new(),
        MemorySecrets::new(&[("personal", "telegram-bot-token", BOT_TOKEN.as_bytes())]),
        TelegramApi::new(Some(&tg.base)),
    );
    let install = gateway.plan().await.unwrap().remove(0);
    let stop = CancellationToken::new();
    let mut chatter = group_message(1, STRANGER, "what a day");
    chatter["from"]["first_name"] = json!("Sam");
    let mut call = group_message(2, STRANGER, "@ops_bot let me in");
    call["from"]["first_name"] = json!("Sam");
    call["entities"] = json!([{"type": "mention", "offset": 0, "length": 8}]);
    for (id, message) in [chatter, call].into_iter().enumerate() {
        let update = json!({"update_id": id + 1, "message": message});
        assert!(gateway.on_update(&install, &update, &stop).await);
    }
    assert_eq!(
        *knocks.0.lock().unwrap(),
        vec![(format!("telegram:{STRANGER}"), Some("Sam".to_owned()))]
    );
}
