//! A run a chat schedule fires carries the instant it was due, so a late one can say when it was meant to happen.

use crate::support::{schedule::*, *};
use bot_core::{
    id::Revision,
    schedule::{AdvanceSchedule, NextOccurrence, Timing},
    state::ConversationKind,
};

#[tokio::test]
async fn the_fired_run_keeps_the_instruction_and_its_due_time() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let dm = run_in(&db, "dm", OWNER, ConversationKind::Direct).await;
    let soon = db.now_ms().await + 60_000;
    let id = make(&db, &dm, "c1", plain(Timing::At(at(soon)), "call mum"))
        .await
        .unwrap();
    runs(&db)
        .finish_with(dm.attempt, done("ok"), Default::default())
        .await
        .unwrap();
    make_due(&db, &id, 5_000).await;
    let due = column::<i64>(&db, &id, "at_ms").await;
    let cursor = column::<i64>(&db, &id, "cursor_ms").await;
    users(&db)
        .advance(AdvanceSchedule {
            profile: profile_id(),
            id: id.clone(),
            expected_cursor: at(cursor),
            checked_revision: Some(Revision("r1".into())),
            next: NextOccurrence::Fire {
                at: at(due),
                next: None,
                scopes: run_scopes(),
            },
        })
        .await
        .unwrap()
        .expect("fired run");
    let fired = runs(&db).claim().await.unwrap().unwrap();
    let body: serde_json::Value = serde_json::from_str(&fired.work.input.0).unwrap();
    assert_eq!(body["text"], "call mum");
    assert_eq!(body["scheduled_for_ms"], due);
}
