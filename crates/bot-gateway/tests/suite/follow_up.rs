//! Requests sent in pieces: when a follow-up takes over the previous request and when it stays a request of its own.
use crate::support::{
    settle,
    telegram::{BOT_TOKEN, FakeTelegram, dm_message, group_and_dm_profile, host_with_groups},
    ux::{FakeAdmin, UxRig, UxStore, joining_rig, thread_mention_frame},
};
use bot_core::{
    id::{BindingId, ProfileId},
    port::Error,
    profile::Adapter,
    slack::{BotThread, SlackEvent},
    state::RunState,
};
use bot_gateway::{
    ingress::Ingress,
    telegram::{Installation, TelegramGateway, api::TelegramApi},
    testing::{
        MemoryPrivate, MemorySecrets, TestCatalog,
        ports::{MemoryBroker, MemoryLedger, MemoryThreads},
        profile,
        slack::{FakeSlack, mention_frame, post_frame},
    },
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

struct Rig {
    tg: FakeTelegram,
    store: Arc<UxStore>,
    admin: Arc<FakeAdmin>,
    gateway: Arc<TelegramGateway>,
    install: Installation,
    stop: CancellationToken,
}

impl Rig {
    async fn start() -> Self {
        let tg = FakeTelegram::start().await;
        let store = UxStore::new();
        let admin = FakeAdmin::over(&store);
        let ingress = Ingress::new(
            TestCatalog::new(vec![group_and_dm_profile(true)]),
            host_with_groups(json!({})),
            store.clone(),
            MemoryPrivate::new(),
        )
        .with_follow_ups(admin.clone());
        let gateway = Arc::new(
            TelegramGateway::new(
                Arc::new(ingress),
                MemoryBroker::new(),
                MemoryLedger::new(),
                MemorySecrets::new(&[("personal", "telegram-bot-token", BOT_TOKEN.as_bytes())]),
                TelegramApi::new(Some(&tg.base)),
            )
            .with_ux(store.clone(), admin.clone())
            .with_poll_timing(0, Duration::from_millis(5)),
        );
        let install = gateway.plan().await.unwrap().remove(0);
        Self {
            tg,
            store,
            admin,
            gateway,
            install,
            stop: CancellationToken::new(),
        }
    }

    /// Delivers one message and says whether it settled.
    async fn say(&self, message: Value) -> bool {
        let update = json!({"update_id": 1, "message": message});
        self.gateway
            .on_update(&self.install, &update, &self.stop)
            .await
    }

    fn texts(&self) -> Vec<String> {
        let accepted = self.store.inner.accepted();
        accepted
            .iter()
            .map(|item| serde_json::from_str::<Value>(&item.body).unwrap())
            .map(|body| body["text"].as_str().unwrap().to_owned())
            .collect()
    }
}

#[tokio::test]
async fn pieces_sent_right_after_each_other_become_one_request() {
    let rig = Rig::start().await;
    for (id, text) in [(10, "the price"), (11, "of plan B"), (12, "with tax?")] {
        assert!(rig.say(dm_message(id, text)).await);
    }
    assert_eq!(
        rig.texts(),
        [
            "the price",
            "the price\nof plan B",
            "the price\nof plan B\nwith tax?"
        ]
    );
    let runs: Vec<_> = rig.store.inner.accepted();
    let cancels = rig.admin.cancels();
    let ended: Vec<_> = cancels.iter().map(|(_, run, _, _)| run.clone()).collect();
    assert_eq!(ended, [runs[0].run.clone(), runs[1].run.clone()]);
    assert_eq!(cancels[0].3, "joined_by_follow_up");
    // A redelivery neither joins nor ends anything.
    assert!(rig.say(dm_message(11, "of plan B")).await);
    assert_eq!(rig.admin.cancels().len(), 2);
    assert!(rig.tg.calls("sendMessage").is_empty());
}

#[tokio::test]
async fn a_request_that_was_answered_or_already_did_something_is_left_alone() {
    for spoil in ["answered", "failed", "acting", "waiting", "cancel fails"] {
        let rig = Rig::start().await;
        assert!(rig.say(dm_message(10, "first")).await);
        let run = rig.store.inner.accepted()[0].run.clone();
        match spoil {
            "answered" => rig.store.set_progress(&run, RunState::Succeeded),
            "failed" => rig.store.set_progress(&run, RunState::Dead),
            "acting" => rig.store.set_acted(&run),
            "waiting" => rig.store.set_waiting_approval(&run, true),
            _ => rig.admin.fail_next(Error::Unavailable),
        }
        assert!(rig.say(dm_message(11, "second")).await);
        assert_eq!(rig.texts(), ["first", "second"], "{spoil}");
        assert!(rig.admin.cancels().is_empty(), "{spoil}");
    }
}

/// U1 in the planning channel, where the bot already took part in thread 50.0.
async fn thread_rig() -> UxRig {
    let threads = MemoryThreads::new();
    threads.seed(&BotThread {
        profile: ProfileId("personal".into()),
        binding: BindingId("team".into()),
        team: "T1".into(),
        bot: "UBOT".into(),
        channel: "C1".into(),
        root_ts: "50.0".into(),
    });
    let planning = Adapter::SlackChannel {
        workspace: "home".into(),
        channel: Some("planning".into()),
        events: [SlackEvent::Mention, SlackEvent::ThreadReply].into(),
    };
    let profile = profile("personal")
        .binding("team", planning, "main")
        .member("slack:home/U1", &["owner"])
        .role("owner", &["run"])
        .policy_scopes(&["run"]);
    joining_rig(profile, threads).await
}

fn marks(slack: &FakeSlack, method: &str, ts: &str) -> Vec<Value> {
    let calls = slack.calls(method).into_iter();
    let calls = calls.filter(|c| c.body["timestamp"] == ts);
    calls.map(|c| c.body["name"].clone()).collect()
}

#[tokio::test]
async fn an_unmentioned_reply_shows_nothing_but_a_stop_word_still_reaches_it() {
    let rig = thread_rig().await;
    for (id, ts, text) in [("E1", "50.1", "and for plan B?"), ("E2", "50.2", "stop")] {
        let frame = post_frame(id, ("T1", "C1"), "U1", ts, Some("50.0"), text);
        rig.slack.push(frame).await;
        assert!(rig.slack.until(|s| s.acks().contains(&id.into())).await);
        if id == "E1" {
            settle().await;
            assert!(marks(&rig.slack, "reactions.add", ts).is_empty());
            assert!(rig.slack.calls("chat.startStream").is_empty());
        }
    }
    let accepted = rig.store.inner.accepted();
    assert_eq!(accepted.len(), 1, "a stop word is not a request");
    assert_eq!(rig.admin.cancels()[0].1, accepted[0].run);
    rig.store
        .set_progress(&accepted[0].run, RunState::Cancelled);
    let told = |s: &FakeSlack| !s.calls("chat.postMessage").is_empty();
    assert!(rig.slack.until(told).await);
}

#[tokio::test]
async fn an_unmentioned_stop_word_ends_nothing_outside_its_thread() {
    let rig = thread_rig().await;
    let call = mention_frame("E1", "T1", "C1", "U1", "70.1", "<@UBOT> compare the plans");
    let aside = post_frame("E2", ("T1", "C1"), "U1", "50.2", Some("50.0"), "stop");
    for (id, frame) in [("E1", call), ("E2", aside)] {
        rig.slack.push(frame).await;
        assert!(rig.slack.until(|s| s.acks().contains(&id.into())).await);
    }
    assert!(rig.admin.cancels().is_empty());
    assert_eq!(rig.store.inner.accepted().len(), 2, "said to somebody else");
}

#[tokio::test]
async fn a_stop_says_what_was_already_done_and_when_it_came_too_late() {
    let rig = thread_rig().await;
    let call = mention_frame("E1", "T1", "C1", "U1", "70.1", "<@UBOT> remind me at nine");
    rig.slack.push(call).await;
    assert!(rig.slack.until(|s| s.acks().contains(&"E1".into())).await);
    let run = rig.store.inner.accepted()[0].run.clone();
    rig.admin.did(&run, "schedule.create");
    let stop = mention_frame("E2", "T1", "C1", "U1", "71.1", "<@UBOT> stop");
    rig.slack.push(stop).await;
    let said = |s: &FakeSlack| -> Vec<String> {
        let posts = s.calls("chat.postMessage").into_iter();
        let posts = posts.filter(|post| post.body["thread_ts"] == "71.1");
        posts
            .map(|post| post.body["text"].as_str().unwrap().to_owned())
            .collect()
    };
    assert!(rig.slack.until(|s| !said(s).is_empty()).await);
    assert_eq!(
        said(&rig.slack),
        [
            "🛑 Stopped. Anything already done stays done.\n• remind me at nine\nAlready done and not undone: schedule.create. Ask if that should be undone, too."
        ]
    );
}

#[tokio::test]
async fn a_failed_unmentioned_reply_gets_a_mark_and_no_words() {
    let rig = thread_rig().await;
    let reply = post_frame("E1", ("T1", "C1"), "U1", "50.1", Some("50.0"), "and B?");
    rig.slack.push(reply).await;
    assert!(rig.slack.until(|s| s.acks().contains(&"E1".into())).await);
    let run = rig.store.inner.accepted()[0].run.clone();
    rig.store.set_progress(&run, RunState::Dead);
    let marked = |s: &FakeSlack| marks(s, "reactions.add", "50.1") == ["x"];
    assert!(rig.slack.until(marked).await);
    settle().await;
    assert!(rig.slack.calls("chat.postMessage").is_empty());
}

#[tokio::test]
async fn an_unmentioned_reply_completes_a_call_and_the_first_half_ends_without_a_word() {
    let rig = thread_rig().await;
    let half = thread_mention_frame("E1", "C1", "U1", "50.1", "50.0", "<@UBOT> refund rules");
    let rest = post_frame("E2", ("T1", "C1"), "U1", "50.2", Some("50.0"), "for plan B");
    for (id, frame) in [("E1", half), ("E2", rest)] {
        rig.slack.push(frame).await;
        assert!(rig.slack.until(|s| s.acks().contains(&id.into())).await);
    }
    let accepted = rig.store.inner.accepted();
    assert_eq!(accepted.len(), 2);
    let body: Value = serde_json::from_str(&accepted[1].body).unwrap();
    assert_eq!(body["text"], "refund rules\nfor plan B");
    assert!(!accepted[1].quiet, "somebody called the bot");
    let shows = |s: &FakeSlack| marks(s, "reactions.add", "50.2") == ["eyes"];
    assert!(rig.slack.until(shows).await, "progress moves along");

    rig.store
        .set_progress(&accepted[0].run, RunState::Cancelled);
    let cleared = |s: &FakeSlack| marks(s, "reactions.remove", "50.1") == ["eyes"];
    assert!(rig.slack.until(cleared).await);
    settle().await;
    assert!(rig.slack.calls("chat.postMessage").is_empty(), "no card");
    assert_eq!(marks(&rig.slack, "reactions.add", "50.1"), ["eyes"]);
}

#[tokio::test]
async fn a_thread_counts_as_the_bots_while_it_prepares_its_first_answer_there() {
    let rig = thread_rig().await;
    let call = mention_frame("E1", "T1", "C1", "U1", "70.1", "<@UBOT> change my booking");
    let rest = post_frame(
        "E2",
        ("T1", "C1"),
        "U1",
        "70.2",
        Some("70.1"),
        "how often can I?",
    );
    let chatter = post_frame("E3", ("T1", "C1"), "U1", "80.2", Some("80.1"), "lunch?");
    for (id, frame) in [("E1", call), ("E2", rest), ("E3", chatter)] {
        rig.slack.push(frame).await;
        assert!(rig.slack.until(|s| s.acks().contains(&id.into())).await);
    }
    let accepted = rig.store.inner.accepted();
    assert_eq!(accepted.len(), 2);
    let body: Value = serde_json::from_str(&accepted[1].body).unwrap();
    assert_eq!(body["text"], "change my booking\nhow often can I?");
}

#[tokio::test]
async fn a_stop_word_beside_the_thread_stops_the_request_in_it_and_says_so_there() {
    let rig = thread_rig().await;
    let call = mention_frame("E1", "T1", "C1", "U1", "70.1", "<@UBOT> compare the plans");
    let stop = mention_frame("E2", "T1", "C1", "U1", "71.1", "<@UBOT> stop");
    for (id, frame) in [("E1", call), ("E2", stop)] {
        rig.slack.push(frame).await;
        assert!(rig.slack.until(|s| s.acks().contains(&id.into())).await);
    }
    let accepted = rig.store.inner.accepted();
    assert_eq!(accepted.len(), 1);
    assert_eq!(rig.admin.cancels()[0].1, accepted[0].run);
    let notices = rig.slack.calls("chat.postMessage");
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].body["thread_ts"], "71.1");
    assert_eq!(
        notices[0].body["text"],
        "🛑 Stopped. Anything already done stays done.\n• compare the plans"
    );
}

