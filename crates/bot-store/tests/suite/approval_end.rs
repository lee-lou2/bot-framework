//! A blocked call says how its approval ended: the approver declined, the card lapsed, or neither (a rule blocked it).

use crate::support::*;
use bot_core::{command::*, id::*, ledger::*, state::RunContext};

/// Parks a call behind card `nonce`, runs `before_resume`, then blocks it from the resumed run.
async fn blocked_after(
    db: &TestDb,
    request: &str,
    nonce: Option<&str>,
    before_resume: &[String],
) -> RunContext {
    let mut run = leased(db, request).await;
    let id = format!("call-{request}");
    begin_call(db, &run.attempt, &id).await;
    if let Some(nonce) = nonce {
        calls(db)
            .open_approval(open_approval(binding(&run.attempt, &id, nonce)))
            .await
            .unwrap();
        for sql in before_resume {
            db.sql(sql).await;
        }
        run = runs(db).claim().await.unwrap().unwrap();
    }
    calls(db)
        .finish(FinishCall {
            attempt: run.attempt.clone(),
            call: call(&id),
            outcome: bot_core::ledger::Outcome::Blocked,
        })
        .await
        .unwrap();
    run
}

async fn ended(db: &TestDb, run: &RunContext, request: &str) -> Option<ApprovalEnd> {
    calls(db)
        .approval_end(run.attempt.clone(), call(&format!("call-{request}")))
        .await
        .unwrap()
}

/// Answers the card as its owner would, leaving the run ready again.
fn answered(nonce: &str, state: &str, by: &str) -> [String; 2] {
    [
        format!(
            "update bot_approvals set state = '{state}', decided_by = '{by}' where nonce = '{nonce}'"
        ),
        format!(
            "update bot_runs set state = 'ready', wait_kind = null where id = (select run from bot_approvals where nonce = '{nonce}')"
        ),
    ]
}

async fn answer(db: &TestDb, run: RunContext) {
    runs(db)
        .finish_with(run.attempt, done("told"), RunOutcome::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn declined_and_lapsed_cards_are_told_apart_from_blocks() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let cases = [
        (
            "a",
            Some("n1"),
            answered("n1", "denied", "local:owner").to_vec(),
            Some(ApprovalEnd::Rejected),
            PastOutcome::Rejected,
        ),
        (
            "b",
            Some("n2"),
            {
                let mut lapsed = answered("n2", "approved", "local:owner").to_vec();
                lapsed.push(
                    "update bot_approvals set expires_ms = bot_now_ms() - 1 where nonce = 'n2'"
                        .into(),
                );
                lapsed
            },
            Some(ApprovalEnd::Expired),
            PastOutcome::Expired,
        ),
        // A card the system could not deliver is closed as denied without anyone declining.
        (
            "c",
            Some("n3"),
            answered("n3", "denied", "system").to_vec(),
            None,
            PastOutcome::Denied,
        ),
        ("d", None, Vec::new(), None, PastOutcome::Denied),
    ];
    let expected: Vec<PastOutcome> = cases.iter().map(|case| case.4).collect();
    for (request, nonce, before, end, _) in &cases {
        let run = blocked_after(&db, request, *nonce, before).await;
        assert_eq!(ended(&db, &run, request).await, *end, "{request}");
        answer(&db, run).await;
    }

    let next = leased(&db, "e").await;
    let turns = runs(&db).history(next.attempt.clone(), 9).await.unwrap();
    let outcomes: Vec<PastOutcome> = turns
        .iter()
        .flat_map(|turn| turn.calls.iter().map(|c| c.outcome))
        .collect();
    assert_eq!(outcomes, expected);
    let _ = PrincipalId(String::new());
}
