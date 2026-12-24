//! Access kept in the database, end to end: a real `bot serve` (gateway, worker, scheduler) over PostgreSQL, a fake
//! Telegram Bot API, a fake model, and `bot access` from another process. Needs `BOT_TEST_DATABASE_URL`.
mod access_support;
mod process_support;
mod skill_authoring_support;

use access_support::*;
use serde_json::json;
use skill_authoring_support::{Turn, tool_outputs};
use std::sync::Arc;
use tokio::sync::Notify;

fn kim() -> String {
    format!("telegram:{KIM}")
}

fn held(then: Turn) -> (Turn, Arc<Notify>, Arc<Notify>) {
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let turn = Turn::Held {
        arrived: arrived.clone(),
        release: release.clone(),
        then: Box::new(then),
    };
    (turn, arrived, release)
}

fn eval(expression: &str) -> Turn {
    call("math_eval", json!({"expression": expression}))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_is_let_in_by_chat_and_every_change_applies_without_a_restart() {
    let Some(rig) = Rig::start().await else {
        return;
    };

    // A stranger is ignored and noted as a knock; the model never hears of them.
    rig.dm(KIM, "Kim", "hello");
    rig.row(
        "select principal || '|' || name || '|' || count from bot_access_knocks",
        &format!("{}|Kim|1", kim()),
    )
    .await;
    assert!(rig.messages_to(KIM).is_empty());
    assert_eq!(rig.requests_so_far(), 0);
    let listed = rig.cli(&["list", "--profile", "personal"]);
    assert!(
        listed.contains(&kim()) && listed.contains("Kim") && listed.contains("Waiting"),
        "{listed}"
    );

    // The owner grants by chat: the card names the person and every change, and nothing happens before approval.
    rig.script([
        call(
            "access_grant",
            json!({"person": "Kim", "features": {"calculator": "read"}}),
        ),
        say("Kim can use the calculator now."),
    ]);
    rig.dm(OWNER, "Owner", "let Kim use the calculator");
    let card = rig.card(OWNER, 0).await;
    for part in [
        kim().as_str(),
        "Kim",
        "Calculator",
        "no access → read only",
        "member",
        "adds a new person",
        "not verified",
    ] {
        assert!(card.text.contains(part), "{part} in {}", card.text);
    }
    assert_eq!(rig.sql("select count(*) from bot_access_people"), "0");
    rig.press(OWNER, &card);
    rig.told(OWNER, "Kim can use the calculator now.").await;
    assert_eq!(
        rig.sql("select principal || '|' || name || '|' || array_to_string(roles, ',') from bot_access_people"),
        format!("{}|Kim|member", kim())
    );

    // Known only to the database, Kim is served and the next message has the tool.
    let before = rig.requests_so_far();
    rig.script([eval("2+3"), say("It is five.")]);
    rig.dm(KIM, "Kim", "what is 2+3");
    rig.told(KIM, "It is five.").await;
    let first = rig.request(before).await;
    assert!(has_tool(&first, "math_eval"), "{:?}", first.tool_names);
    assert!(!has_tool(&first, "access_"), "{:?}", first.tool_names);
    assert_eq!(
        access_line(&first),
        "- access: Calculator=read, Reminders=write"
    );
    let second = rig.request(before + 1).await;
    assert!(
        tool_outputs(&second).contains('5'),
        "{}",
        tool_outputs(&second)
    );

    // A revoke from another process stops the next call of a run that is already going.
    let before = rig.requests_so_far();
    let (hold, arrived, release) = held(eval("7*7"));
    rig.script([eval("2*3"), hold, say("I could not do the second one.")]);
    rig.dm(KIM, "Kim", "compute twice");
    arrived.notified().await;
    rig.cli(&[
        "revoke",
        "--profile",
        "personal",
        "--person",
        &kim(),
        "--feature",
        "calculator=none",
    ]);
    release.notify_one();
    rig.told(KIM, "I could not do the second one.").await;
    let last = rig.request(before + 2).await;
    let outputs = tool_outputs(&last);
    assert!(outputs.contains('6'), "the first call ran: {outputs}");
    assert!(!outputs.contains("49"), "the second did not: {outputs}");
    assert!(outputs.contains("denied"), "{outputs}");

    // Kim's next message no longer offers the tool.
    let before = rig.requests_so_far();
    rig.script([say("I cannot calculate for you.")]);
    rig.dm(KIM, "Kim", "and now?");
    rig.told(KIM, "I cannot calculate for you.").await;
    let next = rig.request(before).await;
    assert!(!has_tool(&next, "math_eval"), "{:?}", next.tool_names);
    assert_eq!(
        access_line(&next),
        "- access: Calculator=none, Reminders=write"
    );

    // A pending approval cannot run once its requester loses the scope, whether they stay a member or not.
    for (number, lose, told) in [
        (
            0,
            json!({"person": "Kim", "features": {"reminders": "read"}}),
            "Kim cannot make reminders.",
        ),
        (1, json!({"person": "Kim"}), "Kim is removed."),
    ] {
        if number == 1 {
            rig.cli(&[
                "grant",
                "--profile",
                "personal",
                "--person",
                &kim(),
                "--feature",
                "reminders=write",
            ]);
            rig.settle().await;
        }
        rig.script([call(
            "schedule_create",
            json!({"instruction": "say hi", "at": next_month()}),
        )]);
        rig.dm(KIM, "Kim", &format!("remind me to say hi, try {number}"));
        let pending = rig.card(KIM, number).await;
        rig.script([call("access_revoke", lose), say(told)]);
        rig.dm(OWNER, "Owner", &format!("take it away, try {number}"));
        rig.told(OWNER, told).await;
        let toasts = rig.toasts().len();
        rig.press(KIM, &pending);
        until_more_toasts(&rig, toasts).await;
        let expected = if number == 0 {
            "no longer valid"
        } else {
            "registered"
        };
        let last = rig.toasts().last().cloned().unwrap_or_default();
        assert!(last.contains(expected), "{expected} in {last}");
        assert_eq!(rig.sql("select count(*) from bot_user_schedules"), "0");
        assert_eq!(
            rig.sql("select count(*) from bot_approvals where state = 'approved'"),
            "0"
        );
    }
    assert_eq!(rig.sql("select count(*) from bot_access_people"), "0");

    // Removed, Kim is a stranger again.
    let before = rig.requests_so_far();
    rig.dm(KIM, "Kim", "hello again");
    rig.row(
        "select count::text from bot_access_knocks where principal = 'telegram:222000002'",
        "2",
    )
    .await;
    assert_eq!(rig.requests_so_far(), before);
    rig.shutdown().await;
}

async fn until_more_toasts(rig: &Rig, seen: usize) {
    let start = std::time::Instant::now();
    while rig.toasts().len() <= seen {
        assert!(start.elapsed().as_secs() < 30, "no toast");
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn schedules_and_child_agents_obey_a_later_revoke() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    rig.cli(&[
        "grant",
        "--profile",
        "personal",
        "--person",
        &kim(),
        "--name",
        "Kim",
        "--feature",
        "calculator=read",
    ]);
    rig.settle().await;

    // Kim creates two schedules, one once and one daily, approving each.
    for (at, args) in [
        json!({"instruction": "compute once", "at": next_month()}),
        json!({"instruction": "compute daily", "cron": "0 9 * * *"}),
    ]
    .into_iter()
    .enumerate()
    {
        rig.script([call("schedule_create", args), say(&format!("saved {at}"))]);
        rig.dm(KIM, "Kim", &format!("schedule number {at}"));
        let card = rig.card(KIM, at).await;
        rig.press(KIM, &card);
        rig.told(KIM, &format!("saved {at}")).await;
    }
    assert_eq!(rig.sql("select count(*) from bot_user_schedules"), "2");

    // Taking the calculator away leaves the schedule, which now runs without it.
    rig.script([
        call(
            "access_revoke",
            json!({"person": kim(), "features": {"calculator": "none"}}),
        ),
        say("Kim cannot calculate any more."),
    ]);
    rig.dm(OWNER, "Owner", "stop Kim calculating");
    rig.told(OWNER, "Kim cannot calculate any more.").await;
    let before = rig.requests_so_far();
    rig.script([say("I have no calculator for this one.")]);
    rig.sql(
        "update bot_user_schedules set at_ms = bot_now_ms() - 1000, next_ms = bot_now_ms() - 1000,
         cursor_ms = bot_now_ms() - 60000 where cron is null",
    );
    rig.told(KIM, "I have no calculator for this one.").await;
    let fired = rig.request(before).await;
    assert!(!has_tool(&fired, "math_eval"), "{:?}", fired.tool_names);
    assert_eq!(
        access_line(&fired),
        "- access: Calculator=none, Reminders=write"
    );

    // Blocking Kim entirely closes the daily schedule instead of running it.
    rig.script([
        call("access_revoke", json!({"person": kim()})),
        say("Kim is gone."),
    ]);
    rig.dm(OWNER, "Owner", "remove Kim");
    rig.told(OWNER, "Kim is gone.").await;
    let before = rig.requests_so_far();
    rig.sql(
        "update bot_user_schedules set next_ms = bot_now_ms() - 1000, cursor_ms = bot_now_ms() - 90000000
         where cron is not null",
    );
    rig.row(
        "select state from bot_user_schedules where cron is not null",
        "closed",
    )
    .await;
    assert_eq!(rig.requests_so_far(), before, "nothing ran");

    // A delegated child obeys too: a revoke while it works denies its next call.
    rig.cli(&[
        "grant",
        "--profile",
        "personal",
        "--person",
        &kim(),
        "--role",
        "member",
        "--feature",
        "calculator=read",
    ]);
    rig.settle().await;
    let (hold, arrived, release) = held(eval("20+2"));
    let before = rig.requests_so_far();
    rig.script([
        call(
            "delegate",
            json!({"agent": "main/helper", "instruction": "compute both"}),
        ),
        eval("10+1"),
        hold,
        say("The helper is done."),
        say("All done."),
    ]);
    rig.dm(KIM, "Kim", "ask the helper");
    arrived.notified().await;
    rig.cli(&[
        "revoke",
        "--profile",
        "personal",
        "--person",
        &kim(),
        "--feature",
        "calculator=none",
    ]);
    release.notify_one();
    rig.told(KIM, "All done.").await;
    let child = rig.request(before + 1).await;
    assert!(has_tool(&child, "math_eval"), "{:?}", child.tool_names);
    let after = rig.request(before + 3).await;
    let outputs = tool_outputs(&after);
    assert!(outputs.contains("11"), "the first call ran: {outputs}");
    assert!(!outputs.contains("22"), "the second did not: {outputs}");
    assert!(outputs.contains("denied"), "{outputs}");
    rig.shutdown().await;
}
