//! Non-members who address the bot are noted as knocks, only for profiles with features, and never for thread talk.
use crate::support::{
    default_secrets,
    events::{ALL, channel_profile, thread},
    host, personal, settle,
};
use bot_core::{
    access::{AccessStore, Change, Knock, Rows},
    id::{PrincipalId, ProfileId},
    port::{Error, Reply},
    profile::Adapter,
    slack::BotThreads,
};
use bot_gateway::{
    host::HostConfig,
    ingress::Ingress,
    slack::{SlackGateway, api::SlackApi},
    testing::{
        ports::{MemoryBroker, MemoryLedger, MemoryThreads},
        slack::{FakeSlack, dm_frame, mention_frame, post_frame},
        *,
    },
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Knocks(Mutex<Vec<(String, String, Option<String>)>>);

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
        profile: ProfileId,
        principal: PrincipalId,
        name: Option<String>,
    ) -> Reply<'_, ()> {
        self.0.lock().unwrap().push((profile.0, principal.0, name));
        Box::pin(std::future::ready(Ok(())))
    }

    fn recent_knocks<'a>(&'a self, _: &'a ProfileId) -> Reply<'a, Vec<Knock>> {
        Box::pin(std::future::ready(Err(Error::Unavailable)))
    }
}

struct Rig {
    slack: FakeSlack,
    store: Arc<MemoryStore>,
    threads: Arc<MemoryThreads>,
    knocks: Arc<Knocks>,
    stop: CancellationToken,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

async fn rig(fixture: Fixture) -> Rig {
    rig_on(fixture, host("")).await
}

async fn rig_on(fixture: Fixture, config: HostConfig) -> Rig {
    let slack = FakeSlack::start().await;
    slack.set_user("U9", json!({"profile": {"display_name": "Nine"}}));
    let store = MemoryStore::new();
    let knocks = Arc::new(Knocks::default());
    let ingress = Ingress::new(
        TestCatalog::new([fixture.build()]),
        Arc::new(config),
        store.clone(),
        MemoryPrivate::new(),
    )
    .with_access(knocks.clone());
    let threads = MemoryThreads::new();
    let gateway = Arc::new(
        SlackGateway::new(
            Arc::new(ingress),
            MemoryBroker::new(),
            MemoryLedger::new(),
            default_secrets(),
            SlackApi::new(Some(&slack.base)),
        )
        .with_threads(threads.clone()),
    );
    let stop = CancellationToken::new();
    tokio::spawn(gateway.serve(stop.clone()));
    assert!(slack.connected().await);
    Rig {
        slack,
        store,
        threads,
        knocks,
        stop,
    }
}

fn managed() -> Fixture {
    personal().feature("notes", &["notes.read"])
}

impl Rig {
    async fn knocked(&self, count: usize) -> Vec<(String, String, Option<String>)> {
        for _ in 0..500 {
            if self.knocks.0.lock().unwrap().len() >= count {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        settle().await;
        self.knocks.0.lock().unwrap().clone()
    }
}

fn nine() -> (String, String, Option<String>) {
    (
        "personal".into(),
        "slack:home/U9".into(),
        Some("Nine".into()),
    )
}

#[tokio::test]
async fn a_stranger_who_messages_or_mentions_the_bot_is_noted_with_their_name() {
    let rig = rig(managed()).await;
    push_all_frames(
        &rig,
        vec![
            dm_frame("d1", "T1", "D1", "U9", "1700000000.000001", "let me in"),
            mention_frame("m1", "T1", "C1", "U9", "1700000000.000002", "<@UBOT> hello"),
        ],
    )
    .await;
    let noted = rig.knocked(2).await;
    assert_eq!(noted, vec![nine(), nine()]);
    assert!(rig.store.accepted().is_empty());
}

#[tokio::test]
async fn members_thread_talk_and_profiles_without_features_are_not_noted() {
    let root = "1700000000.000001";
    let managed_rig = rig(channel_profile(&ALL).feature("notes", &["notes.read"])).await;
    BotThreads::note(&*managed_rig.threads, thread(root))
        .await
        .unwrap();
    push_all_frames(
        &managed_rig,
        vec![
            post_frame(
                "p1",
                ("T1", "C1"),
                "U9",
                "1700000000.000002",
                Some(root),
                "lunch?",
            ),
            mention_frame("m1", "T1", "C1", "U1", "1700000000.000003", "<@UBOT> hi"),
        ],
    )
    .await;
    assert!(
        managed_rig
            .slack
            .until(|_| !managed_rig.store.accepted().is_empty())
            .await
    );
    assert_eq!(managed_rig.knocked(0).await, vec![]);

    let plain = rig(personal()).await;
    push_all_frames(
        &plain,
        vec![dm_frame(
            "d1",
            "T1",
            "D1",
            "U9",
            "1700000000.000001",
            "let me in",
        )],
    )
    .await;
    settle().await;
    assert_eq!(plain.knocked(0).await, vec![]);
    assert!(
        plain.slack.calls("users.info").is_empty(),
        "strangers still cost no Slack calls without features"
    );
}

#[tokio::test]
async fn a_strangers_mention_in_any_channel_is_noted_too() {
    let config = HostConfig::from_json(
        r#"{"slack": {"workspaces": {"home": {"team_id": "T1", "app_id": "A1", "dm": true, "all_channels": true,
            "bot_token": "bot-token", "app_token": "app-token", "channels": {"planning": "C1"}}}}}"#,
    )
    .unwrap();
    let everywhere = managed().binding(
        "all-ch",
        Adapter::SlackChannel {
            workspace: "home".into(),
            channel: None,
            events: bot_core::slack::default_channel_events(),
        },
        "main",
    );
    let rig = rig_on(everywhere, config).await;
    push_all_frames(
        &rig,
        vec![mention_frame(
            "m9",
            "T1",
            "C0123456789",
            "U9",
            "1700000000.000009",
            "<@UBOT> hello",
        )],
    )
    .await;
    assert_eq!(rig.knocked(1).await, vec![nine()]);
    assert!(rig.store.accepted().is_empty());
}

async fn push_all_frames(rig: &Rig, frames: Vec<serde_json::Value>) {
    for frame in frames {
        rig.slack.push(frame).await;
    }
}
