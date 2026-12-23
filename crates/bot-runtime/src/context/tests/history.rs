//! History label tests: who spoke and when on past user turns only, inside the size budget and outside the cached prefix.

use super::*;

const MINUTE: u64 = 60;
const DAY: u64 = 24 * 60 * MINUTE;

fn said(name: Option<&str>, seconds_ago: u64, text: &str) -> Turn {
    Turn {
        from: Some(PrincipalId("telegram:42".into())),
        name: name.map(str::to_owned),
        at: Some(now() - std::time::Duration::from_secs(seconds_ago)),
        text: text.into(),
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
