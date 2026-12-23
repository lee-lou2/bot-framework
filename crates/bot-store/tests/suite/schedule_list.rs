//! A list shows what each schedule does only where that is safe: a DM, the CLI, or the conversation that made it.

use crate::support::{schedule::*, *};
use bot_core::{
    id::{Revision, ScheduleId},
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
