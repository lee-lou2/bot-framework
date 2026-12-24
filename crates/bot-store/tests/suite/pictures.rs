//! Pictures held for a run tree on PostgreSQL: retries, takeovers, children, endings, caps, and what reaches the outbox.

use crate::support::delivery::replies;
use crate::support::*;
use bot_core::{
    command::*,
    id::*,
    intake::{DeliveryScope, Outgoing, PushTransportId},
    ledger::*,
    pictures::{Held, Picture, PictureKind, attachment},
    port::*,
    state::*,
};
use serde_json::{Value, json};

fn png(mark: u8) -> Picture {
    let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
    data.push(mark);
    Picture {
        kind: PictureKind::Png,
        data,
    }
}

/// Begins and starts `id`, then holds `marks` as its pictures.
async fn hold(db: &TestDb, at: &Attempt, id: &str, marks: &[u8]) -> Held {
    begin_call(db, at, id).await;
    calls(db).start(start_call(at, id, None)).await.unwrap();
    again(db, at, id, marks).await
}

async fn again(db: &TestDb, at: &Attempt, id: &str, marks: &[u8]) -> Held {
    calls(db)
        .hold_pictures(
            at.clone(),
            call(id),
            marks.iter().copied().map(png).collect(),
        )
        .await
        .unwrap()
}

