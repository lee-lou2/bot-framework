use crate::support::*;
use bot_core::{
    command::{AcceptExtras, Delegate, HttpRoute, JsonPayload, RunOutcome},
    id::{AgentId, Revision},
    intake::PushTransportId,
    port::{DelegationStore, RunStore},
    profile::ResponseMode,
    slack::{SlackSource, SourceKind},
    state::ConversationKind,
};
use serde_json::json;

#[tokio::test]
async fn slack_message_ts_and_attachments_load_on_root_and_delegated_children() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let mut cmd = accept_as(
        "personal",
        "slack-msg",
        "slack:work/U1",
        ConversationKind::Channel,
        "C12345678",
        "delete my posts here",
    );
    cmd.event.conversation.thread = Some("1700000000.000100".into());
    cmd.event.attachments = vec!["slack:work/F001".into()];
    let extras = AcceptExtras {
        source: Some(SlackSource {
            kind: SourceKind::Message,
            team: "T1".into(),
            channel: "C12345678".into(),
            ts: "1700000000.000250".into(),
            thread_ts: Some("1700000000.000100".into()),
            event_id: "Ev1".into(),
            reaction: None,
        }),
        chain: None,
        knowledge_scope: None,
        in_order: false,
        quiet: false,
        covers_earlier: false,
    };
    let root = db.store.accept_with(cmd, extras).await.unwrap();
    let parent = db.store.claim().await.unwrap().unwrap();
    assert_eq!(parent.attempt.run, root);
    assert_eq!(parent.conversation.id, "C12345678");
    assert_eq!(
        parent.conversation.thread.as_deref(),
        Some("1700000000.000100")
    );
    assert_eq!(
        parent.intake.message_ts.as_deref(),
        Some("1700000000.000250")
    );
    assert!(parent.intake.http_route.is_none());
    assert_eq!(parent.work.attachments, vec!["slack:work/F001".to_owned()]);

    let child_id = db
        .store
        .delegate(Delegate {
            parent: parent.attempt,
            checked_revision: Revision("r1".into()),
            step: "delegate-1".into(),
            child: AgentId("main/research".into()),
            instruction: "inspect thread".into(),
            scopes: ["run".to_owned()].into(),
        })
        .await
        .unwrap();
    let child = db.store.claim().await.unwrap().unwrap();
    assert_eq!(child.attempt.run, child_id);
    assert_eq!(child.conversation.id, "C12345678");
    assert_eq!(
        child.conversation.thread.as_deref(),
        Some("1700000000.000100")
    );
    assert_eq!(
        child.intake.message_ts.as_deref(),
        Some("1700000000.000250")
    );
    assert_eq!(child.work.attachments, vec!["slack:work/F001".to_owned()]);
    db.store
        .finish_with(child.attempt, done("ok"), RunOutcome::default())
        .await
        .unwrap();

    // Reaction events do not carry a message_ts in slack_key.
    let mut react = accept_as(
        "personal",
        "slack-react",
        "slack:work/U1",
        ConversationKind::Channel,
        "C12345678",
        "react",
    );
    react.event.conversation.thread = None;
    let react_extras = AcceptExtras {
        source: Some(SlackSource {
            kind: SourceKind::Reaction,
            team: "T1".into(),
            channel: "C12345678".into(),
            ts: "1700000000.000300".into(),
            thread_ts: None,
            event_id: "Ev2".into(),
            reaction: Some("eyes".into()),
        }),
        chain: None,
        knowledge_scope: None,
        in_order: false,
        quiet: false,
        covers_earlier: false,
    };
    let react_run = db.store.accept_with(react, react_extras).await.unwrap();
    // Claim resumes parent first; finish parent, then claim reaction run.
    let resumed = db.store.claim().await.unwrap().unwrap();
    assert_eq!(resumed.attempt.run, root);
    db.store
        .finish_with(resumed.attempt, done("ok"), RunOutcome::default())
        .await
        .unwrap();
    let claimed_react = db.store.claim().await.unwrap().unwrap();
    assert_eq!(claimed_react.attempt.run, react_run);
    assert!(claimed_react.intake.message_ts.is_none());
}

