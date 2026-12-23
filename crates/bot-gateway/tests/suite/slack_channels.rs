//! Slack workspace-wide `channels: true` (`all_channels: true`) ingress, precedence, Slack Connect blocking, delivery, and DM card tests.
use crate::delivery_support::{self, channel, posts, settled};
use crate::support::{default_secrets, personal, rig_with, settle};
use bot_core::{
    cards::{CardJob, CardKey, CardSource, LABEL_RECIPIENT},
    command::JsonPayload,
    id::{ApprovalId, BindingId, Generation, PrincipalId, ProfileId},
    profile::Adapter,
    slack::{BotThread, SlackEvent},
};
use bot_gateway::{
    host::HostConfig,
    slack::{cards::is_the_card, frame::Button, socket::Installation},
    testing::{
        cards::MemoryCards,
        ports::outgoing,
        slack::{FakeSlack, Scripted, mention_frame, post_frame},
        *,
    },
};
use serde_json::json;

const HOST_ALL: &str = r#"{"slack": {"workspaces": {"home": {
    "team_id": "T1", "app_id": "A1", "dm": true, "all_channels": true,
    "bot_token": "bot-token", "app_token": "app-token",
    "channels": {"planning": "C1"}
}}}, "limits": {"per_principal_per_min": 50}, "admin_url": "https://admin.example/approvals"}"#;

fn host_all() -> HostConfig {
    HostConfig::from_json(HOST_ALL).unwrap()
}

fn personal_with_all_channels() -> Fixture {
    personal().binding(
        "all-ch",
        Adapter::SlackChannel {
            workspace: "home".into(),
            channel: None,
            events: bot_core::slack::default_channel_events(),
        },
        "main",
    )
}

fn channel_post_frame(
    envelope: &str,
    team: &str,
    channel: &str,
    user: &str,
    ts: &str,
    text: &str,
) -> serde_json::Value {
    json!({
        "type": "events_api",
        "envelope_id": envelope,
        "payload": {
            "team_id": team,
            "event_id": format!("Ev-{envelope}"),
            "event": {
                "type": "message",
                "channel_type": "channel",
                "channel": channel,
                "user": user,
                "ts": ts,
                "text": text
            }
        }
    })
}