/// The same post as Slack sends it for a mention in a channel: `app_mention` and `message`.
fn twice(ids: [&str; 2], ts: &str, thread: Option<&str>, text: &str) -> [Value; 2] {
    let mention = match thread {
        Some(root) => thread_mention_frame(ids[0], "C1", "U1", ts, root, text),
        None => mention_frame(ids[0], "T1", "C1", "U1", ts, text),
    };
    let post = post_frame(ids[1], ("T1", "C1"), "U1", ts, thread, text);
    [mention, post]
}

#[tokio::test]
async fn both_deliveries_of_a_mention_join_the_same_earlier_request() {
    let rig = thread_rig().await;
    let half = thread_mention_frame("E1", "C1", "U1", "50.1", "50.0", "<@UBOT> refund rules");
    rig.slack.push(half).await;
    assert!(rig.slack.until(|s| s.acks().contains(&"E1".into())).await);
    let run = rig.store.inner.accepted()[0].run.clone();

    // The first delivery has ended the earlier request but not yet heard so when the second one comes.
    let cancel = rig.admin.hold_next();
    let [first, second] = twice(["E2", "E3"], "50.2", Some("50.0"), "<@UBOT> for plan B");
    rig.slack.push(first).await;
    settle().await;
    rig.store.set_progress(&run, RunState::Cancelled);
    rig.slack.push(second).await;
    settle().await;
    cancel.add_permits(1);
    let acked = |s: &FakeSlack| {
        ["E2", "E3"]
            .iter()
            .all(|id| s.acks().contains(&(*id).into()))
    };
    assert!(rig.slack.until(acked).await);

    let last = thread_mention_frame("E4", "C1", "U1", "50.3", "50.0", "<@UBOT> with tax");
    rig.slack.push(last).await;
    assert!(rig.slack.until(|s| s.acks().contains(&"E4".into())).await);
    let accepted = rig.store.inner.accepted();
    let texts: Vec<Value> = accepted
        .iter()
        .map(|item| serde_json::from_str::<Value>(&item.body).unwrap()["text"].clone())
        .collect();
    assert_eq!(
        texts,
        [
            "refund rules",
            "refund rules\nfor plan B",
            "refund rules\nfor plan B\nwith tax"
        ]
    );
}

#[tokio::test]
async fn a_stop_word_delivered_twice_stops_once_and_is_not_a_request() {
    let rig = thread_rig().await;
    let call = mention_frame("E1", "T1", "C1", "U1", "70.1", "<@UBOT> compare the plans");
    rig.slack.push(call).await;
    assert!(rig.slack.until(|s| s.acks().contains(&"E1".into())).await);
    for frame in twice(["E2", "E3"], "71.1", None, "<@UBOT> stop") {
        rig.slack.push(frame).await;
    }
    let acked = |s: &FakeSlack| {
        ["E2", "E3"]
            .iter()
            .all(|id| s.acks().contains(&(*id).into()))
    };
    assert!(rig.slack.until(acked).await);
    settle().await;
    assert_eq!(rig.store.inner.accepted().len(), 1);
    assert_eq!(rig.admin.cancels().len(), 1);
    assert_eq!(rig.slack.calls("chat.postMessage").len(), 1);
}
