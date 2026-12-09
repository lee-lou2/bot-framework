use super::*;
use bot_core::ledger::{FinishCall, Outcome};

async fn cancel(db: &TestDb, at: &Attempt) {
    db.store
        .cancel(
            at.profile.clone(),
            at.run.clone(),
            PrincipalId("operator".into()),
            "stop".into(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_committed_cancel_wins_before_finish_and_creates_no_reply() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let at = leased_in(&db, "final", ConversationKind::Direct)
        .await
        .attempt;
    begin_call(&db, &at, "c1").await;
    calls(&db).start(start_call(&at, "c1", None)).await.unwrap();
    cancel(&db, &at).await;
    calls(&db)
        .finish(FinishCall {
            attempt: at.clone(),
            call: call("c1"),
            outcome: Outcome::Done(JsonPayload(r#"{"receipt":"one"}"#.into())),
        })
        .await
        .unwrap();
    let end = db
        .store
        .finish_with(
            at.clone(),
            done("late reply"),
            RunOutcome {
                truncated: true,
                usage: Some(TokenUsage {
                    prompt: 3,
                    completion: 2,
                }),
            },
        )
        .await
        .unwrap();
    assert_eq!(end, Completion::Cancelled);
    assert_eq!(state_of_run(&db, &at.run).await, "cancelled");
    assert!(
        db.scalar::<bool>(
            "select result is null and truncated is null and usage_prompt is null from bot_runs"
        )
        .await
    );
    assert_eq!(db.scalar::<i64>("select count(*) from bot_outbox").await, 0);
    assert_eq!(
        db.scalar::<String>("select result from bot_calls").await,
        r#"{"receipt":"one"}"#
    );
    assert!(stale(
        db.store
            .finish_with(at, done("redelivery"), RunOutcome::default())
            .await
    ));
    assert_eq!(
        db.scalar::<i64>("select count(*) from bot_audit where action = 'run.cancelled'")
            .await,
        1
    );
}

#[tokio::test]
async fn a_finish_committed_first_keeps_its_reply_and_cancelled_child_wakes_its_parent() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let first = leased_in(&db, "finish-first", ConversationKind::Direct)
        .await
        .attempt;
    assert_eq!(
        db.store
            .finish_with(first.clone(), done("done"), RunOutcome::default())
            .await
            .unwrap(),
        Completion::Succeeded
    );
    cancel(&db, &first).await;
    assert_eq!(state_of_run(&db, &first.run).await, "succeeded");
    assert_eq!(db.scalar::<i64>("select count(*) from bot_outbox").await, 1);

    let parent = leased(&db, "parent").await.attempt;
    db.store
        .delegate(Delegate {
            parent: parent.clone(),
            step: "child".into(),
            child: AgentId("main/a".into()),
            instruction: "investigate".into(),
            scopes: scopes(&["run"]),
            checked_revision: Revision("r1".into()),
        })
        .await
        .unwrap();
    let child = db.store.claim().await.unwrap().unwrap().attempt;
    cancel(&db, &child).await;
    db.store
        .finish_with(
            child.clone(),
            done("late child reply"),
            RunOutcome::default(),
        )
        .await
        .unwrap();
    let resumed = db.store.claim().await.unwrap().unwrap();
    assert_eq!(resumed.attempt.run, parent.run);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&resumed.work.steps[0].body.0).unwrap()["state"],
        "cancelled"
    );
    assert!(stale(
        db.store
            .finish_with(child, done("again"), RunOutcome::default())
            .await
    ));
    assert_eq!(
        db.scalar::<i64>("select count(*) from bot_audit where action = 'run.wake'")
            .await,
        1
    );
}

#[tokio::test]
async fn terminal_retry_and_expiry_consume_the_last_attempt() {
    for limit in [1, 2] {
        let Some(db) = TestDb::with(Config {
            max_attempts: limit,
            ..Default::default()
        })
        .await
        else {
            return;
        };
        for expiry in [false, true] {
            let mut at = leased(&db, if expiry { "expiry" } else { "failure" })
                .await
                .attempt;
            let run = at.run.clone();
            for attempt in 1..=limit {
                if expiry {
                    db.expire_lease(&run).await;
                } else {
                    let result = runs(&db)
                        .fail(at.clone(), Failure::Transient("network"))
                        .await
                        .unwrap();
                    assert_eq!(result == Retry::Dead, attempt == limit);
                    if attempt < limit {
                        db.make_due(&run).await;
                    }
                }
                let next = runs(&db).claim().await.unwrap();
                if attempt < limit {
                    at = next.unwrap().attempt;
                } else {
                    assert!(next.is_none());
                }
            }
            assert_eq!(state_of_run(&db, &run).await, "dead");
            assert!(stale(
                runs(&db).fail(at, Failure::Transient("network")).await
            ));
            assert!(runs(&db).claim().await.unwrap().is_none());
            let spent: i32 = sqlx::query_scalar("select attempts from bot_runs where id=$1")
                .bind(&run.0)
                .fetch_one(db.store.pool())
                .await
                .unwrap();
            assert_eq!(spent as u32, limit);
            resume_dead(
                &db.store,
                &db,
                profile_id(),
                run.clone(),
                PrincipalId("operator".into()),
            )
            .await
            .unwrap();
            let again = runs(&db).claim().await.unwrap().unwrap().attempt;
            runs(&db)
                .fail(again, Failure::Permanent("invalid"))
                .await
                .unwrap();
            let spent: i32 = sqlx::query_scalar("select attempts from bot_runs where id=$1")
                .bind(&run.0)
                .fetch_one(db.store.pool())
                .await
                .unwrap();
            assert_eq!(spent, 0);
        }
        let at = leased(&db, "cancel").await.attempt;
        cancel(&db, &at).await;
        db.expire_lease(&at.run).await;
        assert!(runs(&db).claim().await.unwrap().is_none());
        assert!(
            db.scalar::<bool>("select attempts = 0 from bot_runs where state = 'cancelled'")
                .await
        );
    }
}

#[tokio::test]
async fn success_permanent_failure_and_cancellation_preserve_already_spent_attempts() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    for end in ["succeeded", "dead", "cancelled"] {
        let first = leased(&db, end).await.attempt;
        assert!(matches!(
            db.store
                .fail(first.clone(), Failure::Transient("network"))
                .await
                .unwrap(),
            Retry::After(_)
        ));
        db.make_due(&first.run).await;
        let next = db.store.claim().await.unwrap().unwrap().attempt;
        assert_eq!(next.run, first.run);
        match end {
            "succeeded" => {
                db.store
                    .finish_with(next.clone(), done("done"), RunOutcome::default())
                    .await
                    .unwrap();
            }
            "dead" => {
                db.store
                    .fail(next.clone(), Failure::Permanent("invalid"))
                    .await
                    .unwrap();
            }
            _ => {
                cancel(&db, &next).await;
                assert_eq!(
                    db.store
                        .finish_with(next.clone(), done("late reply"), RunOutcome::default())
                        .await
                        .unwrap(),
                    Completion::Cancelled
                );
            }
        }
        let (state, spent): (String, i32) = sqlx::query_as(
            "select state, attempts from bot_runs where profile = 'personal' and id = $1",
        )
        .bind(&next.run.0)
        .fetch_one(db.store.pool())
        .await
        .unwrap();
        assert_eq!((state.as_str(), spent), (end, 1));
    }
}