async fn settle(db: &TestDb, at: &Attempt, id: &str) {
    calls(db)
        .finish(FinishCall {
            attempt: at.clone(),
            call: call(id),
            outcome: Outcome::Done(JsonPayload(r#"{"content":[]}"#.into())),
        })
        .await
        .unwrap();
}

async fn count(db: &TestDb) -> i64 {
    db.scalar("select count(*) from bot_pictures").await
}

async fn reply(db: &TestDb, at: &Attempt, text: &str) -> Completion {
    runs(db)
        .finish_with(at.clone(), done(text), RunOutcome::default())
        .await
        .unwrap()
}

/// Claims every pending reply, oldest first.
async fn sent(db: &TestDb) -> Vec<Outgoing> {
    let mut all = Vec::new();
    loop {
        let batch = outbox(db)
            .claim(&DeliveryScope::all(PushTransportId::SLACK), 100)
            .await
            .unwrap();
        if batch.is_empty() {
            return all;
        }
        for item in &batch {
            // Settle as confirmed so later `seq` values become claimable.
            let revision = bot_core::id::Revision("r1".into());
            outbox(db)
                .begin(item.key.clone(), revision.clone())
                .await
                .unwrap();
            outbox(db)
                .settle(
                    item.key.clone(),
                    bot_core::intake::DeliveryOutcome::Confirmed {
                        receipt: "ok".into(),
                    },
                )
                .await
                .unwrap();
        }
        all.extend(batch);
    }
}

fn body(item: &Outgoing) -> Value {
    serde_json::from_str(&item.body.0).unwrap()
}

/// Which `png(mark)` each attached picture is, in the order it would be sent.
fn marks(items: &[Outgoing]) -> Vec<u8> {
    items
        .iter()
        .flat_map(|item| {
            body(item)["attachments"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .map(|file| {
            (0..=u8::MAX)
                .find(|mark| attachment(1, &png(*mark))["data"] == file["data"])
                .unwrap()
        })
        .collect()
}

fn channel() -> ConversationKind {
    ConversationKind::Channel
}

#[tokio::test]
async fn a_call_tried_again_replaces_its_pictures_and_the_reply_carries_each_once() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = leased_in(&db, "r", channel()).await;
    let first = hold(&db, &run.attempt, "c1", &[1, 2]).await;
    assert_eq!((first.first, first.kept, first.shown), (1, 2, true));
    let second = again(&db, &run.attempt, "c1", &[1, 2]).await;
    assert_eq!(
        (second.first, second.kept),
        (1, 2),
        "same numbers on a retry"
    );
    assert_eq!(count(&db).await, 2);
    settle(&db, &run.attempt, "c1").await;

    // A transient failure retries the run; the finished call keeps its pictures.
    runs(&db)
        .fail(run.attempt.clone(), Failure::Transient("model_timeout"))
        .await
        .unwrap();
    db.make_due(&run.attempt.run).await;
    let retried = runs(&db).claim().await.unwrap().unwrap();
    assert_eq!(count(&db).await, 2);

    assert_eq!(
        reply(&db, &retried.attempt, "two").await,
        Completion::Succeeded
    );
    let out = sent(&db).await;
    assert_eq!(body(&out[0]), json!({"text": "two"}));
    assert_eq!(marks(&out), [1, 2]);
    assert_eq!(out[1].key.seq, 1, "pictures follow the text");
    assert_eq!(count(&db).await, 0, "removed with the run");
}

#[tokio::test]
async fn a_takeover_after_the_call_was_started_holds_the_re_run_once() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let old = leased_in(&db, "r", channel()).await;
    hold(&db, &old.attempt, "c1", &[1]).await;
    let new = db.takeover(&old.attempt.run).await;
    assert!(matches!(
        calls(&db)
            .hold_pictures(old.attempt.clone(), call("c1"), vec![png(9)])
            .await,
        Err(Error::Stale)
    ));
    // Recovery releases the read call and runs it again under the new generation.
    calls(&db)
        .finish(FinishCall {
            attempt: new.attempt.clone(),
            call: call("c1"),
            outcome: Outcome::Released,
        })
        .await
        .unwrap();
    calls(&db)
        .start(start_call(&new.attempt, "c1", None))
        .await
        .unwrap();
    assert_eq!(again(&db, &new.attempt, "c1", &[2]).await.first, 1);
    settle(&db, &new.attempt, "c1").await;
    reply(&db, &new.attempt, "one").await;
    let out = sent(&db).await;
    assert_eq!(out.len(), 1, "a lone picture shares the text's reply");
    assert_eq!(body(&out[0])["text"], "one");
    assert_eq!(marks(&out), [2]);
}

#[tokio::test]
async fn only_a_started_call_may_hold_and_a_run_holds_eight_at_most() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = leased_in(&db, "r", channel()).await;
    begin_call(&db, &run.attempt, "open").await;
    assert!(matches!(
        calls(&db)
            .hold_pictures(run.attempt.clone(), call("open"), vec![png(1)])
            .await,
        Err(Error::Conflict)
    ));
    assert_eq!(hold(&db, &run.attempt, "a", &[1, 2, 3, 4]).await.kept, 4);
    assert_eq!(hold(&db, &run.attempt, "b", &[5, 6, 7]).await.first, 5);
    let third = hold(&db, &run.attempt, "c", &[8, 9, 10]).await;
    assert_eq!((third.first, third.kept), (8, 1));
    let fourth = hold(&db, &run.attempt, "d", &[11]).await;
    assert_eq!(fourth.kept, 0);
    assert_eq!(count(&db).await, 8);
    for id in ["a", "b", "c", "d"] {
        settle(&db, &run.attempt, id).await;
    }
    reply(&db, &run.attempt, "many").await;
    assert_eq!(marks(&sent(&db).await), [1, 2, 3, 4, 5, 6, 7, 8]);
}

async fn delegate_to(db: &TestDb, parent: &Attempt) -> RunContext {
    delegate_agent(db, parent, "main/research").await
}

async fn delegate_agent(db: &TestDb, parent: &Attempt, agent: &str) -> RunContext {
    db.store
        .delegate(Delegate {
            checked_revision: bot_core::id::Revision("r1".into()),
            parent: parent.clone(),
            step: "1".into(),
            child: AgentId(agent.into()),
            instruction: "look".into(),
            scopes: scopes(&["run"]),
        })
        .await
        .unwrap();
    runs(db).claim().await.unwrap().unwrap()
}

#[tokio::test]
async fn a_childs_pictures_reach_the_roots_reply_in_call_order() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let parent = leased_in(&db, "r", channel()).await;
    hold(&db, &parent.attempt, "p1", &[1]).await;
    settle(&db, &parent.attempt, "p1").await;
    let child = delegate_to(&db, &parent.attempt).await;
    assert_eq!(hold(&db, &child.attempt, "k1", &[2]).await.first, 2);
    settle(&db, &child.attempt, "k1").await;
    assert_eq!(
        reply(&db, &child.attempt, "child").await,
        Completion::Succeeded
    );
    assert_eq!(count(&db).await, 2, "the root keeps a succeeded child's");
    assert!(sent(&db).await.is_empty(), "children post nothing");

    let parent = runs(&db).claim().await.unwrap().unwrap();
    assert_eq!(hold(&db, &parent.attempt, "p2", &[3]).await.first, 3);
    settle(&db, &parent.attempt, "p2").await;
    reply(&db, &parent.attempt, "all").await;
    let out = sent(&db).await;
    assert_eq!(out[0].key.run, parent.attempt.run);
    assert_eq!(marks(&out), [1, 2, 3]);
    assert_eq!(count(&db).await, 0);
}

#[tokio::test]
async fn a_child_that_fails_takes_only_its_own_pictures() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let parent = leased_in(&db, "r", channel()).await;
    hold(&db, &parent.attempt, "p1", &[1]).await;
    settle(&db, &parent.attempt, "p1").await;
    let child = delegate_to(&db, &parent.attempt).await;
    hold(&db, &child.attempt, "k1", &[2]).await;
    settle(&db, &child.attempt, "k1").await;
    runs(&db)
        .fail(child.attempt.clone(), Failure::Permanent("model_error"))
        .await
        .unwrap();
    assert_eq!(count(&db).await, 1);
    let parent = runs(&db).claim().await.unwrap().unwrap();
    reply(&db, &parent.attempt, "partial").await;
    assert_eq!(marks(&sent(&db).await), [1]);
}