#[tokio::test]
async fn http_webhook_route_loads_and_inherits_while_openai_api_keeps_route_separate() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let mut hook = accept_as(
        "personal",
        "hook-1",
        "http:inbox/client",
        ConversationKind::Http,
        "inbox",
        "sync",
    );
    hook.event.http = Some(HttpRoute {
        method: "POST".into(),
        path: "/agenda".into(),
        response: ResponseMode::Accepted,
    });
    let hook_run = db.store.accept(hook).await.unwrap();
    let parent = db.store.claim().await.unwrap().unwrap();
    assert_eq!(parent.attempt.run, hook_run);
    assert_eq!(
        parent.intake.http_route,
        Some(("POST".to_owned(), "/agenda".to_owned()))
    );
    assert!(parent.intake.message_ts.is_none());

    let child_id = db
        .store
        .delegate(Delegate {
            parent: parent.attempt,
            checked_revision: Revision("r1".into()),
            step: "delegate-hook".into(),
            child: AgentId("main/research".into()),
            instruction: "handle webhook".into(),
            scopes: ["run".to_owned()].into(),
        })
        .await
        .unwrap();
    let child = db.store.claim().await.unwrap().unwrap();
    assert_eq!(child.attempt.run, child_id);
    assert_eq!(
        child.intake.http_route,
        Some(("POST".to_owned(), "/agenda".to_owned()))
    );
    db.store
        .finish_with(child.attempt, done("ok"), RunOutcome::default())
        .await
        .unwrap();
    let resumed = db.store.claim().await.unwrap().unwrap();
    db.store
        .finish_with(resumed.attempt, done("ok"), RunOutcome::default())
        .await
        .unwrap();

    // OpenAI-compatible API runs populate `api` and keep `intake.http_route` empty.
    let _ = crate::support::api::accepted(
        crate::support::api::admit(
            &db,
            crate::support::api::request("api-1", "sdk", "main", 1, 4),
        )
        .await,
    );
    let api_ctx = crate::support::api::claimed(&db).await;
    assert!(api_ctx.api.is_some());
    assert!(api_ctx.intake.http_route.is_none());
    assert!(api_ctx.intake.message_ts.is_none());
}

#[tokio::test]
async fn telegram_message_and_reply_ids_persist_inherit_on_delegation_and_ignore_non_telegram_spoofs()
 {
    let Some(db) = TestDb::new().await else {
        return;
    };

    // 1) Group reply carries both `message_id` and `reply_to_message_id`, inherited by delegated child.
    let mut group_reply = accept_as(
        "personal",
        "tg.-100999.205",
        "telegram:42001",
        ConversationKind::Channel,
        "100200/-100999",
        "[Replying to bot: \"Draft\"]\nsend now",
    );
    group_reply.reply_transport = Some(PushTransportId::TELEGRAM);
    group_reply.event.body = JsonPayload(
        json!({
            "text": "[Replying to bot: \"Draft\"]\nsend now",
            "message_id": "205",
            "reply_to_message_id": "201",
            "sender_name": "Alex Kim",
        })
        .to_string(),
    );
    let root_id = db.store.accept(group_reply).await.unwrap();
    let parent = db.store.claim().await.unwrap().unwrap();
    assert_eq!(parent.attempt.run, root_id);
    assert_eq!(parent.intake.message_id.as_deref(), Some("205"));
    assert_eq!(parent.intake.reply_to_message_id.as_deref(), Some("201"));
    assert_eq!(parent.intake.sender_name.as_deref(), Some("Alex Kim"));
    assert!(parent.intake.message_ts.is_none());

    let child_id = db
        .store
        .delegate(Delegate {
            parent: parent.attempt,
            checked_revision: Revision("r1".into()),
            step: "delegate-tg".into(),
            child: AgentId("main/research".into()),
            instruction: "handle group reply".into(),
            scopes: ["run".to_owned()].into(),
        })
        .await
        .unwrap();
    let child = db.store.claim().await.unwrap().unwrap();
    assert_eq!(child.attempt.run, child_id);
    assert_eq!(child.intake.message_id.as_deref(), Some("205"));
    assert_eq!(child.intake.reply_to_message_id.as_deref(), Some("201"));
    assert_eq!(child.intake.sender_name.as_deref(), Some("Alex Kim"));
    db.store
        .finish_with(child.attempt, done("ok"), RunOutcome::default())
        .await
        .unwrap();
    let resumed = db.store.claim().await.unwrap().unwrap();
    db.store
        .finish_with(resumed.attempt, done("ok"), RunOutcome::default())
        .await
        .unwrap();

    // 2) Plain DM without reply sets `message_id` only; legacy pre-upgrade row recovers `message_id` from request ID.
    let mut dm_plain = accept_as(
        "personal",
        "tg.42001.310",
        "telegram:42001",
        ConversationKind::Direct,
        "100200/42001",
        "hello",
    );
    dm_plain.reply_transport = Some(PushTransportId::TELEGRAM);
    let dm_run = db.store.accept(dm_plain).await.unwrap();
    let claimed_dm = db.store.claim().await.unwrap().unwrap();
    assert_eq!(claimed_dm.attempt.run, dm_run);
    assert_eq!(claimed_dm.intake.message_id.as_deref(), Some("310"));
    assert!(claimed_dm.intake.reply_to_message_id.is_none());
    db.store
        .finish_with(claimed_dm.attempt, done("ok"), RunOutcome::default())
        .await
        .unwrap();

    // 3) HTTP webhook body containing Telegram field names cannot spoof `IntakeMeta`.
    let mut spoof_hook = accept_as(
        "personal",
        "hook-spoof",
        "http:inbox/client",
        ConversationKind::Http,
        "inbox",
        "ping",
    );
    spoof_hook.event.body = JsonPayload(
        json!({"text": "ping", "message_id": "999", "reply_to_message_id": "888", "sender_name": "Mallory"})
            .to_string(),
    );
    let spoof_run = db.store.accept(spoof_hook).await.unwrap();
    let claimed_spoof = db.store.claim().await.unwrap().unwrap();
    assert_eq!(claimed_spoof.attempt.run, spoof_run);
    assert!(claimed_spoof.intake.message_id.is_none());
    assert!(claimed_spoof.intake.reply_to_message_id.is_none());
    assert!(claimed_spoof.intake.sender_name.is_none());
    assert!(claimed_spoof.intake.knowledge_scope.is_none());
}

