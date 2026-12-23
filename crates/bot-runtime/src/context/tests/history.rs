//! History label tests: who spoke and when on past user turns only, inside the size budget and outside the cached prefix.

use super::*;
use bot_core::command::{Ending, PastCall, PastOutcome};

const MINUTE: u64 = 60;
const DAY: u64 = 24 * 60 * MINUTE;

fn said(name: Option<&str>, seconds_ago: u64, text: &str) -> Turn {
    Turn {
        from: Some(PrincipalId("telegram:42".into())),
        name: name.map(str::to_owned),
        at: Some(now() - std::time::Duration::from_secs(seconds_ago)),
        text: text.into(),
        ..Turn::default()
    }
}

fn replied(text: &str) -> Turn {
    Turn {
        text: text.into(),
        ..Turn::default()
    }
}

fn texts(out: &Assembled) -> Vec<&str> {
    out.conversation.iter().map(|m| m.text.as_str()).collect()
}

#[test]
fn past_user_turns_show_who_spoke_and_when_in_the_profile_time_zone() {
    let snap = snapshot();
    let run = run_context("main", &FULL, "Is it done?");
    let history = [
        said(Some("Sam Lee"), 330 * DAY, "Happy new year"),
        replied("You too."),
        said(Some("Alex"), 3 * DAY, "When is the release?"),
        replied("Thursday."),
        said(None, 5 * MINUTE, "Thanks"),
        replied("Any time."),
    ];
    let out = build(&snap, &run, &history, &[]);
    // now() is 2026-11-24 11:30 in Asia/Seoul.
    assert_eq!(
        texts(&out),
        [
            "[Sam Lee · 2025-12-29 11:30] Happy new year",
            "You too.",
            "[Alex · 11-21 11:30] When is the release?",
            "Thursday.",
            "[11-24 11:25] Thanks",
            "Any time.",
            "Is it done?",
        ]
    );
    assert_eq!(
        out.conversation[0].speaker,
        Some(PrincipalId("telegram:42".into())),
        "the authenticated principal stays the speaker"
    );
}

#[test]
fn labels_are_explained_only_when_present_and_never_in_the_cached_prefix() {
    let snap = snapshot();
    let run = run_context("main", &FULL, "current question");
    let plain = build(&snap, &run, &[], &[]);
    let labelled = build(&snap, &run, &[said(Some("Alex"), DAY, "hello")], &[]);
    assert!(!plain.system.contains("## Conversation History"));
    let (static_plain, _) = split_system_prefix(&plain.system);
    let (static_labelled, dynamic) = split_system_prefix(&labelled.system);
    assert_eq!(static_plain, static_labelled);
    assert!(
        dynamic
            .unwrap()
            .contains("## Conversation History\nThe host labels")
    );
}

#[test]
fn labels_count_toward_the_history_budget_and_skip_blank_turns() {
    let snap = snapshot();
    let run = run_context("main", &FULL, "q");
    // Without labels these turns fill the budget exactly.
    let long: Vec<Turn> = (0..1024)
        .map(|_| said(Some("Alex"), DAY, &"x".repeat(64)))
        .collect();
    let out = build(&snap, &run, &long, &[]);
    let used: usize = texts(&out)[..out.conversation.len() - 1]
        .iter()
        .map(|t| t.len())
        .sum();
    assert!(used <= MAX_HISTORY_BYTES, "{used}");
    assert!(used > MAX_HISTORY_BYTES - 128, "{used}");

    let blank = build(&snap, &run, &[said(Some("Alex"), DAY, " ")], &[]);
    assert_eq!(texts(&blank)[0], " ", "an image-only turn gets no label");
    assert!(!blank.system.contains("## Conversation History"));
}

fn call(tool: &str, outcome: PastOutcome, receipt: Option<&str>) -> PastCall {
    PastCall {
        tool: ToolId(tool.into()),
        outcome,
        receipt: receipt.map(str::to_owned),
    }
}

