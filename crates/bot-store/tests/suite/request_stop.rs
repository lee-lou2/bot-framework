//! Stopping earlier requests by word: every unfinished one the caller asked in this conversation, nothing of anyone
//! else's, nothing newer, no schedules, and a stopped request's approval card no longer runs anything.

use crate::support::{schedule::*, *};
use bot_core::{
    id::{PrincipalId, ProfileId, RunId},
    ledger::{CallPhase, Decision},
    port::RunAdmin,
    schedule::Timing,
    state::{Conversation, ConversationKind, RunContext},
};

const GUEST: &str = "local:guest";

fn admin(db: &TestDb) -> &dyn RunAdmin {
    &db.store
}

async fn asked(
    db: &TestDb,
    id: &str,
    who: &str,
    kind: ConversationKind,
    conv: &str,
    text: &str,
) -> RunId {
    db.publish().await;
    let mut accept = accept_as("personal", id, who, kind, conv, text);
    accept.event.body.0 = serde_json::json!({ "text": text }).to_string();
    runs(db).accept(accept).await.unwrap()
}

/// Accepts and claims the request, the only ready one at that moment.
async fn running(db: &TestDb, id: &str, who: &str, conv: &str, text: &str) -> RunContext {
    let run = asked(db, id, who, ConversationKind::Direct, conv, text).await;
    let claimed = runs(db).claim().await.unwrap().unwrap();
    assert_eq!(claimed.attempt.run, run);
    claimed
}

async fn stop(db: &TestDb, run: &RunContext) -> serde_json::Value {
    let seal = bot_core::canon::sha256("{}");
    begin_tool(db, run, "stop", "request.stop", seal).await;
    calls(db)
        .stop_requests(start_call(&run.attempt, "stop", None))
        .await
        .unwrap();
    let record = calls(db)
        .lookup(run.attempt.clone(), call("stop"))
        .await
        .unwrap()
        .unwrap();
    let CallPhase::Done(result) = record.phase else {
        panic!("{:?}", record.phase);
    };
    serde_json::from_str(&result.0).unwrap()
}

async fn cancelling(db: &TestDb, run: &RunId) -> (String, bool) {
    sqlx::query_as("select state, cancel_requested from bot_runs where id = $1")
        .bind(&run.0)
        .fetch_one(db.store.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn every_unfinished_earlier_request_of_mine_here_stops_and_nothing_else() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let dm = ConversationKind::Direct;
    let waiting = running(&db, "a", OWNER, "d1", "share it with the team").await;
    begin_call(&db, &waiting.attempt, "c1").await;
    calls(&db)
        .open_approval(open_approval(binding(&waiting.attempt, "c1", "n1")))
        .await
        .unwrap();
    let busy = running(&db, "b", OWNER, "d1", "look something up").await;
    for (id, risk, error) in [
        ("w1", "write", false),
        ("w2", "write", true),
        ("w3", "read", false),
    ] {
        begin_call(&db, &busy.attempt, id).await;
        db.sql(&format!(
            "update bot_calls set risk = '{risk}', state = 'done', tool = 'tool.{id}', result = '{{\"isError\":{error}}}' where call = '{id}'"
        ))
        .await;
    }
    let queued = running(&db, "c", OWNER, "d1", &"then book a room ".repeat(8)).await;
    db.sql(&format!(
        "update bot_runs set state = 'retry', lease_until_ms = null, lease_owner = null, not_before_ms = bot_now_ms() + 600000 where id = '{}'",
        queued.attempt.run.0
    ))
    .await;
    let other_chat = running(&db, "d", OWNER, "d2", "elsewhere").await;
    let someone = running(&db, "e", GUEST, "d1", "theirs").await;
    let me = running(&db, "s", OWNER, "d1", "cancel that").await;
    let newer = asked(&db, "f", OWNER, dm, "d1", "and this one").await;

    let stopped = stop(&db, &me).await;
    assert_eq!(stopped["stopped"], 3, "{stopped}");
    let preview: String = "then book a room ".repeat(8).chars().take(60).collect();
    assert_eq!(
        stopped["requests"],
        serde_json::json!([
            "share it with the team",
            "look something up",
            format!("{preview}…")
        ])
    );
    assert_eq!(stopped["already_done"], serde_json::json!(["tool.w1"]));
    assert_eq!(cancelling(&db, &waiting.attempt.run).await.0, "cancelled");
    assert_eq!(cancelling(&db, &queued.attempt.run).await.0, "cancelled");
    assert_eq!(
        cancelling(&db, &busy.attempt.run).await,
        ("leased".into(), true)
    );
    for untouched in [
        &other_chat.attempt.run,
        &someone.attempt.run,
        &me.attempt.run,
    ] {
        assert_eq!(cancelling(&db, untouched).await, ("leased".into(), false));
    }
    assert_eq!(cancelling(&db, &newer).await, ("ready".into(), false));
    assert!(
        calls(&db)
            .decide(Decision {
                nonce: bot_core::id::ApprovalId("n1".into()),
                actor: PrincipalId(OWNER.into()),
                allow: true,
            })
            .await
            .is_err(),
        "the card of a stopped request runs nothing"
    );
    let audited: i64 = db
        .scalar("select count(*) from bot_audit where action = 'run.cancel'")
        .await;
    assert_eq!(audited, 3);
}

#[tokio::test]
async fn a_dm_is_one_conversation_and_elsewhere_the_thread_counts_while_schedules_stay() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let room = ConversationKind::Channel;
    let in_thread = asked(&db, "a", OWNER, room.clone(), "r1", "in a thread").await;
    db.sql(&format!(
        "update bot_runs set thread = 't1' where id = '{}'",
        in_thread.0
    ))
    .await;
    let top = asked(&db, "b", OWNER, room.clone(), "r1", "at the top").await;
    let dm_thread = asked(
        &db,
        "c",
        OWNER,
        ConversationKind::Direct,
        "d1",
        "in my thread",
    )
    .await;
    db.sql(&format!(
        "update bot_runs set thread = 't2' where id = '{}'",
        dm_thread.0
    ))
    .await;
    db.sql("update bot_runs set state = 'retry', not_before_ms = bot_now_ms() + 600000 where state = 'ready'")
        .await;

    let channel = asked(&db, "s", OWNER, room, "r1", "stop").await;
    let me = runs(&db).claim().await.unwrap().unwrap();
    assert_eq!(me.attempt.run, channel);
    assert_eq!(
        stop(&db, &me).await["requests"],
        serde_json::json!(["at the top"])
    );
    assert_eq!(cancelling(&db, &in_thread).await.0, "retry");

    let direct = running(&db, "t", OWNER, "d1", "never mind").await;
    let later = db.now_ms().await + 60_000;
    make(
        &db,
        &direct,
        "make",
        plain(Timing::At(at(later)), "call mum"),
    )
    .await
    .unwrap();
    assert_eq!(
        stop(&db, &direct).await["requests"],
        serde_json::json!(["in my thread"])
    );
    let active: i64 = db
        .scalar("select count(*) from bot_user_schedules where state = 'active'")
        .await;
    assert_eq!(active, 1);

    runs(&db)
        .finish_with(direct.attempt, done("ok"), Default::default())
        .await
        .unwrap();
    let again = running(&db, "u", OWNER, "d1", "stop again").await;
    assert_eq!(
        stop(&db, &again).await,
        serde_json::json!({ "stopped": 0, "requests": [] })
    );
    assert_eq!(cancelling(&db, &top).await.0, "cancelled");
}

