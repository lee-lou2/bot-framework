//! Chat conversations: requests in progress, failed ones, `quiet` ones nobody answered, and the tools behind past replies.

use crate::support::*;
use bot_core::{
    command::*,
    intake::PushTransportId,
    state::{ConversationKind, RunContext},
};

fn chat(request: &str, room: &str, text: &str) -> Accept {
    let mut a = accept_as(
        "personal",
        request,
        "telegram:42",
        ConversationKind::Direct,
        room,
        text,
    );
    a.reply_transport = Some(PushTransportId::TELEGRAM);
    a
}

async fn take(db: &TestDb, a: Accept, quiet: bool) -> RunContext {
    let extras = AcceptExtras {
        quiet,
        ..AcceptExtras::default()
    };
    let run = runs(db).accept_with(a, extras).await.unwrap();
    let claimed = runs(db).claim().await.unwrap().unwrap();
    assert_eq!(claimed.attempt.run, run);
    claimed
}

async fn finish(db: &TestDb, run: &RunContext, text: &str) {
    runs(db)
        .finish_with(run.attempt.clone(), done(text), RunOutcome::default())
        .await
        .unwrap();
}

async fn past(db: &TestDb, run: &RunContext) -> Vec<Turn> {
    runs(db).history(run.attempt.clone(), 9).await.unwrap()
}

#[tokio::test]
async fn a_quick_follow_up_sees_the_request_that_is_still_running() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    db.publish().await;
    let first = take(&db, chat("1", "room", "refund rules?"), false).await;
    let second = take(&db, chat("2", "room", "for plan B"), false).await;
    let turns = past(&db, &second).await;
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].text, "refund rules?");
    assert_eq!(
        (turns[1].ending, turns[1].text.as_str()),
        (Ending::Pending, "")
    );
    let other = take(&db, chat("3", "other", "hello"), false).await;
    assert!(past(&db, &other).await.is_empty(), "rooms stay apart");
    assert!(
        past(&db, &first).await.is_empty(),
        "a later message is not the past"
    );
    finish(&db, &first, "Seven days.").await;
    let turns = past(&db, &second).await;
    assert_eq!(
        (turns[1].ending, turns[1].text.as_str()),
        (Ending::Replied, "Seven days.")
    );
}

#[tokio::test]
async fn a_quiet_answer_posts_nothing_and_leaves_no_turn_behind() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    db.publish().await;
    let run = take(&db, chat("1", "room", "lunch?"), true).await;
    assert!(run.intake.quiet);
    let next = take(&db, chat("2", "room", "and the refund?"), true).await;
    let open = past(&db, &next).await;
    assert_eq!(open[0].text, "lunch?");
    assert_eq!(open[1].ending, Ending::Pending, "it may be work");
    finish(&db, &run, " <quiet>\n").await;
    assert!(past(&db, &next).await.is_empty());
    finish(&db, &next, "Seven days.").await;
    let called = take(&db, chat("3", "room", "thanks"), false).await;
    assert!(!called.intake.quiet);
    finish(&db, &called, "<quiet>").await;
    let posted = db.scalar::<i64>("select count(*) from bot_outbox").await;
    assert_eq!(posted, 2, "a called request always answers");
    let last = take(&db, chat("4", "room", "next"), false).await;
    let turns = past(&db, &last).await;
    assert_eq!(turns[0].text, "and the refund?");
    assert_eq!(turns.len(), 4);
}

