//! A list shows what each schedule does only where that is safe: a DM, the CLI, or the conversation that made it.

use crate::support::{schedule::*, *};
use bot_core::{
    cron::Cron,
    id::{Revision, ScheduleId},
    ledger::CallPhase,
    schedule::{ScheduleSummary, Timing},
    state::{ConversationKind, RunContext},
};

async fn run_at(db: &TestDb, request: &str, kind: ConversationKind, conv: &str) -> RunContext {
    db.publish().await;
    runs(db)
        .accept(accept_as("personal", request, OWNER, kind, conv, "hi"))
        .await
        .unwrap();
    runs(db).claim().await.unwrap().unwrap()
}

async fn made(db: &TestDb, run: &RunContext, text: &str, timing: Timing) -> ScheduleId {
    make(db, run, &format!("call-{text}"), plain(timing, text))
        .await
        .unwrap()
}

/// `(task, next run)` of `id` as `run` sees it.
async fn seen(db: &TestDb, run: &RunContext, id: &ScheduleId) -> (Option<String>, i64) {
    let list: Vec<ScheduleSummary> = users(db)
        .list(run.attempt.clone(), Revision("r1".into()))
        .await
        .unwrap();
    let item = list.into_iter().find(|item| item.id == *id).unwrap();
    (item.task, ms(item.next.unwrap()))
}

#[tokio::test]
async fn instructions_show_in_a_dm_the_cli_and_the_conversation_that_made_them() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let soon = db.now_ms().await + 60_000;
    let dm = run_at(&db, "dm", ConversationKind::Direct, "d1").await;
    let mine = made(&db, &dm, "private errand", Timing::At(at(soon))).await;
    let room = run_at(&db, "room", ConversationKind::Channel, "r1").await;
    let theirs = made(&db, &room, "room errand", Timing::At(at(soon + 1_000))).await;
    let other = run_at(&db, "other", ConversationKind::Channel, "r2").await;
    let cli = run_at(&db, "cli", ConversationKind::Cli, "k1").await;

    let text = |t: &str| Some(t.to_owned());
    for reader in [&dm, &cli] {
        assert_eq!(
            seen(&db, reader, &mine).await,
            (text("private errand"), soon)
        );
        assert_eq!(seen(&db, reader, &theirs).await.0, text("room errand"));
    }
    assert_eq!(seen(&db, &room, &theirs).await.0, text("room errand"));
    assert_eq!(seen(&db, &room, &mine).await, (None, soon));
    assert_eq!(seen(&db, &other, &theirs).await.0, None);
    assert_eq!(seen(&db, &other, &mine).await.0, None);
}

async fn receipt(db: &TestDb, run: &RunContext, text: &str) -> serde_json::Value {
    let record = calls(db)
        .lookup(run.attempt.clone(), call(&format!("call-{text}")))
        .await
        .unwrap()
        .unwrap();
    let CallPhase::Done(result) = record.phase else {
        panic!("{:?}", record.phase);
    };
    serde_json::from_str(&result.0).unwrap()
}

#[tokio::test]
async fn creating_tells_what_else_is_due_at_the_same_time() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let soon = (db.now_ms().await / 60_000 + 10) * 60_000;
    let dm = run_at(&db, "dm", ConversationKind::Direct, "d1").await;
    let first = made(&db, &dm, "errand", Timing::At(at(soon))).await;
    assert!(
        receipt(&db, &dm, "errand")
            .await
            .get("with_same_time")
            .is_none()
    );
    made(&db, &dm, "later", Timing::At(at(soon + 60_000))).await;
    made(&db, &dm, "again", Timing::At(at(soon + 30_000))).await;
    let again = receipt(&db, &dm, "again").await;
    assert_eq!(
        again["with_same_time"],
        serde_json::json!([{"id": first.0, "task": "errand"}])
    );

    let room = run_at(&db, "room", ConversationKind::Channel, "r1").await;
    made(&db, &room, "room", Timing::At(at(soon))).await;
    let there = receipt(&db, &room, "room").await;
    let listed = there["with_same_time"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    assert!(
        listed
            .iter()
            .all(|item| item["elsewhere"] == true && item.get("task").is_none())
    );

    let cron = |text: &str| Timing::Cron {
        expression: Cron::parse("0 9 * * *").unwrap(),
        timezone: text.into(),
    };
    for n in 0..4 {
        made(&db, &dm, &format!("daily {n}"), cron("Asia/Seoul")).await;
    }
    made(&db, &dm, "abroad", cron("UTC")).await;
    let fourth = receipt(&db, &dm, "daily 3").await;
    let listed = fourth["with_same_time"].as_array().unwrap();
    assert_eq!(listed.len(), 3, "capped: {listed:?}");
    assert!(listed.iter().all(|item| item["cron"] == "0 9 * * *"));
    assert!(
        receipt(&db, &dm, "abroad")
            .await
            .get("with_same_time")
            .is_none()
    );
}
