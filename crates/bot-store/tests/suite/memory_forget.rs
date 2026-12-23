//! Forgetting a memory wipes every version of it, not only the row named.

use crate::support::*;
use bot_core::{
    id::{MemoryId, Revision},
    state::{ConversationKind, RunContext},
};

const OWNER: &str = "local:owner";

/// Three versions of one note, oldest first.
async fn versions(db: &TestDb, run: &RunContext, stem: &str) -> [MemoryId; 3] {
    let first = create(db, run, &format!("{stem} A")).await;
    let next = |text: String, old: MemoryId| async move {
        save_memory(db, &run.attempt, &text, Some(old))
            .await
            .unwrap()
            .id
    };
    let second = next(format!("{stem} B"), first.clone()).await;
    let third = next(format!("{stem} C"), second.clone()).await;
    [first, second, third]
}

async fn bodies(db: &TestDb, stem: &str) -> Vec<String> {
    let rows: Vec<String> =
        sqlx::query_scalar("select body from bot_memories where body like $1 || '%' order by body")
            .bind(stem)
            .fetch_all(db.store.pool())
            .await
            .unwrap();
    rows
}

async fn wiped(db: &TestDb, ids: &[MemoryId]) -> i64 {
    let ids: Vec<&str> = ids.iter().map(|id| id.0.as_str()).collect();
    sqlx::query_scalar(
        "select count(*) from bot_memories
         where id = any($1) and body = '' and embedding_f16 is null and deleted_ms is not null",
    )
    .bind(ids)
    .fetch_one(db.store.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn forgetting_any_version_wipes_the_whole_note_and_nothing_else() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let dm = run_in(&db, "dm", OWNER, ConversationKind::Direct).await;
    let current = versions(&db, &dm, "address").await;
    let old = versions(&db, &dm, "phone").await;
    let kept = versions(&db, &dm, "desk").await;

    forget_memory(&db, &dm.attempt, current[2].clone())
        .await
        .unwrap();
    assert_eq!(
        wiped(&db, &current).await,
        3,
        "{:?}",
        bodies(&db, "address").await
    );
    forget_memory(&db, &dm.attempt, old[0].clone())
        .await
        .unwrap();
    assert_eq!(
        wiped(&db, &old).await,
        3,
        "{:?}",
        bodies(&db, "phone").await
    );
    assert_eq!(bodies(&db, "desk").await, ["desk A", "desk B", "desk C"]);
    assert_eq!(wiped(&db, &kept).await, 0);
}

#[tokio::test]
async fn auto_forget_wipes_the_older_versions_too() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let cli = run_in(&db, "cli", OWNER, ConversationKind::Cli).await;
    let note = versions(&db, &cli, "address").await;
    // A second run: auto-forget stands down in a run that already called memory tools.
    let again = run_in(&db, "again", OWNER, ConversationKind::Cli).await;
    let auto = memories(&db)
        .auto_forget(
            again.attempt.clone(),
            Revision("r1".into()),
            note[2].clone(),
        )
        .await;
    assert!(auto.unwrap());
    assert_eq!(wiped(&db, &note).await, 3);
}