#[tokio::test]
async fn a_request_its_follow_up_took_over_is_not_told_twice() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    db.publish().await;
    let cancel = async |run: &RunContext| {
        db.sql(&format!(
            "update bot_runs set state = 'cancelled', lease_until_ms = null, lease_owner = null where id = '{}'",
            run.attempt.run.0
        ))
        .await;
    };
    let asked = async |run: &RunContext| -> Vec<String> {
        let turns = past(&db, run).await;
        turns.into_iter().step_by(2).map(|turn| turn.text).collect()
    };
    let half = take(&db, chat("1", "room", "how much is plan"), false).await;
    // Its worker hears of the stop only at the next beat.
    db.sql(&format!(
        "update bot_runs set cancel_requested = true where id = '{}'",
        half.attempt.run.0
    ))
    .await;
    let whole = take(&db, chat("2", "room", "how much is plan\nB, not A"), false).await;
    assert!(asked(&whole).await.is_empty());
    cancel(&half).await;
    assert!(asked(&whole).await.is_empty());
    finish(&db, &whole, "Twenty.").await;

    // Stopped by the user, or already at work: the bot has to know about those.
    let stopped = take(&db, chat("3", "room", "count them"), false).await;
    cancel(&stopped).await;
    let acting = take(&db, chat("4", "room", "book it"), false).await;
    begin_call(&db, &acting.attempt, "c1").await;
    calls(&db)
        .start(start_call(&acting.attempt, "c1", None))
        .await
        .unwrap();
    db.sql("update bot_calls set risk = 'write' where call = 'c1'")
        .await;
    cancel(&acting).await;
    let last = take(&db, chat("5", "room", "book it\nfor two"), false).await;
    assert_eq!(
        asked(&last).await,
        ["how much is plan\nB, not A", "count them", "book it"]
    );

    // One that only read is done again by the follow-up, so its calls are not told either.
    let reading = take(&db, chat("6", "room", "show the page"), false).await;
    begin_call(&db, &reading.attempt, "r1").await;
    calls(&db)
        .start(start_call(&reading.attempt, "r1", None))
        .await
        .unwrap();
    db.sql("update bot_calls set risk = 'read', state = 'done', result = '{}' where call = 'r1'")
        .await;
    cancel(&reading).await;
    let more = take(
        &db,
        chat("7", "room", "show the page\nthe whole one"),
        false,
    )
    .await;
    assert!(!asked(&more).await.contains(&"show the page".to_owned()));
}

#[tokio::test]
async fn past_turns_say_how_they_ended_and_which_tools_ran() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    db.publish().await;
    let run = take(&db, chat("1", "room", "remind me at ten"), false).await;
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
    begin_call(&db, &run.attempt, "c4").await;
    db.sql("update bot_calls set risk = 'write', state = 'done', result = '{\"content\":[],\"isError\":true}' where call = 'c4'")
        .await;
    finish(&db, &run, "Done.").await;

    let failed = take(&db, chat("2", "room", "and this?"), false).await;
    runs(&db)
        .fail(failed.attempt.clone(), Failure::Permanent("model_failed"))
        .await
        .unwrap();
    let stopped = take(&db, chat("2b", "room", "count them all"), false).await;
    db.sql(&format!(
        "update bot_runs set state = 'cancelled', lease_until_ms = null, lease_owner = null where id = '{}'",
        stopped.attempt.run.0
    ))
    .await;
    let waiting = take(&db, chat("3", "room", "delete it"), false).await;
    db.sql(&format!(
        "update bot_runs set state = 'waiting', wait_kind = 'approval', lease_until_ms = null, lease_owner = null where id = '{}'",
        waiting.attempt.run.0
    ))
    .await;

    let run = take(&db, chat("4", "room", "again"), false).await;
    let turns = past(&db, &run).await;
    let asked: Vec<&str> = turns.iter().step_by(2).map(|t| t.text.as_str()).collect();
    assert_eq!(
        asked,
        [
            "remind me at ten",
            "and this?",
            "count them all",
            "delete it"
        ]
    );
    let endings: Vec<Ending> = turns.iter().skip(1).step_by(2).map(|t| t.ending).collect();
    assert_eq!(
        endings,
        [
            Ending::Replied,
            Ending::Unanswered,
            Ending::Stopped,
            Ending::Pending
        ]
    );
    let call = |id: &str, kept: bool| PastCall {
        tool: turns[1].calls[0].tool.clone(),
        outcome: PastOutcome::Done,
        receipt: kept.then(|| format!(r#"{{"id":"{id}"}}"#)),
    };
    let failed = &turns[1].calls[2];
    assert_eq!(
        turns[1].calls[..2],
        [call("c1", false), call("c2", true)],
        "reads keep only their name, and a call that never started is not listed"
    );
    assert_eq!(
        (turns[1].calls.len(), failed.outcome),
        (3, PastOutcome::Failed)
    );

    // Somebody else in the room learns that the tool ran, not what it answered.
    finish(&db, &run, "Again.").await;
    let mut other = chat("5", "room", "what was that?");
    other.event.principal = bot_core::id::PrincipalId("telegram:43".into());
    let other = take(&db, other, false).await;
    let seen = past(&db, &other).await;
    assert_eq!(seen[1].calls[1].outcome, PastOutcome::Done);
    assert_eq!(seen[1].calls[1].receipt, None);
}
