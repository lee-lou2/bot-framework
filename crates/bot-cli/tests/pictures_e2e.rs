//! A tool's pictures reach the person with the reply, end to end: chats, schedules, wakes, child agents, stops and
//! delivery retries, with the whole bot running over PostgreSQL and a real stdio tool in `srt`.

mod pictures_support;
mod process_support;
mod skill_authoring_support;

use bot_gateway::testing::slack::{Scripted, dm_frame};
use pictures_support::{Call, PictureBot};
use serde_json::{Value, json};
use skill_authoring_support::Turn;
use std::time::Duration;

const NOTE: &str = "A file could not be attached to this reply.";

fn call(prefix: &str, args: Value) -> Turn {
    Turn::CallTool {
        prefix: prefix.into(),
        args,
    }
}

fn take(tag: &str, shots: u32) -> Turn {
    call("capture_take", json!({"tag": tag, "shots": shots}))
}

fn say(text: impl Into<String>) -> Turn {
    Turn::Reply(text.into())
}

fn shape(posts: &[Call]) -> Vec<(&str, String, Option<String>)> {
    posts
        .iter()
        .map(|c| (c.method.as_str(), c.text(), c.shot()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_picture_is_a_photo_captioned_with_the_answer() {
    let Some(mut rig) = PictureBot::start().await else {
        return;
    };
    rig.llm.push([take("one", 1), say("Here is the page.")]);
    rig.say("show me the page");
    rig.settle(1).await;
    let posts = rig.tg.posts();
    assert_eq!(
        shape(&posts),
        [(
            "sendPhoto",
            "Here is the page.".to_owned(),
            Some("shot-one-1".to_owned())
        )]
    );
    assert!(posts[0].body.contains("filename=\"picture-1.png\""));

    let seen = rig.llm.take_seen();
    let results = PictureBot::tool_results(&seen);
    assert!(
        results.contains("[picture 1 goes to the person with your reply]"),
        "{results}"
    );
    for request in &seen {
        let sent = serde_json::to_string(&request.messages).unwrap();
        assert!(
            !sent.contains("iVBOR") && !sent.contains("shot-one"),
            "the model got picture bytes: {sent}"
        );
    }
    assert_eq!(rig.held_pictures(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn several_pictures_or_a_long_answer_send_the_text_first() {
    let Some(mut rig) = PictureBot::start().await else {
        return;
    };
    rig.llm.push([take("two", 2), say("Both pages.")]);
    rig.say("show me both");
    rig.settle(1).await;
    assert_eq!(
        shape(&rig.tg.posts()),
        [
            ("sendMessage", "Both pages.".to_owned(), None),
            ("sendPhoto", String::new(), Some("shot-two-1".to_owned())),
            ("sendPhoto", String::new(), Some("shot-two-2".to_owned())),
        ]
    );

    let long = "word ".repeat(300).trim_end().to_owned();
    rig.llm.push([take("long", 1), say(long.clone())]);
    rig.say("show me the long one");
    rig.settle(2).await;
    let posts = rig.tg.posts();
    assert_eq!(
        shape(&posts[3..]),
        [
            ("sendMessage", long, None),
            ("sendPhoto", String::new(), Some("shot-long-1".to_owned())),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_agents_picture_reaches_the_person() {
    let Some(mut rig) = PictureBot::start().await else {
        return;
    };
    rig.llm.push([
        call(
            "delegate",
            json!({"agent": "main/looker", "instruction": "take a picture"}),
        ),
        take("child", 1),
        say("Picture taken."),
        say("The looker found it."),
    ]);
    rig.say("ask the looker");
    rig.settle(2).await;
    assert_eq!(
        shape(&rig.tg.posts()),
        [(
            "sendPhoto",
            "The looker found it.".to_owned(),
            Some("shot-child-1".to_owned())
        )]
    );
    assert_eq!(rig.held_pictures(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_schedule_and_a_wake_deliver_their_pictures() {
    let Some(mut rig) = PictureBot::start().await else {
        return;
    };
    // Far enough ahead that a slow machine still creates it in the future.
    let at = (chrono::Utc::now() + chrono::Duration::seconds(15))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    rig.llm.push([
        call(
            "schedule_create",
            json!({"instruction": "take a photo", "at": at}),
        ),
        say("Scheduled."),
        take("cron", 1),
        say("Your scheduled page."),
    ]);
    rig.say("do it in a moment");
    rig.until("the schedule was never created", |r| {
        r.count("select count(*) from {s}.bot_user_schedules") == 1
    })
    .await;
    rig.until("the scheduled picture never arrived", |r| {
        r.tg.posts().iter().any(|c| c.shot().is_some())
    })
    .await;
    rig.settle(2).await;
    assert_eq!(
        shape(&rig.tg.posts()),
        [
            ("sendMessage", "Scheduled.".to_owned(), None),
            (
                "sendPhoto",
                "Your scheduled page.".to_owned(),
                Some("shot-cron-1".to_owned())
            ),
        ]
    );

    rig.llm.push([
        call("capture_later", json!({"seconds": 6})),
        say("I will look again."),
        take("wake", 1),
        say("Looked again."),
    ]);
    rig.say("check later");
    rig.until("the wake's picture never arrived", |r| {
        r.tg.posts()
            .iter()
            .any(|c| c.shot().as_deref() == Some("shot-wake-1"))
    })
    .await;
    rig.settle(4).await;
    let posts = rig.tg.posts();
    assert_eq!(
        shape(&posts[2..]),
        [
            ("sendMessage", "I will look again.".to_owned(), None),
            (
                "sendPhoto",
                "Looked again.".to_owned(),
                Some("shot-wake-1".to_owned())
            ),
        ]
    );
    assert_eq!(rig.held_pictures(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_request_sends_no_picture() {
    let Some(mut rig) = PictureBot::start().await else {
        return;
    };
    rig.llm.push([
        take("stopped", 1),
        Turn::Slow {
            delay: Duration::from_secs(3),
            reply: "Too late.".into(),
        },
    ]);
    rig.say("show me slowly");
    rig.until("the tool result never reached the model", |r| {
        r.llm.seen_count() >= 2
    })
    .await;
    assert_eq!(rig.held_pictures(), 1, "held while the run is alive");
    rig.say("halt now");
    rig.until("the stop never took", |r| {
        r.count("select count(*) from {s}.bot_runs where state = 'cancelled'") == 1
    })
    .await;
    // Past the model's late answer.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let posts = rig.tg.posts();
    assert!(
        posts
            .iter()
            .all(|c| c.method == "sendMessage" && c.text() != "Too late."),
        "{posts:?}"
    );
    assert_eq!(rig.held_pictures(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rate_limited_upload_is_retried_without_repeating_anything() {
    let Some(mut rig) = PictureBot::start().await else {
        return;
    };
    rig.tg.fail_next(
        "sendPhoto",
        429,
        json!({"ok": false, "error_code": 429, "description": "slow down", "parameters": {"retry_after": 1}}),
    );
    rig.llm.push([take("retry", 2), say("Two of them.")]);
    rig.say("show me two");
    rig.until("the retried upload never arrived", |r| {
        r.tg.calls(&["sendPhoto"]).len() == 3
    })
    .await;
    rig.settle(1).await;
    let posts = rig.tg.posts();
    assert_eq!(
        shape(&posts),
        [
            ("sendMessage", "Two of them.".to_owned(), None),
            ("sendPhoto", String::new(), Some("shot-retry-1".to_owned())),
            ("sendPhoto", String::new(), Some("shot-retry-1".to_owned())),
            ("sendPhoto", String::new(), Some("shot-retry-2".to_owned())),
        ],
        "the first upload was refused and only it was sent again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slack_gets_the_file_and_keeps_the_text_without_the_upload_scope() {
    let Some(mut rig) = PictureBot::start().await else {
        return;
    };
    rig.llm.push([take("slack", 1), say("**Done**")]);
    rig.slack
        .push(dm_frame(
            "e1",
            "T1",
            "D1",
            "U1",
            "1700000000.000100",
            "photo please",
        ))
        .await;
    rig.until("the file never arrived", |r| !r.slack.uploads().is_empty())
        .await;
    rig.settle(1).await;
    let uploads = rig.slack.uploads();
    assert_eq!(uploads.len(), 1);
    assert!(uploads[0].ends_with(b"shot-slack-1"), "{:?}", uploads[0]);
    let done = &rig.slack.calls("files.completeUploadExternal")[0].body;
    assert_eq!(
        (
            done["channel_id"].as_str(),
            done["initial_comment"].as_str()
        ),
        (Some("D1"), Some("*Done*"))
    );

    rig.slack.script(
        "files.getUploadURLExternal",
        Scripted::Json(json!({"ok": false, "error": "missing_scope"})),
    );
    rig.llm.push([take("noscope", 1), say("Here again.")]);
    rig.slack
        .push(dm_frame(
            "e2",
            "T1",
            "D1",
            "U1",
            "1700000000.000200",
            "once more",
        ))
        .await;
    rig.until("the text never arrived", |r| {
        r.slack
            .calls("chat.postMessage")
            .iter()
            .any(|c| c.body.to_string().contains(NOTE))
    })
    .await;
    rig.settle(2).await;
    assert_eq!(rig.slack.uploads().len(), 1, "no second upload");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_the_guard_blocks_goes_without_the_picture() {
    let guard =
        "patterns:\n  - {code: forbidden_word, severity: hard, pattern: \"FORBIDDENWORD\"}\n";
    let Some(mut rig) = PictureBot::start_with(&[("guard.yaml", guard)]).await else {
        return;
    };
    rig.llm.push([
        take("blocked", 1),
        say("Here: FORBIDDENWORD"),
        say("Again: FORBIDDENWORD"),
    ]);
    rig.say("show me the page");
    rig.settle(1).await;
    let posts = rig.tg.posts();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(posts[0].method, "sendMessage");
    assert!(!posts[0].text().contains("FORBIDDENWORD"), "{posts:?}");
    assert_eq!(rig.held_pictures(), 0);
    assert_eq!(
        rig.count(
            "select count(*) from {s}.bot_runs where result::jsonb -> 'guard' ->> 'outcome' = 'blocked'"
        ),
        1,
        "the guard did block it"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follow_up_taking_over_a_capture_takes_its_own_picture() {
    let Some(mut rig) = PictureBot::start().await else {
        return;
    };
    rig.llm.push([
        take("first", 1),
        Turn::Slow {
            delay: Duration::from_secs(6),
            reply: "old".into(),
        },
        take("again", 1),
        say("Here it is."),
    ]);
    rig.say("show me the page");
    rig.until("the first capture never finished", |r| {
        r.count("select count(*) from {s}.bot_calls where state = 'done'") == 1
    })
    .await;
    rig.say("the whole page please");
    rig.until("the follow-up never finished", |r| {
        r.count("select count(*) from {s}.bot_runs where state = 'succeeded'") == 1 && r.busy() == 0
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        rig.count("select count(*) from {s}.bot_runs where state = 'cancelled'"),
        1,
        "taken over"
    );
    assert_eq!(
        shape(&rig.tg.posts()),
        [(
            "sendPhoto",
            "Here it is.".to_owned(),
            Some("shot-again-1".to_owned())
        )]
    );
    // The capture that went with the taken-over request is not reported as already done.
    let asked: Vec<String> = rig
        .llm
        .take_seen()
        .iter()
        .map(|request| serde_json::to_string(&request.messages).unwrap())
        .filter(|sent| sent.contains("the whole page please"))
        .collect();
    assert!(!asked[0].contains("capture.take done"), "{}", asked[0]);
    assert_eq!(rig.held_pictures(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slack_without_the_upload_scope_says_once_that_files_are_missing() {
    let Some(mut rig) = PictureBot::start().await else {
        return;
    };
    for _ in 0..2 {
        rig.slack.script(
            "files.getUploadURLExternal",
            Scripted::Json(json!({"ok": false, "error": "missing_scope"})),
        );
    }
    rig.llm.push([take("two", 2), say("Both pages are below.")]);
    rig.slack
        .push(dm_frame(
            "e1",
            "T1",
            "D1",
            "U1",
            "1700000000.000100",
            "show both",
        ))
        .await;
    rig.until("the note never arrived", |r| {
        r.slack
            .calls("chat.postMessage")
            .iter()
            .any(|c| c.body.to_string().contains(NOTE))
    })
    .await;
    rig.settle(1).await;
    // Past the progress watcher, which would report a lost reply.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let posts: Vec<String> = rig
        .slack
        .calls("chat.postMessage")
        .iter()
        .map(|c| c.body["blocks"][0]["text"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(posts, ["Both pages are below.", NOTE]);
    assert_eq!(
        rig.count("select count(*) from {s}.bot_outbox where state <> 'confirmed'"),
        0
    );
}