#[tokio::test]
async fn http_knowledge_scope_persists_inherits_detects_conflicts_and_threads_history() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    db.publish().await;

    // 1) Authenticated HTTP request with `knowledge_scope` + shared connector thread.
    let mut turn1 = accept_as(
        "personal",
        "conn-msg-1",
        "http:inbox/connector",
        ConversationKind::Http,
        "inbox",
        "What is the shipping fee?",
    );
    turn1.event.conversation.thread = Some("room-42".into());
    let extras1 = AcceptExtras {
        knowledge_scope: Some("tenant-alpha".into()),
        ..Default::default()
    };
    let root1 = db
        .store
        .accept_with(turn1.clone(), extras1.clone())
        .await
        .unwrap();

    // Idempotent replay with same scope converges; different scope conflicts.
    assert_eq!(
        db.store.accept_with(turn1.clone(), extras1).await.unwrap(),
        root1
    );
    let err = db
        .store
        .accept_with(
            turn1,
            AcceptExtras {
                knowledge_scope: Some("tenant-beta".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, bot_core::port::Error::Conflict), "{err:?}");

    // Non-HTTP intake with knowledge_scope is rejected.
    let cli_req = accept_as(
        "personal",
        "cli-bad-scope",
        OWNER,
        ConversationKind::Cli,
        "cli",
        "hi",
    );
    assert!(matches!(
        db.store
            .accept_with(
                cli_req,
                AcceptExtras {
                    knowledge_scope: Some("tenant-alpha".into()),
                    ..Default::default()
                },
            )
            .await,
        Err(bot_core::port::Error::Invalid)
    ));

    // Parent & delegated child inherit `knowledge_scope`.
    let parent = db.store.claim().await.unwrap().unwrap();
    assert_eq!(parent.attempt.run, root1);
    assert_eq!(
        parent.intake.knowledge_scope.as_deref(),
        Some("tenant-alpha")
    );
    let child_id = db
        .store
        .delegate(Delegate {
            parent: parent.attempt.clone(),
            checked_revision: Revision("r1".into()),
            step: "del-1".into(),
            child: AgentId("main/research".into()),
            instruction: "check policy".into(),
            scopes: ["run".to_owned()].into(),
        })
        .await
        .unwrap();
    let child = db.store.claim().await.unwrap().unwrap();
    assert_eq!(child.attempt.run, child_id);
    assert_eq!(
        child.intake.knowledge_scope.as_deref(),
        Some("tenant-alpha")
    );
    db.store
        .finish_with(child.attempt, done("3000 KRW"), RunOutcome::default())
        .await
        .unwrap();

    let parent_resumed = db.store.claim().await.unwrap().unwrap();
    db.store
        .finish_with(
            parent_resumed.attempt,
            done("Shipping is 3000 KRW."),
            RunOutcome::default(),
        )
        .await
        .unwrap();

    // 2) Turn 2 on the same `room-42` thread sees Turn 1 history; `room-99` does not.
    let mut turn2 = accept_as(
        "personal",
        "conn-msg-2",
        "http:inbox/connector",
        ConversationKind::Http,
        "inbox",
        "And return shipping?",
    );
    turn2.event.conversation.thread = Some("room-42".into());
    db.store
        .accept_with(
            turn2,
            AcceptExtras {
                knowledge_scope: Some("tenant-alpha".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let t2 = db.store.claim().await.unwrap().unwrap();
    let hist2: Vec<String> = db
        .store
        .history(t2.attempt.clone(), 20)
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.text)
        .collect();
    assert_eq!(
        hist2,
        vec!["What is the shipping fee?", "Shipping is 3000 KRW."]
    );
    db.store
        .finish_with(t2.attempt, done("Free returns."), RunOutcome::default())
        .await
        .unwrap();

    let mut other_room = accept_as(
        "personal",
        "conn-msg-3",
        "http:inbox/connector",
        ConversationKind::Http,
        "inbox",
        "Hello",
    );
    other_room.event.conversation.thread = Some("room-99".into());
    db.store.accept(other_room).await.unwrap();
    let other = db.store.claim().await.unwrap().unwrap();
    assert!(
        db.store
            .history(other.attempt, 20)
            .await
            .unwrap()
            .is_empty(),
        "different connector thread must stay isolated"
    );
}