#[tokio::test]
async fn a_failed_child_takes_the_pictures_of_the_runs_it_delegated_to() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let root = leased_in(&db, "r", channel()).await;
    hold(&db, &root.attempt, "p1", &[1]).await;
    settle(&db, &root.attempt, "p1").await;
    let child = delegate_to(&db, &root.attempt).await;
    let grandchild = delegate_agent(&db, &child.attempt, "main/research/deep").await;
    hold(&db, &grandchild.attempt, "g1", &[2]).await;
    settle(&db, &grandchild.attempt, "g1").await;
    reply(&db, &grandchild.attempt, "deep").await;
    assert_eq!(count(&db).await, 2, "a succeeded grandchild's stay");
    let child = runs(&db).claim().await.unwrap().unwrap();
    runs(&db)
        .fail(child.attempt.clone(), Failure::Permanent("model_error"))
        .await
        .unwrap();
    assert_eq!(count(&db).await, 1, "the branch that failed left nothing");
    let root = runs(&db).claim().await.unwrap().unwrap();
    reply(&db, &root.attempt, "root").await;
    assert_eq!(marks(&sent(&db).await), [1]);
}

#[tokio::test]
async fn a_stopped_or_dead_run_sends_nothing_and_keeps_no_bytes() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let operator = PrincipalId("local:owner".into());
    let profile = ProfileId("personal".into());

    // Told to stop while running: the finish turns into a cancellation.
    let run = leased_in(&db, "a", channel()).await;
    hold(&db, &run.attempt, "c1", &[1]).await;
    settle(&db, &run.attempt, "c1").await;
    db.store
        .cancel(
            profile.clone(),
            run.attempt.run.clone(),
            operator.clone(),
            "stop".into(),
        )
        .await
        .unwrap();
    assert_eq!(reply(&db, &run.attempt, "x").await, Completion::Cancelled);
    assert_eq!(count(&db).await, 0);

    // Stopped while parked (waiting on a child).
    let parent = leased_in(&db, "b", channel()).await;
    hold(&db, &parent.attempt, "c1", &[2]).await;
    settle(&db, &parent.attempt, "c1").await;
    let child = delegate_to(&db, &parent.attempt).await;
    hold(&db, &child.attempt, "k1", &[3]).await;
    db.store
        .cancel(profile, parent.attempt.run.clone(), operator, "stop".into())
        .await
        .unwrap();
    // The child settles its call after the stop, then ends as cancelled.
    settle(&db, &child.attempt, "k1").await;
    assert_eq!(
        reply(&db, &child.attempt, "late").await,
        Completion::Cancelled
    );
    assert_eq!(count(&db).await, 0);

    // Dead-lettered.
    let dead = leased_in(&db, "c", channel()).await;
    hold(&db, &dead.attempt, "c1", &[4]).await;
    settle(&db, &dead.attempt, "c1").await;
    runs(&db)
        .fail(dead.attempt.clone(), Failure::Permanent("model_error"))
        .await
        .unwrap();
    assert_eq!(count(&db).await, 0);
    let out = sent(&db).await;
    assert!(marks(&out).is_empty(), "no pictures in any reply or notice");
}

