#[path = "outbox/routing.rs"]
mod routing;

use crate::support::*;
use bot_core::{command::*, id::*, intake::*, port::*, state::*};
use std::{collections::BTreeMap, time::Duration};

const SLACK: DeliveryScope = DeliveryScope::all(PushTransportId::SLACK);

// Store implements both RunStore and Outbox (`claim` overlaps), so tests go through trait objects.
fn runs(db: &TestDb) -> &dyn RunStore {
    &db.store
}

fn ob(db: &TestDb) -> &dyn Outbox {
    &db.store
}

fn rev(s: &str) -> Revision {
    Revision(s.into())
}

async fn two_replies(db: &TestDb) -> RunId {
    let run = runs(db)
        .accept(accept_as(
            "personal",
            "r",
            "slack:home/U1",
            ConversationKind::Direct,
            "D1",
            "hi",
        ))
        .await
        .unwrap();
    let got = runs(db).claim().await.unwrap().unwrap();
    let finish = Finish {
        result: JsonPayload("{}".into()),
        answers: vec![
            JsonPayload(r#"{"text":"first"}"#.into()),
            JsonPayload(r#"{"text":"second"}"#.into()),
        ],
    };
    runs(db)
        .finish_with(got.attempt, finish, RunOutcome::default())
        .await
        .unwrap();
    run
}

async fn state_of(db: &TestDb, seq: i32) -> String {
    db.scalar::<String>(&format!("select state from bot_outbox where seq = {seq}"))
        .await
}

#[tokio::test]
async fn claims_in_order_and_sends_only_after_begin_commits() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = two_replies(&db).await;
    assert!(
        ob(&db)
            .claim(
                &DeliveryScope::all(PushTransportId::new("test-push").unwrap()),
                10
            )
            .await
            .unwrap()
            .is_empty(),
        "claims only replies for its own transport"
    );
    let sent = ob(&db).claim(&SLACK, 10).await.unwrap();
    assert_eq!(
        sent.len(),
        1,
        "later replies wait until earlier ones finish"
    );
    let first = &sent[0];
    assert_eq!((first.key.seq, first.key.generation), (0, Generation(1)));
    assert_eq!(first.call.0, format!("reply:{}:0", run.0));
    assert_eq!(
        (
            first.binding.0.as_str(),
            first.principal.0.as_str(),
            first.destination.id.as_str()
        ),
        ("desk", "slack:home/U1", "D1")
    );
    assert_eq!(first.body.0, r#"{"text":"first"}"#);
    assert!(
        ob(&db).claim(&SLACK, 10).await.unwrap().is_empty(),
        "leased item is not reclaimed"
    );

    assert!(
        matches!(
            ob(&db).begin(first.key.clone(), rev("r0")).await,
            Err(Error::Stale)
        ),
        "stale revision must fail begin"
    );
    ob(&db).begin(first.key.clone(), rev("r1")).await.unwrap();
    assert_eq!(state_of(&db, 0).await, "sending");
    assert!(
        matches!(
            ob(&db).begin(first.key.clone(), rev("r1")).await,
            Err(Error::Conflict)
        ),
        "duplicate begin must conflict"
    );
    assert!(
        ob(&db).claim(&SLACK, 10).await.unwrap().is_empty(),
        "sending item is excluded from automatic claim"
    );

    ob(&db)
        .settle(
            first.key.clone(),
            DeliveryOutcome::Confirmed {
                receipt: "1700.0001".into(),
            },
        )
        .await
        .unwrap();
    ob(&db)
        .settle(
            first.key.clone(),
            DeliveryOutcome::Confirmed {
                receipt: "1700.0001".into(),
            },
        )
        .await
        .unwrap();
    let other = ob(&db)
        .settle(
            first.key.clone(),
            DeliveryOutcome::Confirmed {
                receipt: "other-receipt".into(),
            },
        )
        .await;
    assert!(
        matches!(other, Err(Error::Conflict)),
        "settled receipt cannot change"
    );
    assert_eq!(
        db.scalar::<String>("select receipt from bot_outbox where seq = 0")
            .await,
        "1700.0001"
    );

    let next = ob(&db).claim(&SLACK, 10).await.unwrap();
    assert_eq!(
        next[0].key.seq, 1,
        "next item claims after predecessor completes"
    );
    assert_eq!(db.store.verify().await.unwrap().first_bad, None);
}

#[tokio::test]
async fn lease_expiry_before_begin_reclaims_with_a_new_delivery_generation() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    two_replies(&db).await;
    let old = ob(&db).claim(&SLACK, 1).await.unwrap().remove(0);
    db.sql("update bot_outbox set lease_until_ms = bot_now_ms() - 1 where seq = 0")
        .await;
    let fresh = ob(&db).claim(&SLACK, 1).await.unwrap().remove(0);
    assert_eq!((fresh.key.seq, fresh.key.generation), (0, Generation(2)));
    assert_eq!(fresh.call, old.call, "same call and sequence");
    assert!(
        matches!(
            ob(&db).begin(old.key.clone(), rev("r1")).await,
            Err(Error::Stale)
        ),
        "old claimant cannot begin"
    );
    ob(&db).begin(fresh.key.clone(), rev("r1")).await.unwrap();
}

#[tokio::test]
async fn lost_response_after_begin_is_held_and_late_evidence_confirms_it() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = two_replies(&db).await;
    let sent = ob(&db).claim(&SLACK, 1).await.unwrap().remove(0);
    ob(&db).begin(sent.key.clone(), rev("r1")).await.unwrap();
    db.sql("update bot_outbox set lease_until_ms = bot_now_ms() - 1 where seq = 0")
        .await;
    // Unknown outcomes move to held without auto-resending and hold back seq 1 so bubbles stay in order.
    let blocked = ob(&db).claim(&SLACK, 10).await.unwrap();
    assert!(
        blocked.is_empty(),
        "bubble 1 must not jump ahead while bubble 0 is held (claimed {})",
        blocked.len()
    );
    assert_eq!(state_of(&db, 0).await, "held");
    assert_eq!(
        db.scalar::<String>("select reason from bot_outbox where seq = 0")
            .await,
        "owner_lost"
    );
    assert_eq!(
        db.scalar::<i64>("select count(*) from bot_audit where action = 'outbox.held'")
            .await,
        1
    );
    let progress = runs(&db)
        .progress(ProfileId("personal".into()), run.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        progress.replies,
        Replies::Lost,
        "run progress must report Lost while bubble 0 holds back bubble 1"
    );

    ob(&db)
        .settle(
            sent.key,
            DeliveryOutcome::Confirmed {
                receipt: "1700.0002".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(state_of(&db, 0).await, "confirmed");
    let next = ob(&db).claim(&SLACK, 10).await.unwrap();
    assert_eq!(
        next.iter().map(|o| o.key.seq).collect::<Vec<_>>(),
        [1],
        "bubble 1 claims in order once bubble 0 is confirmed"
    );
}

#[tokio::test]
async fn not_sent_failures_retry_with_the_longer_of_backoff_and_retry_after_then_hold() {
    let cfg = bot_store::Config {
        max_attempts: 3,
        backoff_base: Duration::from_secs(10),
        ..Default::default()
    };
    let Some(db) = TestDb::with(cfg).await else {
        return;
    };
    two_replies(&db).await;
    let mut key = ob(&db).claim(&SLACK, 1).await.unwrap().remove(0).key;
    ob(&db).begin(key.clone(), rev("r1")).await.unwrap();
    ob(&db)
        .settle(
            key.clone(),
            DeliveryOutcome::NotSent {
                reason: NotSentReason::BeforeWrite,
                retry_after: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(state_of(&db, 0).await, "pending");
    let wait = db
        .scalar::<i64>("select not_before_ms - bot_now_ms() from bot_outbox where seq = 0")
        .await;
    assert!(
        (7_000..=12_600).contains(&wait),
        "backoff ~10s +/-25%: {wait}"
    );
    assert!(
        ob(&db).claim(&SLACK, 10).await.unwrap().is_empty(),
        "not claimable before backoff elapses"
    );

    db.sql("update bot_outbox set not_before_ms = 0 where seq = 0")
        .await;
    key = ob(&db).claim(&SLACK, 1).await.unwrap().remove(0).key;
    assert_eq!(key.generation, Generation(2), "new generation, same seq");
    ob(&db).begin(key.clone(), rev("r1")).await.unwrap();
    let retry_after = Some(Duration::from_secs(120));
    ob(&db)
        .settle(
            key.clone(),
            DeliveryOutcome::NotSent {
                reason: NotSentReason::RateLimited,
                retry_after,
            },
        )
        .await
        .unwrap();
    let wait = db
        .scalar::<i64>("select not_before_ms - bot_now_ms() from bot_outbox where seq = 0")
        .await;
    assert!(
        wait >= 119_000,
        "Retry-After overrides shorter backoff: {wait}"
    );

    db.sql("update bot_outbox set not_before_ms = 0 where seq = 0")
        .await;
    key = ob(&db).claim(&SLACK, 1).await.unwrap().remove(0).key;
    ob(&db).begin(key.clone(), rev("r1")).await.unwrap();
    ob(&db)
        .settle(
            key,
            DeliveryOutcome::NotSent {
                reason: NotSentReason::BeforeWrite,
                retry_after: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(state_of(&db, 0).await, "held");
    assert_eq!(
        db.scalar::<String>("select reason from bot_outbox where seq = 0")
            .await,
        "retries_exhausted"
    );
}

#[tokio::test]
async fn stale_and_unsent_settlements_change_nothing() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    two_replies(&db).await;
    let key = ob(&db).claim(&SLACK, 1).await.unwrap().remove(0).key;
    let early = ob(&db).settle(key.clone(), DeliveryOutcome::Rejected).await;
    assert!(matches!(early, Err(Error::Stale)));
    ob(&db).begin(key.clone(), rev("r1")).await.unwrap();
    let old = DeliveryKey {
        generation: Generation(99),
        ..key.clone()
    };
    assert!(matches!(
        ob(&db).settle(old, DeliveryOutcome::Rejected).await,
        Err(Error::Stale)
    ));
    assert_eq!(state_of(&db, 0).await, "sending");
    ob(&db)
        .settle(key.clone(), DeliveryOutcome::Rejected)
        .await
        .unwrap();
    assert_eq!(state_of(&db, 0).await, "rejected");
    assert!(
        matches!(
            ob(&db).settle(key.clone(), DeliveryOutcome::Held).await,
            Err(Error::Stale)
        ),
        "rejected is terminal"
    );
    let missing = DeliveryKey { seq: 7, ..key };
    assert!(matches!(
        ob(&db).settle(missing, DeliveryOutcome::Rejected).await,
        Err(Error::Missing)
    ));
}

#[tokio::test]
async fn publishing_a_new_active_revision_invalidates_a_checked_begin() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    two_replies(&db).await;
    let key = ob(&db).claim(&SLACK, 1).await.unwrap().remove(0).key;
    replace_active(
        &db.store,
        Some(rev("set-1")),
        rev("set-2"),
        BTreeMap::from([(ProfileId("personal".into()), rev("r2"))]),
        Vec::new(),
        Default::default(),
    )
    .await
    .unwrap();
    assert!(matches!(
        ob(&db).begin(key.clone(), rev("r1")).await,
        Err(Error::Stale)
    ));
    ob(&db).begin(key, rev("r2")).await.unwrap();
}

#[tokio::test]
async fn progress_tells_whether_the_replies_arrived() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = two_replies(&db).await;
    let replies = async || {
        let progress = runs(&db).progress(ProfileId("personal".into()), run.clone());
        let progress = progress.await.unwrap().unwrap();
        (progress.replies, progress.is_over())
    };
    assert_eq!(replies().await, (Replies::Sending, false));
    for (seq, outcome, expected) in [
        (
            0,
            DeliveryOutcome::Confirmed {
                receipt: "1".into(),
            },
            (Replies::Sending, false),
        ),
        (1, DeliveryOutcome::Held, (Replies::Lost, true)),
    ] {
        let next = ob(&db).claim(&SLACK, 10).await.unwrap().remove(0);
        assert_eq!(next.key.seq, seq);
        ob(&db).begin(next.key.clone(), rev("r1")).await.unwrap();
        ob(&db).settle(next.key, outcome).await.unwrap();
        assert_eq!(replies().await, expected);
    }
    db.sql("update bot_outbox set state = 'confirmed'").await;
    assert_eq!(replies().await, (Replies::Settled, true));
}

#[tokio::test]
async fn a_held_reply_blocks_later_text_bubbles_but_never_blocks_approval_cards() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    // (a) A held earlier live-transport text bubble STILL blocks text bubble 2 and reports Lost.
    let text_run = two_replies(&db).await;
    let first = ob(&db).claim(&SLACK, 1).await.unwrap().remove(0);
    ob(&db).begin(first.key.clone(), rev("r1")).await.unwrap();
    ob(&db)
        .settle(first.key, DeliveryOutcome::Held)
        .await
        .unwrap();
    assert!(
        ob(&db).claim(&SLACK, 10).await.unwrap().is_empty(),
        "held bubble 0 must block bubble 1"
    );
    let text_progress = runs(&db)
        .progress(ProfileId("personal".into()), text_run.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(text_progress.replies, Replies::Lost);

    // (b) A held earlier row (even non-JSON) MUST NOT block a later approval card for the same run.
    let run = runs(&db)
        .accept(accept_as(
            "personal",
            "r-card",
            "slack:home/U1",
            ConversationKind::Direct,
            "D1",
            "hi",
        ))
        .await
        .unwrap();
    let got = runs(&db).claim().await.unwrap().unwrap();
    db.sql(&format!(
        "insert into bot_outbox (profile, run, seq, call, binding, principal, conv_kind, conv_id, body, state, reason, transport) \
         values ('personal', '{}', 0, 'reply:{}:0', 'desk', 'slack:home/U1', 'direct', 'D1', 'not-json-held', 'held', 'owner_lost', 'slack')",
        run.0, run.0
    ))
    .await;
    begin_call(&db, &got.attempt, "c1").await;
    calls(&db)
        .open_approval(open_approval(binding(&got.attempt, "c1", "n1")))
        .await
        .unwrap();
    let claimed = ob(&db).claim(&SLACK, 10).await.unwrap();
    assert_eq!(
        claimed.len(),
        1,
        "approval card at seq=1 must be claimed even when seq=0 is held (and text_run seq=1 stays blocked)"
    );
    assert_eq!(claimed[0].key.run, run);
    assert_eq!(claimed[0].key.seq, 1);
    assert!(
        claimed[0].body.0.starts_with(r#"{"approval":{"#),
        "claimed row must be the canonical approval card: {}",
        claimed[0].body.0
    );

    // Confirm a held approval card does not block a later reply after the run finishes.
    ob(&db)
        .begin(claimed[0].key.clone(), rev("r1"))
        .await
        .unwrap();
    ob(&db)
        .settle(claimed[0].key.clone(), DeliveryOutcome::Held)
        .await
        .unwrap();
    assert_eq!(
        db.scalar::<String>(&format!(
            "select state from bot_outbox where run = '{}' and seq = 1",
            run.0
        ))
        .await,
        "held"
    );
    // Clear the earlier held row so only the held approval card remains ahead of the final reply.
    db.sql(&format!(
        "update bot_outbox set state = 'confirmed', reason = null where run = '{}' and seq = 0",
        run.0
    ))
    .await;
    calls(&db)
        .decide(bot_core::ledger::Decision {
            nonce: ApprovalId("n1".into()),
            actor: PrincipalId("local:owner".into()),
            allow: true,
        })
        .await
        .unwrap();
    let resumed = runs(&db).claim().await.unwrap().unwrap();
    runs(&db)
        .finish_with(
            resumed.attempt,
            Finish {
                result: JsonPayload(r#"{"text":"done"}"#.into()),
                answers: vec![JsonPayload(r#"{"text":"done"}"#.into())],
            },
            RunOutcome::default(),
        )
        .await
        .unwrap();
    let progress = runs(&db)
        .progress(ProfileId("personal".into()), run.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        progress.replies,
        Replies::Sending,
        "pending final reply behind a held approval card must report Sending, not Lost"
    );
    let final_reply = ob(&db).claim(&SLACK, 10).await.unwrap();
    assert_eq!(
        final_reply
            .iter()
            .map(|o| (&o.key.run, o.key.seq))
            .collect::<Vec<_>>(),
        vec![(&run, 2)],
        "held approval card at seq=1 must not block final text reply at seq=2"
    );
}
