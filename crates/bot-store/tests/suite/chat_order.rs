//! Chat conversations: one request at a time, `quiet` requests that nobody answers, and how past turns ended.

use crate::support::*;
use bot_core::{
    command::*,
    id::*,
    intake::PushTransportId,
    state::{ConversationKind, RunContext},
};

const USER: &str = "telegram:42";

fn chat(request: &str, room: &str, text: &str) -> Accept {
    let mut a = accept_as(
        "personal",
        request,
        USER,
        ConversationKind::Direct,
        room,
        text,
    );
    a.reply_transport = Some(PushTransportId::TELEGRAM);
    a
}

async fn take(db: &TestDb, a: Accept, quiet: bool, covers_earlier: bool) -> RunId {
    let extras = AcceptExtras {
        in_order: true,
        quiet,
        covers_earlier,
        ..AcceptExtras::default()
    };
    runs(db).accept_with(a, extras).await.unwrap()
}

async fn claim(db: &TestDb) -> Option<RunContext> {
    runs(db).claim().await.unwrap()
}

async fn finish(db: &TestDb, run: &RunContext, text: &str) {
    runs(db)
        .finish_with(run.attempt.clone(), done(text), RunOutcome::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn requests_of_one_conversation_run_in_order_while_other_conversations_do_not_wait() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    db.publish().await;
    let first = take(&db, chat("1", "room", "refund rules?"), false, false).await;
    let second = take(&db, chat("2", "room", "for plan B"), false, false).await;
    let other = take(&db, chat("3", "other", "hello"), false, false).await;
    let running = claim(&db).await.unwrap();
    assert_eq!(running.attempt.run, first);
    assert_eq!(claim(&db).await.unwrap().attempt.run, other);
    assert!(
        claim(&db).await.is_none(),
        "the follow-up waits for the reply before it"
    );
    finish(&db, &running, "Seven days.").await;
    let next = claim(&db).await.unwrap();
    assert_eq!(next.attempt.run, second);
    let seen = runs(&db).history(next.attempt.clone(), 5).await.unwrap();
    assert_eq!(
        seen.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(),
        ["refund rules?", "Seven days."]
    );
}

#[tokio::test]
async fn a_newer_message_replaces_queued_quiet_ones_only_when_it_brings_the_earlier_messages() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    db.publish().await;
    let called = take(&db, chat("1", "room", "called"), false, false).await;
    let running = claim(&db).await.unwrap();
    assert_eq!(running.attempt.run, called);
    let chatter = take(&db, chat("2", "room", "lunch?"), true, false).await;
    let kept = take(&db, chat("3", "room", "no context"), true, false).await;
    assert_eq!(state_of_run(&db, &chatter).await, "ready");
    let elsewhere = take(&db, chat("4", "other", "lunch?"), true, true).await;
    let latest = take(&db, chat("5", "room", "and plan B?"), false, true).await;
    for dropped in [&chatter, &kept] {
        assert_eq!(state_of_run(&db, dropped).await, "cancelled");
    }
    for alive in [&called, &elsewhere, &latest] {
        assert_ne!(state_of_run(&db, alive).await, "cancelled");
    }
    assert_eq!(
        db.scalar::<i64>("select count(*) from bot_outbox").await,
        0,
        "nobody is told about a dropped quiet request"
    );
}

#[tokio::test]
async fn a_quiet_answer_posts_nothing_and_leaves_no_turn_behind() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    db.publish().await;
    take(&db, chat("1", "room", "lunch?"), true, false).await;
    let run = claim(&db).await.unwrap();
    assert!(run.intake.quiet);
    finish(&db, &run, " <quiet>\n").await;
    take(&db, chat("2", "room", "and the refund?"), true, false).await;
    let run = claim(&db).await.unwrap();
    assert!(
        runs(&db)
            .history(run.attempt.clone(), 5)
            .await
            .unwrap()
            .is_empty()
    );
    finish(&db, &run, "Seven days.").await;
    take(&db, chat("3", "room", "thanks"), false, false).await;
    let run = claim(&db).await.unwrap();
    assert!(!run.intake.quiet);
    finish(&db, &run, "<quiet>").await;
    let posted: Vec<String> = sqlx::query_scalar("select body from bot_outbox order by run, seq")
        .fetch_all(&mut db.raw().await)
        .await
        .unwrap();
    assert_eq!(posted.len(), 2, "a called request always answers");
    let turns = {
        take(&db, chat("4", "room", "next"), false, false).await;
        let run = claim(&db).await.unwrap();
        runs(&db).history(run.attempt, 9).await.unwrap()
    };
    assert_eq!(turns[0].text, "and the refund?");
}

#[tokio::test]
async fn past_turns_say_how_they_ended_and_which_tools_ran() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    db.publish().await;
    take(&db, chat("1", "room", "remind me at ten"), false, false).await;
    let run = claim(&db).await.unwrap();
    for (id, risk) in [("c1", "read"), ("c2", "write")] {
        begin_call(&db, &run.attempt, id).await;
        calls(&db)
            .start(start_call(&run.attempt, id, None))
            .await
            .unwrap();
        db.sql(&format!(
            "update bot_calls set risk = '{risk}', state = 'done', result = '{{\"id\":\"{id}\"}}' where call = '{id}'"
        ))
        .await;
    }
    begin_call(&db, &run.attempt, "c3").await;
    finish(&db, &run, "Done.").await;

    take(&db, chat("2", "room", "and this?"), false, false).await;
    let run = claim(&db).await.unwrap();
    runs(&db)
        .fail(run.attempt.clone(), Failure::Permanent("model_failed"))
        .await
        .unwrap();
    take(&db, chat("3", "room", "delete it"), false, false).await;
    let waiting = claim(&db).await.unwrap();
    db.sql(&format!(
        "update bot_runs set state = 'waiting', wait_kind = 'approval', lease_until_ms = null, lease_owner = null where id = '{}'",
        waiting.attempt.run.0
    ))
    .await;

    take(&db, chat("4", "room", "again"), false, false).await;
    let run = claim(&db).await.unwrap();
    let turns = runs(&db).history(run.attempt, 9).await.unwrap();
    let asked: Vec<&str> = turns.iter().step_by(2).map(|t| t.text.as_str()).collect();
    assert_eq!(asked, ["remind me at ten", "and this?", "delete it"]);
    let endings: Vec<Ending> = turns.iter().skip(1).step_by(2).map(|t| t.ending).collect();
    assert_eq!(
        endings,
        [Ending::Replied, Ending::Unanswered, Ending::Pending]
    );
    let past = |id: &str, receipt: Option<&str>| PastCall {
        tool: turns[1].calls[0].tool.clone(),
        outcome: PastOutcome::Done,
        receipt: receipt.map(|_| format!(r#"{{"id":"{id}"}}"#)),
    };
    assert_eq!(
        turns[1].calls,
        [past("c1", None), past("c2", Some("c2"))],
        "reads keep only their name, and a call that never started is not listed"
    );
}