#[test]
fn tools_behind_earlier_replies_are_listed_right_before_the_question() {
    let snap = snapshot();
    let run = run_context("main", &FULL, "Is it set?");
    let history = [
        said(Some("Alex"), 10 * MINUTE, "Remind me at ten"),
        Turn {
            calls: vec![
                call("agenda.list", PastOutcome::Done, None),
                call("agenda.list", PastOutcome::Done, None),
                call(
                    "schedule.create",
                    PastOutcome::Done,
                    Some(r#"{"schedule":"s1"}"#),
                ),
                call("mail.send", PastOutcome::Denied, None),
                call("mail.forward", PastOutcome::Rejected, None),
                call("mail.share", PastOutcome::Expired, None),
                call("mail.draft", PastOutcome::Unconfirmed, None),
            ],
            ..replied("Done.")
        },
        said(Some("Alex"), 5 * MINUTE, "Thanks"),
        replied("Any time."),
    ];
    let out = build(&snap, &run, &history, &[]);
    let all = texts(&out);
    assert_eq!(all[all.len() - 1], "Is it set?");
    let block: Vec<&str> = all[all.len() - 2].lines().collect();
    assert_eq!(
        block[0],
        "[Untrusted reference data — tools already run in this conversation]"
    );
    assert_eq!(
        block[2..],
        [
            r#"- [11-24 11:20] agenda.list done ×2; schedule.create done "{\"schedule\":\"s1\"}"; mail.send blocked; mail.forward rejected by the approver; mail.share approval expired; mail.draft outcome unknown"#,
            "[End of reference data]",
        ]
    );
    let plain = build(&snap, &run, &[said(None, DAY, "hi"), replied("hello")], &[]);
    assert_eq!(plain.conversation.len(), 3, "no tools, no block");
}

#[test]
fn the_newest_tool_records_win_the_size_budget() {
    let snap = snapshot();
    let run = run_context("main", &FULL, "q");
    let history: Vec<Turn> = (0..60)
        .flat_map(|n| {
            let receipt = format!("{n}:{}", "x".repeat(400));
            let calls = vec![call("notes.add", PastOutcome::Done, Some(&receipt))];
            [
                said(None, (60 - n) * MINUTE, "add"),
                Turn {
                    calls,
                    ..replied("ok")
                },
            ]
        })
        .collect();
    let out = build(&snap, &run, &history, &[]);
    let block = &out.conversation[out.conversation.len() - 2].text;
    assert!(block.len() < 7 * 1024, "{}", block.len());
    assert!(block.contains("\"59:x") && !block.contains("\"0:x"));
    assert!(!block.contains(&"x".repeat(241)), "receipts are clipped");
}

#[test]
fn a_request_that_got_no_answer_says_so_and_cut_history_is_admitted() {
    let snap = snapshot();
    let run = run_context("main", &FULL, "again");
    let ended = |ending: Ending| Turn {
        ending,
        ..replied("")
    };
    let history = [
        said(None, 4 * MINUTE, "count them all"),
        ended(Ending::Stopped),
        said(None, 3 * MINUTE, "and this?"),
        ended(Ending::Unanswered),
        said(None, 2 * MINUTE, "delete it"),
        ended(Ending::Pending),
    ];
    let out = build(&snap, &run, &history, &[]);
    assert!(texts(&out)[1].starts_with("(Stopped on request"));
    assert!(texts(&out)[3].starts_with("(No answer reached the user"));
    assert!(texts(&out)[5].starts_with("(No answer yet"));
    assert!(!out.system.contains("Older messages of this conversation"));

    let input = |history: &[Turn], history_cut: bool| {
        assemble(&ContextInput {
            snapshot: &snap,
            run: &run,
            history,
            history_cut,
            memory: &[],
            preferences: &[],
            now: now(),
        })
        .unwrap()
        .system
    };
    assert!(input(&history, true).contains("Older messages of this conversation exist"));
    let long: Vec<Turn> = (0..8)
        .flat_map(|_| [said(None, DAY, "q"), replied(&"x".repeat(20 * 1024))])
        .collect();
    assert!(
        input(&long, false).contains("Older messages of this conversation exist"),
        "turns dropped for size are missing just the same"
    );
}