#[tokio::test]
async fn invited_internal_public_and_private_channels_are_admitted_and_explicit_bindings_take_precedence()
 {
    let rig = rig_with(
        vec![personal_with_all_channels()],
        default_secrets(),
        host_all(),
        |slack| {
            // Even if C1 were marked ext-shared, explicit binding `team` takes precedence and skips conversations.info.
            slack.set_channel("C1", json!({"is_ext_shared": true}));
        },
    )
    .await;
    assert!(rig.slack.connected().await);

    for (i, (env, ch, ts, text)) in [
        ("E-pub", "C999", "1700000001.000100", "<@UBOT> hello public"),
        (
            "E-priv",
            "G888",
            "1700000002.000100",
            "<@UBOT> hello private",
        ),
        (
            "E-explicit",
            "C1",
            "1700000003.000100",
            "<@UBOT> hello explicit",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        rig.slack
            .push(mention_frame(env, "T1", ch, "U1", ts, text))
            .await;
        assert!(rig.slack.until(|s| s.acks().len() == i + 1).await);
    }

    let accepted = rig.store.accepted();
    assert_eq!(accepted.len(), 3);
    assert_eq!(accepted[0].conversation, "channel:C999:1700000001.000100");
    assert_eq!(accepted[0].target, "agent main hello public");
    assert_eq!(accepted[1].conversation, "channel:G888:1700000002.000100");
    assert_eq!(accepted[1].target, "agent main hello private");
    assert_eq!(accepted[2].conversation, "channel:C1:1700000003.000100");
    assert_eq!(accepted[2].target, "agent main hello explicit");

    // Only C999 and G888 triggered `conversations.info`; explicit binding C1 did not.
    let looked_up: Vec<String> = rig
        .slack
        .calls("conversations.info")
        .iter()
        .filter_map(|c| c.body["channel"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(looked_up, ["C999", "G888"]);
}

#[tokio::test]
async fn unmentioned_posts_and_non_members_skip_conversations_info_completely() {
    let rig = rig_with(
        vec![personal_with_all_channels()],
        default_secrets(),
        host_all(),
        |_| {},
    )
    .await;
    assert!(rig.slack.connected().await);

    rig.slack
        .push(channel_post_frame(
            "E-chatter",
            "T1",
            "C999",
            "U1",
            "1700000001.000100",
            "ordinary message without mention",
        ))
        .await;
    rig.slack
        .push(mention_frame(
            "E-stranger",
            "T1",
            "C999",
            "U999",
            "1700000002.000100",
            "<@UBOT> stranger",
        ))
        .await;
    assert!(rig.slack.until(|s| s.acks().len() == 2).await);

    assert!(rig.store.accepted().is_empty());
    assert!(
        rig.slack.calls("conversations.info").is_empty(),
        "must not call conversations.info for unmentioned posts or non-members"
    );
}

#[tokio::test]
async fn slack_connect_and_unverified_channels_fail_closed_at_intake() {
    let rig = rig_with(
        vec![personal_with_all_channels()],
        default_secrets(),
        host_all(),
        |slack| {
            slack.set_channel("CEXT", json!({"is_ext_shared": true}));
            slack.set_channel(
                "CSHARED",
                json!({"is_shared": true, "is_ext_shared": false}),
            );
            slack.set_channel("CPEND", json!({"is_pending_ext_shared": true}));
            slack.set_channel("COTHER", json!({"context_team_id": "T9"}));
            slack.set_channel("CIM", json!({"is_im": true}));
            slack.set_channel("CMPIM", json!({"is_mpim": true}));
        },
    )
    .await;
    assert!(rig.slack.connected().await);

    for (env, ch, ts) in [
        ("E1", "CEXT", "1700000001.000100"),
        ("E1b", "CSHARED", "1700000001.000200"),
        ("E2", "CPEND", "1700000002.000100"),
        ("E3", "COTHER", "1700000003.000100"),
        ("E4", "CIM", "1700000004.000100"),
        ("E5", "CMPIM", "1700000005.000100"),
    ] {
        rig.slack
            .push(mention_frame(env, "T1", ch, "U1", ts, "<@UBOT> hi"))
            .await;
    }
    assert!(rig.slack.until(|s| s.acks().len() == 6).await);

    // Missing scope error on conversations.info must also fail closed.
    rig.slack.script(
        "conversations.info",
        Scripted::Json(json!({"ok": false, "error": "missing_scope"})),
    );
    rig.slack
        .push(mention_frame(
            "E6",
            "T1",
            "C500",
            "U1",
            "1700000006.000100",
            "<@UBOT> hi",
        ))
        .await;
    assert!(rig.slack.until(|s| s.acks().len() == 7).await);

    // Malformed reply missing `is_ext_shared` must fail closed.
    rig.slack.script(
        "conversations.info",
        Scripted::Json(json!({"ok": true, "channel": {"id": "C501"}})),
    );
    rig.slack
        .push(mention_frame(
            "E7",
            "T1",
            "C501",
            "U1",
            "1700000007.000100",
            "<@UBOT> hi",
        ))
        .await;
    assert!(rig.slack.until(|s| s.acks().len() == 8).await);
    assert!(
        rig.store.accepted().is_empty(),
        "no Slack Connect or unverified channel may be admitted"
    );

    // No answer is no verdict: the event stays unacknowledged until a redelivery finds out.
    let busy = Scripted::Raw {
        status: 429,
        retry_after: Some(1),
        body: String::new(),
    };
    rig.slack.script("conversations.info", busy);
    let lookups = rig.slack.calls("conversations.info").len();
    let call = mention_frame("E8", "T1", "C502", "U1", "1700000008.000100", "<@UBOT> hi");
    rig.slack.push(call.clone()).await;
    let asked = |s: &FakeSlack| s.calls("conversations.info").len() > lookups;
    assert!(rig.slack.until(asked).await);
    settle().await;
    assert!(!rig.slack.acks().contains(&"E8".into()));
    rig.slack.push(call).await;
    assert!(rig.slack.until(|s| s.acks().contains(&"E8".into())).await);
    assert_eq!(rig.store.accepted().len(), 1);
}

#[tokio::test]
async fn outbox_delivery_rechecks_conversations_info_and_blocks_channels_converted_to_slack_connect()
 {
    let rig = delivery_support::rig_on(
        HOST_ALL,
        personal_with_all_channels(),
        default_secrets(),
        None,
    )
    .await;

    // 1. Internal invited channel delivers cleanly.
    rig.outbox.push(outgoing(
        "personal",
        1,
        "all-ch",
        "slack:home/U1",
        channel("C999"),
        &json!({"text": "ok"}).to_string(),
    ));
    rig.deliverer.tick().await.unwrap();
    assert_eq!(posts(&rig).len(), 1);
    assert_eq!(posts(&rig)[0].body["channel"], "C999");
    assert!(
        settled(&rig)[0].starts_with("confirmed:C999:"),
        "{:?}",
        settled(&rig)
    );

    // 2. Channel converted to Slack Connect before reply/scheduled wake fires is rejected with zero posts.
    rig.slack
        .set_channel("C999", json!({"is_ext_shared": true}));
    rig.outbox.push(outgoing(
        "personal",
        2,
        "all-ch",
        "slack:home/U1",
        channel("C999"),
        &json!({"text": "secret"}).to_string(),
    ));
    rig.deliverer.tick().await.unwrap();
    assert_eq!(
        posts(&rig).len(),
        1,
        "must not post after channel became ext_shared"
    );
    assert_eq!(settled(&rig)[1], "rejected");

    // 3. Rate limit on conversations.info fails retryably (`RateLimited`), not permanently rejected.
    rig.slack
        .set_channel("C999", json!({"is_ext_shared": false}));
    rig.slack.script(
        "conversations.info",
        Scripted::Raw {
            status: 429,
            retry_after: Some(7),
            body: "{}".into(),
        },
    );
    rig.outbox.push(outgoing(
        "personal",
        3,
        "all-ch",
        "slack:home/U1",
        channel("C999"),
        &json!({"text": "retry me"}).to_string(),
    ));
    rig.deliverer.tick().await.unwrap();
    assert_eq!(posts(&rig).len(), 1);
    assert_eq!(settled(&rig)[2], "notsent:RateLimited:7");

    // 4. DM ID on catch-all channel binding is rejected by `allows` without calling Slack.
    rig.outbox.push(outgoing(
        "personal",
        4,
        "all-ch",
        "slack:home/U1",
        channel("D1"),
        &json!({"text": "wrong kind"}).to_string(),
    ));
    rig.deliverer.tick().await.unwrap();
    assert_eq!(posts(&rig).len(), 1);
    assert_eq!(settled(&rig)[3], "rejected");

    // 5. Explicit channel binding `team` delivers without calling `conversations.info`.
    let before = rig.slack.calls("conversations.info").len();
    rig.outbox.push(outgoing(
        "personal",
        5,
        "team",
        "slack:home/U1",
        channel("C1"),
        &json!({"text": "explicit"}).to_string(),
    ));
    rig.deliverer.tick().await.unwrap();
    assert_eq!(posts(&rig).len(), 2);
    assert_eq!(rig.slack.calls("conversations.info").len(), before);
}

#[tokio::test]
async fn owner_dm_approval_cards_work_from_all_channels_binding() {
    let rig = delivery_support::rig_on(
        HOST_ALL,
        personal_with_all_channels(),
        default_secrets(),
        None,
    )
    .await;
    rig.slack.set_url(Some("https://home.slack.com/"));
    let cards = MemoryCards::new();
    cards.push(CardJob {
        key: CardKey {
            nonce: ApprovalId("n-all-ch".into()),
            attempt: 0,
        },
        profile: ProfileId("personal".into()),
        binding: BindingId("all-ch".into()),
        owner: PrincipalId("slack:home/U1".into()),
        card: JsonPayload(
            json!({
                "nonce": "n-all-ch",
                "title": "Approve action",
                "lines": [format!("{LABEL_RECIPIENT}: invited channel")]
            })
            .to_string(),
        ),
        generation: Generation(1),
        source: Some(CardSource {
            channel: "C999".into(),
            thread_ts: Some("1700000001.000100".into()),
            message_ts: None,
        }),
    });
    let deliverer = rig.card_deliverer(cards.clone());
    assert_eq!(deliverer.tick().await.unwrap(), 1);
    let sent = &posts(&rig)[0];
    assert_eq!(sent.body["channel"], "D1");
    let (dm, ts) = sent.posted().unwrap();
    let receipt = cards
        .receipt(&ApprovalId("n-all-ch".into()))
        .expect("receipt");
    assert_eq!(receipt.binding.0, "all-ch");
    let install = Installation {
        profile: ProfileId("personal".into()),
        alias: "home".into(),
        team: "T1".into(),
        app_id: Some("A1".into()),
        bot_user: "UBOT".into(),
    };
    let button = Button {
        team: "T1".into(),
        channel: dm,
        user: "U1".into(),
        action_id: "bot_approve".into(),
        value: "n-all-ch".into(),
        message_ts: ts,
        thread_ts: None,
    };
    let snap = bot_core::profile::ProfileCatalog::active(&*rig.catalog)
        .get(&ProfileId("personal".into()))
        .unwrap()
        .clone();
    assert!(is_the_card(&receipt, &install, &snap, &button));
}

#[tokio::test]
async fn progress_stream_closes_and_refuses_updates_if_channel_becomes_externally_shared() {
    use crate::support::ux::{FakeAdmin, UxStore};
    use bot_core::state::RunState;
    use bot_gateway::{
        ingress::Ingress,
        slack::{SlackGateway, api::SlackApi},
        testing::{
            ports::{MemoryBroker, MemoryLedger},
            slack::FakeSlack,
        },
    };
    use std::{sync::Arc, time::Duration};
    use tokio_util::sync::CancellationToken;

    let slack = FakeSlack::start().await;
    let store = UxStore::new();
    let admin = FakeAdmin::over(&store);
    let catalog = TestCatalog::new([personal_with_all_channels().build()]);
    let ingress = Arc::new(Ingress::new(
        catalog,
        Arc::new(host_all()),
        store.clone(),
        MemoryPrivate::new(),
    ));
    let gateway = Arc::new(
        SlackGateway::new(
            ingress,
            MemoryBroker::new(),
            MemoryLedger::new(),
            default_secrets(),
            SlackApi::new(Some(&slack.base)),
        )
        .with_ux_timing(
            store.clone(),
            admin,
            Duration::from_millis(15),
            Duration::from_secs(5),
        ),
    );
    let stop = CancellationToken::new();
    let serve = tokio::spawn(gateway.serve(stop.clone()));
    assert!(slack.connected().await);

    slack
        .push(mention_frame(
            "E-ux",
            "T1",
            "C999",
            "U1",
            "1700000010.000100",
            "<@UBOT> run tool",
        ))
        .await;
    assert!(slack.until(|s| s.acks().contains(&"E-ux".into())).await);
    let run = store.inner.accepted()[0].run.clone();
    // 1. Stream opens normally while C999 is internal.
    store.set_progress_detail(&run, RunState::Leased, Some("main"), Some("search"));
    assert!(
        slack
            .until(|s| !s.calls("chat.startStream").is_empty())
            .await
    );

    // 2. C999 becomes Slack Connect mid-run; next status change must delete stream without appending.
    slack.set_channel("C999", json!({"is_ext_shared": true}));
    store.set_progress_detail(&run, RunState::Leased, Some("main"), Some("internal_db"));
    assert!(slack.until(|s| !s.calls("chat.delete").is_empty()).await);
    assert!(
        slack.calls("chat.appendStream").is_empty(),
        "must not append progress updates after channel became externally shared"
    );

    stop.cancel();
    let _ = serve.await;
}

#[tokio::test]
async fn a_follow_up_in_a_thread_the_bot_took_part_in_needs_no_mention_in_any_invited_channel() {
    let events = [SlackEvent::Mention, SlackEvent::ThreadReply].into();
    let source = Adapter::SlackChannel {
        workspace: "home".into(),
        channel: None,
        events,
    };
    let rig = rig_with(
        vec![personal().binding("all-ch", source, "main")],
        default_secrets(),
        host_all(),
        |slack| {
            slack.set_channel("C777", json!({"is_ext_shared": true}));
        },
    )
    .await;
    assert!(rig.slack.connected().await);
    for channel in ["C999", "C777"] {
        rig.threads.seed(&BotThread {
            profile: ProfileId("personal".into()),
            binding: BindingId("all-ch".into()),
            team: "T1".into(),
            bot: "UBOT".into(),
            channel: channel.into(),
            root_ts: "100.000001".into(),
        });
    }
    let reply = |n: usize, channel: &str, root: &str, text: &str| {
        let ts = format!("100.00001{n}");
        post_frame(
            &format!("E{n}"),
            ("T1", channel),
            "U1",
            &ts,
            Some(root),
            text,
        )
    };
    for (n, frame) in [
        reply(0, "C999", "100.000001", "and the refund?"),
        reply(1, "C999", "100.000002", "a thread without the bot"),
        reply(2, "C777", "100.000001", "a channel shared outside"),
        reply(3, "C999", "100.000001", "<@U2> did you see this?"),
    ]
    .into_iter()
    .enumerate()
    {
        rig.slack.push(frame).await;
        assert!(rig.slack.until(|s| s.acks().len() == n + 1).await);
    }
    let accepted = rig.store.accepted();
    let targets: Vec<&str> = accepted.iter().map(|r| r.target.as_str()).collect();
    assert_eq!(
        targets,
        [
            "agent main and the refund?",
            "agent main @U2 did you see this?"
        ],
        "the model decides whether a message is for it"
    );
    assert!(accepted.iter().all(|r| r.quiet));
    assert_eq!(accepted[0].conversation, "channel:C999:100.000001");
    assert!(
        rig.slack.calls("reactions.add").is_empty(),
        "nobody asked, so nothing shows that the bot is reading along"
    );
}