#[tokio::test]
async fn stop_means_this_thread_then_the_channel_then_what_others_asked_here() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    db.publish().await;
    let ask = async |id: &str, who: &str, kind: ConversationKind, thread: Option<&str>| {
        let mut accept = accept_as("personal", id, who, kind, "C1", id);
        accept.event.conversation.thread = thread.map(str::to_owned);
        accept.event.body.0 = serde_json::json!({ "text": id }).to_string();
        runs(&db).accept(accept).await.unwrap()
    };
    let channel = ConversationKind::Channel;
    let mine = ask("mine", OWNER, channel.clone(), Some("t1")).await;
    ask("theirs", GUEST, channel.clone(), Some("t2")).await;
    let open = async |who: &str, kind: &ConversationKind, thread: Option<&str>| -> Vec<String> {
        let here = Conversation {
            kind: kind.clone(),
            id: "C1".into(),
            thread: thread.map(str::to_owned),
        };
        let profile = ProfileId("personal".into());
        let found = admin(&db).open_requests(profile, here, PrincipalId(who.into()));
        let found = found.await.unwrap();
        found.into_iter().map(|request| request.text).collect()
    };
    assert_eq!(open(OWNER, &channel, Some("t1")).await, ["mine"]);
    assert_eq!(open(OWNER, &channel, Some("t2")).await, ["mine"]);
    assert_eq!(open(OWNER, &channel, Some("t3")).await, ["mine"]);
    let profile = ProfileId("personal".into());
    let owner = PrincipalId(OWNER.into());
    let cancel = admin(&db).cancel(profile, mine, owner, "test".into());
    cancel.await.unwrap();
    assert_eq!(open(OWNER, &channel, Some("t2")).await, ["theirs"]);
    assert!(open(OWNER, &channel, Some("t3")).await.is_empty());

    // Terminal threads are separate conversations; a 1:1 chat is one.
    ask("terminal", OWNER, ConversationKind::Cli, Some("t1")).await;
    let cli = ConversationKind::Cli;
    assert!(open(OWNER, &cli, Some("t2")).await.is_empty());
    ask("direct", OWNER, ConversationKind::Direct, Some("t1")).await;
    let direct = ConversationKind::Direct;
    assert_eq!(open(OWNER, &direct, None).await, ["direct"]);
}

#[tokio::test]
async fn a_bare_stop_means_what_is_going_on_not_an_older_card_with_an_answer_since() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let open = async || -> Vec<String> {
        let here = Conversation {
            kind: ConversationKind::Direct,
            id: "d1".into(),
            thread: None,
        };
        let (profile, owner) = (ProfileId("personal".into()), PrincipalId(OWNER.into()));
        let found = admin(&db).open_requests(profile, here, owner).await;
        let found = found.unwrap().into_iter();
        found.map(|request| request.text).collect()
    };
    let card = running(&db, "a", OWNER, "d1", "post the notice").await;
    begin_call(&db, &card.attempt, "c1").await;
    calls(&db)
        .open_approval(open_approval(binding(&card.attempt, "c1", "n1")))
        .await
        .unwrap();
    db.sql(&format!(
        "update bot_runs set state = 'waiting', wait_kind = 'approval', lease_until_ms = null, lease_owner = null where id = '{}'",
        card.attempt.run.0
    ))
    .await;
    assert_eq!(open().await, ["post the notice"], "it is the latest thing");

    let scheduled = running(&db, "b", OWNER, "d1", "send the answer at nine").await;
    assert_eq!(open().await, ["post the notice", "send the answer at nine"]);
    runs(&db)
        .finish_with(scheduled.attempt, done("Scheduled."), Default::default())
        .await
        .unwrap();
    assert!(open().await.is_empty(), "\"stop\" may mean the schedule");
    running(&db, "c", OWNER, "d1", "count them all").await;
    assert_eq!(open().await, ["count them all"]);
}
