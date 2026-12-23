//! Standing preferences: only the requester's own private `core` entries, only in their DM or CLI, capped, and marked as a private read.

use crate::support::*;
use bot_core::{
    memory::{MAX_PREFERENCE_BYTES, MAX_PREFERENCES, MemoryKind},
    state::{ConversationKind, RunContext},
};

const OWNER: &str = "local:owner";

async fn core(db: &TestDb, run: &RunContext, text: &str) {
    save_memory_as(db, &run.attempt, text, MemoryKind::Core, None)
        .await
        .unwrap();
}

async fn preferred(db: &TestDb, run: &RunContext) -> Vec<String> {
    memories(db)
        .preferences(run.attempt.clone())
        .await
        .unwrap()
        .into_iter()
        .map(|hit| hit.text)
        .collect()
}

#[tokio::test]
async fn only_my_own_private_core_entries_in_my_dm() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let dm = run_in(&db, "dm", OWNER, ConversationKind::Direct).await;
    let guest = run_in(&db, "guest", "local:guest", ConversationKind::Direct).await;
    core(&db, &dm, "answer in Korean").await;
    create(&db, &dm, "the office is on floor seven").await;
    core(&db, &dm, "shared habit").await;
    db.sql("update bot_memories set visibility = 'profile' where body = 'shared habit'")
        .await;
    core(&db, &guest, "guest preference").await;

    assert_eq!(preferred(&db, &dm).await, ["answer in Korean"]);
    assert!(flag(&db, &dm).await, "reading them is a private read");
    let channel = run_in(&db, "channel", OWNER, ConversationKind::Channel).await;
    assert!(preferred(&db, &channel).await.is_empty());
    assert!(!flag(&db, &channel).await);
}

#[tokio::test]
async fn the_newest_fit_within_the_count_and_size_caps() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let dm = run_in(&db, "dm", OWNER, ConversationKind::Cli).await;
    for n in 0..MAX_PREFERENCES + 2 {
        core(&db, &dm, &format!("preference {n:02}")).await;
    }
    let listed = preferred(&db, &dm).await;
    assert_eq!(listed.len(), MAX_PREFERENCES);
    assert_eq!(listed[0], format!("preference {:02}", MAX_PREFERENCES + 1));

    core(&db, &dm, &"x".repeat(MAX_PREFERENCE_BYTES + 1)).await;
    let listed = preferred(&db, &dm).await;
    assert_eq!(
        listed.len(),
        MAX_PREFERENCES,
        "an oversize entry is left out"
    );
    assert!(listed.iter().all(|text| !text.starts_with('x')));
    assert!(listed.iter().map(String::len).sum::<usize>() <= MAX_PREFERENCE_BYTES);
}

#[tokio::test]
async fn hits_carry_when_they_were_saved() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let dm = run_in(&db, "dm", OWNER, ConversationKind::Direct).await;
    core(&db, &dm, "answer in Korean").await;
    db.sql("update bot_memories set created_ms = 1767000000000, updated_ms = bot_now_ms()")
        .await;
    let saved = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_767_000_000);
    let preferred = memories(&db).preferences(dm.attempt.clone()).await.unwrap();
    let listed = memories(&db)
        .search_hybrid(
            dm.attempt.clone(),
            bot_core::memory::MemoryQuery::lexical(""),
        )
        .await
        .unwrap();
    let found = memories(&db)
        .search_hybrid(
            dm.attempt.clone(),
            bot_core::memory::MemoryQuery::lexical("Korean"),
        )
        .await
        .unwrap();
    for hits in [preferred, listed, found] {
        assert_eq!(hits[0].saved, saved);
    }
}
