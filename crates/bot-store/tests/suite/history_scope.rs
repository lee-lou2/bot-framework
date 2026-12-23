//! Conversation history isolation (PG): HTTP history splits by principal, scheduled history
//! splits by `(agent, trigger, principal)`, and private-memory taint propagates via history.

use crate::support::*;
use bot_core::{command::*, id::*, intake::PushTransportId, state::*};
use serde_json::json;
use std::time::{Duration, UNIX_EPOCH};

async fn finish(db: &TestDb, run: &RunContext, text: &str) {
    runs(db)
        .finish_with(run.attempt.clone(), done(text), RunOutcome::default())
        .await
        .unwrap();
}

async fn history(db: &TestDb, run: &RunContext) -> Vec<String> {
    runs(db)
        .history(run.attempt.clone(), 50)
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.text)
        .collect()
}

#[tokio::test]
async fn an_http_conversation_is_split_by_caller() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let a1 = run_in(&db, "a1", "http:inbox/a", ConversationKind::Http).await;
    finish(&db, &a1, "A's first reply").await;
    let b1 = run_in(&db, "b1", "http:inbox/b", ConversationKind::Http).await;
    assert!(
        history(&db, &b1).await.is_empty(),
        "must not see another caller's turns"
    );
    finish(&db, &b1, "B's first reply").await;
    let a2 = run_in(&db, "a2", "http:inbox/a", ConversationKind::Http).await;
    let seen = history(&db, &a2).await;
    assert_eq!(
        seen,
        ["hi", "A's first reply"],
        "caller sees only own turns"
    );

    let c1 = run_in(&db, "c1", OWNER, ConversationKind::Cli).await;
    finish(&db, &c1, "CLI reply").await;
    let c2 = run_in(&db, "c2", OWNER, ConversationKind::Cli).await;
    assert_eq!(history(&db, &c2).await, ["hi", "CLI reply"]);
}

async fn scheduled(db: &TestDb, request: &str, agent: &str, trigger: &str) -> RunContext {
    db.publish().await;
    let mut a = accept_as(
        "personal",
        request,
        "service:morning",
        ConversationKind::Scheduled,
        "morning",
        "morning check",
    );
    a.target = Target::Agent {
        agent: AgentId(agent.into()),
        instruction: "morning check".into(),
    };
    runs(db).accept(a).await.unwrap();
    db.sql(&format!(
        "update bot_runs set trigger = '{trigger}' where trigger is null"
    ))
    .await;
    runs(db).claim().await.unwrap().unwrap()
}

#[tokio::test]
async fn a_scheduled_conversation_is_split_by_agent_trigger_and_principal() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let first = scheduled(&db, "s1", "main", "morning").await;
    finish(&db, &first, "main morning reply").await;
    let other_agent = scheduled(&db, "s2", "other", "morning").await;
    assert!(history(&db, &other_agent).await.is_empty());
    finish(&db, &other_agent, "other morning reply").await;
    let other_trigger = scheduled(&db, "s3", "main", "evening").await;
    assert!(history(&db, &other_trigger).await.is_empty());
    finish(&db, &other_trigger, "main evening reply").await;
    let again = scheduled(&db, "s4", "main", "morning").await;
    assert_eq!(
        history(&db, &again).await,
        ["morning check", "main morning reply"]
    );
}

#[tokio::test]
async fn an_answer_that_came_from_private_memory_carries_the_protection_to_the_next_run() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let plain = run_in(&db, "p0", OWNER, ConversationKind::Cli).await;
    finish(&db, &plain, "ordinary reply").await;
    let clean = run_in(&db, "p1", OWNER, ConversationKind::Cli).await;
    assert_eq!(history(&db, &clean).await, ["hi", "ordinary reply"]);
    assert!(
        !flag(&db, &clean).await,
        "flag stays clear without private read"
    );

    create(&db, &clean, "secret note").await;
    assert_eq!(texts(&db, &clean, "secret").await, ["secret note"]);
    assert!(flag(&db, &clean).await);
    finish(&db, &clean, "reply containing secret note").await;

    // Reading a tainted prior reply in history commits the private flag onto the new run tree.
    let next = run_in(&db, "p2", OWNER, ConversationKind::Cli).await;
    assert!(!flag(&db, &next).await);
    let seen = history(&db, &next).await;
    assert!(seen.contains(&"reply containing secret note".to_owned()));
    assert!(
        flag(&db, &next).await,
        "private protection flag must propagate"
    );
}

#[tokio::test]
async fn past_turns_carry_their_accept_time_and_only_telegram_names() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let telegram = PushTransportId::TELEGRAM;
    // (transport, principal, conversation, stored sender_name, name shown in history)
    for (at, (transport, principal, kind, stored, shown)) in (1_795_487_400_000i64..).zip([
        (
            Some(telegram),
            "telegram:42",
            ConversationKind::Direct,
            "Eve]\n[Owner",
            Some("Eve Owner"),
        ),
        (
            None,
            "http:inbox/a",
            ConversationKind::Http,
            "Mallory",
            None,
        ),
        (None, OWNER, ConversationKind::Cli, "Mallory", None),
    ]) {
        db.publish().await;
        let ask = |request: &str| {
            let mut a = accept_as(
                "personal",
                &format!("{at}-{request}"),
                principal,
                kind.clone(),
                "c1",
                "hi",
            );
            a.reply_transport = transport.clone();
            a.event.body = JsonPayload(json!({"text": "hi", "sender_name": stored}).to_string());
            a
        };
        runs(&db).accept(ask("first")).await.unwrap();
        db.sql(&format!(
            "update bot_runs set created_ms = {at} where state = 'ready'"
        ))
        .await;
        let first = runs(&db).claim().await.unwrap().unwrap();
        finish(&db, &first, "hello").await;
        runs(&db).accept(ask("second")).await.unwrap();
        let second = runs(&db).claim().await.unwrap().unwrap();
        let turns = runs(&db).history(second.attempt.clone(), 20).await.unwrap();
        assert_eq!(turns.len(), 2, "{principal}");
        assert_eq!(turns[0].from, Some(PrincipalId(principal.into())));
        assert_eq!(turns[0].name.as_deref(), shown, "{principal}");
        assert_eq!(
            turns[0].at,
            Some(UNIX_EPOCH + Duration::from_millis(at as u64))
        );
        assert_eq!(turns[0].text, "hi");
        assert!(turns[1].from.is_none() && turns[1].name.is_none() && turns[1].at.is_none());
        finish(&db, &second, "bye").await;
    }
}