#[tokio::test]
async fn a_quiet_answer_sends_nothing() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = leased_in(&db, "r", channel()).await;
    db.sql("update bot_runs set quiet = true").await;
    hold(&db, &run.attempt, "c1", &[1]).await;
    settle(&db, &run.attempt, "c1").await;
    reply(&db, &run.attempt, "<quiet>").await;
    assert!(sent(&db).await.is_empty());
    assert_eq!(count(&db).await, 0);
}

#[tokio::test]
async fn a_pull_conversation_reads_a_note_instead_of_a_picture() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = leased(&db, "r").await;
    assert!(!hold(&db, &run.attempt, "c1", &[1]).await.shown);
    again(&db, &run.attempt, "c1", &[1, 2]).await;
    settle(&db, &run.attempt, "c1").await;
    reply(&db, &run.attempt, "here").await;
    assert_eq!(
        db.scalar::<String>("select result from bot_runs").await,
        json!({"text": "here\n\n[2 pictures were made; pictures are only sent with chat replies]"})
            .to_string()
    );
    assert!(sent(&db).await.is_empty());
    assert_eq!(count(&db).await, 0);
}

#[tokio::test]
async fn another_destination_gets_the_text_and_a_line_about_the_pictures() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = crate::support::delivery::destination_run(&db, ConversationKind::Direct).await;
    let held = hold(&db, &run.attempt, "c1", &[1]).await;
    assert!(!held.shown, "the approval card cannot show a picture");
    settle(&db, &run.attempt, "c1").await;
    let draft = replies(&db)
        .draft(run.attempt.clone(), Some(done("report")))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        draft.answers[0].0,
        json!({"text": "report\n\n[1 picture was not sent: pictures cannot go to another destination]"})
            .to_string()
    );
    assert!(
        draft
            .approval_json()
            .unwrap()
            .contains("1 picture was not sent")
    );
}

#[tokio::test]
async fn a_blocked_answer_for_another_destination_says_nothing_about_pictures() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = crate::support::delivery::destination_run(&db, ConversationKind::Direct).await;
    hold(&db, &run.attempt, "c1", &[1]).await;
    settle(&db, &run.attempt, "c1").await;
    let mut blocked = done("fallback");
    blocked.result =
        JsonPayload(json!({"text": "fallback", "guard": {"outcome": "blocked"}}).to_string());
    let draft = replies(&db)
        .draft(run.attempt.clone(), Some(blocked))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(draft.answers[0].0, json!({"text": "fallback"}).to_string());
}

