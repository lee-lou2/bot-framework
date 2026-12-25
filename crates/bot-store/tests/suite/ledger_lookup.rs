//! Read-only call ledger queries (PG): `lookup` and `active_revision` under live-claim fencing.

use crate::support::{private::*, *};
use bot_core::{
    command::JsonPayload,
    id::*,
    ledger::{CallPhase, FinishCall, Outcome, PrivateLedger, PrivateOutcome},
    port::*,
};
use std::collections::BTreeMap;

fn set(items: &[(&str, &str)]) -> BTreeMap<ProfileId, Revision> {
    items
        .iter()
        .map(|(p, r)| (ProfileId((*p).into()), Revision((*r).into())))
        .collect()
}

#[tokio::test]
async fn lookup_reads_one_existing_call_of_this_run_without_changing_anything() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = leased(&db, "a").await;
    assert!(
        calls(&db)
            .lookup(run.attempt.clone(), call("c1"))
            .await
            .unwrap()
            .is_none(),
        "missing call returns None"
    );
    begin_call(&db, &run.attempt, "c1").await;
    let found = calls(&db)
        .lookup(run.attempt.clone(), call("c1"))
        .await
        .unwrap()
        .expect("existing call");
    assert_eq!(
        (found.call.0.as_str(), found.tool.0.as_str()),
        ("c1", "web.search")
    );
    assert_eq!(found.args_sha256, [1; 32]);
    assert!(matches!(found.phase, CallPhase::Open { approval: None }));

    calls(&db)
        .start(start_call(&run.attempt, "c1", None))
        .await
        .unwrap();
    calls(&db)
        .finish(bot_core::ledger::FinishCall {
            attempt: run.attempt.clone(),
            call: call("c1"),
            outcome: bot_core::ledger::Outcome::Done(bot_core::command::JsonPayload(
                r#"{"ok":true}"#.into(),
            )),
        })
        .await
        .unwrap();
    let done = calls(&db)
        .lookup(run.attempt.clone(), call("c1"))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(done.phase, CallPhase::Done(r) if r.0 == r#"{"ok":true}"#));

    let (calls_before, audits_before) = (
        db.scalar::<i64>("select count(*) from bot_calls").await,
        db.scalar::<i64>("select count(*) from bot_audit").await,
    );
    for _ in 0..3 {
        calls(&db)
            .lookup(run.attempt.clone(), call("nope"))
            .await
            .unwrap();
    }
    assert_eq!(
        db.scalar::<i64>("select count(*) from bot_calls").await,
        calls_before
    );
    assert_eq!(
        db.scalar::<i64>("select count(*) from bot_audit").await,
        audits_before
    );

    let other = leased(&db, "b").await;
    assert!(
        calls(&db)
            .lookup(other.attempt.clone(), call("c1"))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn both_reads_refuse_a_stale_claim_a_cancelled_run_and_a_private_attempt() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = leased(&db, "a").await;
    begin_call(&db, &run.attempt, "c1").await;
    let mut no_claim = run.attempt.clone();
    no_claim.claim = None;
    let mut other_epoch = run.attempt.clone();
    other_epoch.claim = Some(ClaimEpoch(99));
    for bad in [no_claim, other_epoch] {
        assert!(matches!(
            calls(&db).lookup(bad.clone(), call("c1")).await,
            Err(Error::Stale)
        ));
        assert!(matches!(
            calls(&db).active_revision(bad).await,
            Err(Error::Stale)
        ));
    }
    let mut ghost = run.attempt.clone();
    ghost.run = RunId("ghost".into());
    assert!(matches!(
        calls(&db).active_revision(ghost).await,
        Err(Error::Stale)
    ));
    db.expire_lease(&run.attempt.run).await;
    assert!(matches!(
        calls(&db).lookup(run.attempt.clone(), call("c1")).await,
        Err(Error::Stale)
    ));
    assert!(matches!(
        calls(&db).active_revision(run.attempt.clone()).await,
        Err(Error::Stale)
    ));
    let taken = runs(&db).claim().await.unwrap().unwrap();
    assert!(matches!(
        calls(&db).active_revision(run.attempt.clone()).await,
        Err(Error::Stale)
    ));
    assert!(
        calls(&db)
            .lookup(taken.attempt.clone(), call("c1"))
            .await
            .unwrap()
            .is_some()
    );
    db.sql("update bot_runs set cancel_requested = true").await;
    assert!(matches!(
        calls(&db).lookup(taken.attempt.clone(), call("c1")).await,
        Err(Error::Stale)
    ));
    assert!(matches!(
        calls(&db).active_revision(taken.attempt.clone()).await,
        Err(Error::Stale)
    ));

    // Private DM records cannot be read via the standard call ledger.
    let private = reserve(&db, "p", 1).await;
    assert!(matches!(
        calls(&db).lookup(private.clone(), call("c1")).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        calls(&db).active_revision(private.clone()).await,
        Err(Error::Denied)
    ));
    let _ = PrivateLedger::finish(&db.store, private, PrivateOutcome::RetryBeforeStart).await;
}

#[tokio::test]
async fn active_revision_follows_the_published_set() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = leased(&db, "a").await;
    assert_eq!(
        calls(&db)
            .active_revision(run.attempt.clone())
            .await
            .unwrap(),
        Some(Revision("r1".into()))
    );
    replace_active(
        &db.store,
        Some(Revision("set-1".into())),
        Revision("set-2".into()),
        set(&[("personal", "r2"), ("work", "r1")]),
        Vec::new(),
        Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        calls(&db)
            .active_revision(run.attempt.clone())
            .await
            .unwrap(),
        Some(Revision("r2".into()))
    );
    replace_active(
        &db.store,
        Some(Revision("set-2".into())),
        Revision("set-3".into()),
        set(&[("work", "r1")]),
        Vec::new(),
        Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        calls(&db)
            .active_revision(run.attempt.clone())
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn done_results_returns_completed_calls_and_enforces_lease_fence() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = leased(&db, "a").await;
    // Open call is not returned.
    begin_call(&db, &run.attempt, "c_open").await;
    // Completed call is returned.
    begin_call(&db, &run.attempt, "c_done").await;
    calls(&db)
        .start(start_call(&run.attempt, "c_done", None))
        .await
        .unwrap();
    calls(&db)
        .finish(FinishCall {
            attempt: run.attempt.clone(),
            call: call("c_done"),
            outcome: Outcome::Done(JsonPayload(r#"{"total":"$42"}"#.into())),
        })
        .await
        .unwrap();

    let results = calls(&db).done_results(run.attempt.clone()).await.unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].0.contains("$42"));

    // Expired lease is rejected with Stale.
    db.expire_lease(&run.attempt.run).await;
    assert!(matches!(
        calls(&db).done_results(run.attempt.clone()).await,
        Err(Error::Stale)
    ));
}

/// Everything a context says besides the run's documents.
fn identity(mut context: bot_core::state::RunContext) -> String {
    context.work.input = JsonPayload(String::new());
    context.work.steps.clear();
    context.intake.sender_name = None;
    context.intake.channel_name = None;
    context.intake.reply_to_message_id = None;
    format!("{context:?}")
}

#[tokio::test]
async fn the_caller_is_the_context_without_the_documents_behind_the_same_fence() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let mut asked = accept_as(
        "personal",
        "tg.42.7",
        "telegram:42",
        bot_core::state::ConversationKind::Direct,
        "42",
        "hi",
    );
    asked.reply_transport = Some(bot_core::intake::PushTransportId::TELEGRAM);
    let body = r#"{"reply_to_message_id":"5","sender_name":"Alex","text":"hi"}"#;
    asked.event.body = JsonPayload(body.into());
    asked.event.attachments = vec!["file-1".into()];
    runs(&db).accept(asked).await.unwrap();
    let root = runs(&db).claim().await.unwrap().unwrap();
    let step = bot_core::command::Step {
        key: "s1".into(),
        body: JsonPayload(r#"{"kept":true}"#.into()),
    };
    runs(&db)
        .checkpoint(root.attempt.clone(), step)
        .await
        .unwrap();
    db.store
        .delegate(bot_core::command::Delegate {
            parent: root.attempt.clone(),
            checked_revision: Revision("r1".into()),
            step: "child".into(),
            child: AgentId("main/research".into()),
            instruction: "look it up".into(),
            scopes: ["run".to_owned()].into(),
        })
        .await
        .unwrap();
    let child = runs(&db).claim().await.unwrap().unwrap();
    db.sql("update bot_runs set private_memory_read = true where parent is null")
        .await;
    let full = calls(&db).context(child.attempt.clone()).await.unwrap();
    let caller = calls(&db).caller(child.attempt.clone()).await.unwrap();
    assert!(!full.work.input.0.is_empty());
    assert_eq!(full.intake.sender_name.as_deref(), Some("Alex"));
    assert!(caller.work.input.0.is_empty());
    assert!(
        caller.private_memory_read,
        "the tree's flag is not a document"
    );
    assert_eq!(identity(caller), identity(full));

    runs(&db)
        .finish_with(child.attempt.clone(), done("found"), Default::default())
        .await
        .unwrap();
    let root = runs(&db).claim().await.unwrap().unwrap();
    let full = calls(&db).context(root.attempt.clone()).await.unwrap();
    let caller = calls(&db).caller(root.attempt.clone()).await.unwrap();
    assert_eq!(full.work.input.0, body);
    assert_eq!(full.intake.reply_to_message_id.as_deref(), Some("5"));
    let keys: Vec<_> = full.work.steps.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(keys, ["s1", "child"]);
    assert!(caller.work.input.0.is_empty() && caller.work.steps.is_empty());
    assert_eq!(caller.work.attachments, ["file-1"]);
    assert_eq!(identity(caller), identity(full));

    for stale in [&child.attempt, &root.attempt] {
        if *stale == root.attempt {
            db.expire_lease(&root.attempt.run).await;
        }
        assert!(matches!(
            calls(&db).caller(stale.clone()).await,
            Err(Error::Stale)
        ));
    }
}

#[tokio::test]
async fn caller_drops_channel_name_and_falls_back_to_request_message_id() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let mut slack = accept_as(
        "personal",
        "slack.C1.100",
        "slack:home/U1",
        bot_core::state::ConversationKind::Channel,
        "C1",
        "hi",
    );
    slack.reply_transport = Some(bot_core::intake::PushTransportId::SLACK);
    slack.event.body =
        JsonPayload(r#"{"channel_name":"general","sender_name":"Alex","text":"hi"}"#.into());
    runs(&db).accept(slack).await.unwrap();
    let slack_run = runs(&db).claim().await.unwrap().unwrap();
    let slack_full = calls(&db).context(slack_run.attempt.clone()).await.unwrap();
    let slack_caller = calls(&db).caller(slack_run.attempt.clone()).await.unwrap();
    assert_eq!(slack_full.intake.channel_name.as_deref(), Some("general"));
    assert_eq!(slack_full.intake.sender_name.as_deref(), Some("Alex"));
    assert_eq!(slack_caller.intake.channel_name, None);
    assert_eq!(slack_caller.intake.sender_name, None);
    assert_eq!(identity(slack_caller), identity(slack_full));

    let mut tg = accept_as(
        "personal",
        "tg.42.7",
        "telegram:42",
        bot_core::state::ConversationKind::Direct,
        "42",
        "hi",
    );
    tg.reply_transport = Some(bot_core::intake::PushTransportId::TELEGRAM);
    tg.event.body = JsonPayload(
        r#"{"message_id":"99","reply_to_message_id":"5","sender_name":"Alex","text":"hi"}"#.into(),
    );
    runs(&db).accept(tg).await.unwrap();
    let tg_run = runs(&db).claim().await.unwrap().unwrap();
    let tg_full = calls(&db).context(tg_run.attempt.clone()).await.unwrap();
    let tg_caller = calls(&db).caller(tg_run.attempt.clone()).await.unwrap();
    assert_eq!(tg_full.intake.message_id.as_deref(), Some("99"));
    assert_eq!(tg_full.intake.reply_to_message_id.as_deref(), Some("5"));
    assert_eq!(tg_caller.intake.message_id.as_deref(), Some("7"));
    assert_eq!(tg_caller.intake.reply_to_message_id, None);
    assert_eq!(tg_caller.intake.sender_name, None);
    assert_eq!(tg_caller.intake.channel_name, None);
}