#[tokio::test]
async fn a_sweep_removes_what_a_finished_tree_left_and_keeps_live_ones() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let over = leased_in(&db, "a", channel()).await;
    hold(&db, &over.attempt, "c1", &[1]).await;
    db.sql(&format!(
        "update bot_runs set state = 'succeeded', lease_until_ms = null where id = '{}'",
        over.attempt.run.0
    ))
    .await;
    assert_eq!(count(&db).await, 1, "nothing has swept yet");
    assert!(runs(&db).claim().await.unwrap().is_none());
    assert_eq!(count(&db).await, 0);

    let live = leased_in(&db, "b", channel()).await;
    hold(&db, &live.attempt, "c1", &[2]).await;
    assert!(runs(&db).claim().await.unwrap().is_none());
    assert_eq!(count(&db).await, 1, "a live run keeps its pictures");
}

#[tokio::test]
async fn a_released_call_leaves_no_picture_behind() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = leased_in(&db, "r", channel()).await;
    // Its pictures are stored, then the call is released to run again and returns none this time.
    hold(&db, &run.attempt, "c1", &[1]).await;
    calls(&db)
        .finish(FinishCall {
            attempt: run.attempt.clone(),
            call: call("c1"),
            outcome: Outcome::Released,
        })
        .await
        .unwrap();
    assert_eq!(count(&db).await, 0);
    calls(&db)
        .start(start_call(&run.attempt, "c1", None))
        .await
        .unwrap();
    settle(&db, &run.attempt, "c1").await;
    reply(&db, &run.attempt, "The page could not be captured.").await;
    let out = sent(&db).await;
    assert_eq!((out.len(), marks(&out)), (1, Vec::new()));
}

#[tokio::test]
async fn pictures_go_after_the_answers_files() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = leased_in(&db, "r", channel()).await;
    hold(&db, &run.attempt, "c1", &[1, 2]).await;
    settle(&db, &run.attempt, "c1").await;
    let file =
        json!({"attachments": [{"name": "attachment.md", "type": "text/plain", "data": "aGk="}]});
    let answer = Finish {
        result: JsonPayload(json!({"text": "summary"}).to_string()),
        answers: vec![
            JsonPayload(json!({"text": "summary"}).to_string()),
            JsonPayload(file.to_string()),
        ],
    };
    runs(&db)
        .finish_with(run.attempt.clone(), answer, RunOutcome::default())
        .await
        .unwrap();
    // A picture that has to wait holds back only the pictures behind it.
    let names: Vec<Value> = sent(&db)
        .await
        .iter()
        .map(|item| body(item)["attachments"][0]["name"].clone())
        .collect();
    assert_eq!(
        names,
        [
            Value::Null,
            json!("attachment.md"),
            json!("picture-1.png"),
            json!("picture-2.png")
        ]
    );
}

#[tokio::test]
async fn a_blocked_answer_goes_without_the_pictures() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let blocked = || Finish {
        result: JsonPayload(
            json!({"text": "fallback", "guard": {"outcome": "blocked", "codes": ["x"]}})
                .to_string(),
        ),
        answers: vec![JsonPayload(json!({"text": "fallback"}).to_string())],
    };
    let root = leased_in(&db, "r", channel()).await;
    hold(&db, &root.attempt, "p1", &[1]).await;
    settle(&db, &root.attempt, "p1").await;
    let child = delegate_to(&db, &root.attempt).await;
    hold(&db, &child.attempt, "k1", &[2]).await;
    settle(&db, &child.attempt, "k1").await;
    runs(&db)
        .finish_with(child.attempt.clone(), blocked(), RunOutcome::default())
        .await
        .unwrap();
    assert_eq!(count(&db).await, 1, "the blocked child's picture is gone");
    let root = runs(&db).claim().await.unwrap().unwrap();
    runs(&db)
        .finish_with(root.attempt.clone(), blocked(), RunOutcome::default())
        .await
        .unwrap();
    let out = sent(&db).await;
    assert_eq!(out.len(), 1);
    assert_eq!(body(&out[0]), json!({"text": "fallback"}));
    assert_eq!(count(&db).await, 0);
}
