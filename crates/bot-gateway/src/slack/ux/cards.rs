//! Pure progress/stop card copy and authorization helpers (no external I/O).
use crate::copy::Copy;
use bot_core::{id::PrincipalId, intake::RunProgress, profile::Snapshot, state::RunState};
use serde_json::{Value, json};

pub const STOP_CONFIRM: &str = "bot_stop_confirm";
pub const STOP_CONTINUE: &str = "bot_stop_continue";

pub(super) const STOP_ACK: &str = "🛑 Stop requested. I'll post the result below.";
pub(super) const STOP_RESUMED: &str = "▶️ Continuing without stopping.";
pub(super) const STOP_FINISHED: &str = "✔️ The task finished while waiting for confirmation.";
pub(super) const STOP_GONE: &str = "This task has already finished or the prompt has expired.";

const STEPS: [&str; 4] = [
    "Request received",
    "Loading context",
    "Drafting reply",
    "Sending",
];
const AUTO_SEND_NOTICE: &str = "Sent automatically";

/// Lowercase letters and digits only, so case, spaces, and punctuation do not matter.
fn fold(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Matches only standalone stop commands (built-in ones and the host's `extra`)
/// so normal questions containing stop words are not intercepted.
pub fn is_stop_phrase(text: &str, extra: &[String]) -> bool {
    const COMMANDS: [&str; 6] = [
        "stop",
        "cancel",
        "abort",
        "halt",
        "stopplease",
        "cancelplease",
    ];
    let text = text.split(AUTO_SEND_NOTICE).next().unwrap_or_default();
    let said = fold(text);
    !said.is_empty()
        && (COMMANDS.contains(&said.as_str()) || extra.iter().any(|word| fold(word) == said))
}

fn elapsed_label(secs: u64) -> String {
    if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

fn stepper(step: usize, stopped: bool, copy: &Copy) -> String {
    let now = if stopped { "🟥" } else { "🟨" };
    STEPS
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let mark = if i < step {
                "🟩"
            } else if i == step {
                now
            } else {
                "⬜"
            };
            format!("{mark} {}", copy.say(name))
        })
        .collect::<Vec<_>>()
        .join("  ›  ")
}

pub(super) fn stop_card_blocks(
    step: usize,
    doing: &str,
    elapsed_s: u64,
    stopped: bool,
    run_id: Option<&str>,
    copy: &Copy,
) -> (Vec<Value>, String) {
    let bar = stepper(step, stopped, copy);
    let time = elapsed_label(elapsed_s);
    let state = copy.fill(
        "{doing} · {time} elapsed",
        &[("doing", doing), ("time", &time)],
    );
    let (title, note) = if stopped {
        (
            "🛑 Stopped",
            "Nothing was posted. Ask again if you still need it.",
        )
    } else {
        ("⏳ Task in progress", "Stopping now discards the reply.")
    };
    let title = copy.say(title);
    let mut blocks = vec![
        json!({"type": "header", "text": {"type": "plain_text", "text": title, "emoji": true}}),
        json!({"type": "section", "text": {"type": "mrkdwn", "text": format!("{bar}\n\n{state}")}}),
    ];
    if let Some(id) = run_id
        && !stopped
    {
        blocks.push(json!({
            "type": "actions",
            "elements": [
                {
                    "type": "button",
                    "action_id": STOP_CONFIRM,
                    "style": "danger",
                    "text": {"type": "plain_text", "text": copy.say("Stop here"), "emoji": true},
                    "value": id
                },
                {
                    "type": "button",
                    "action_id": STOP_CONTINUE,
                    "text": {"type": "plain_text", "text": copy.say("Continue"), "emoji": true},
                    "value": id
                }
            ]
        }));
    }
    blocks.push(json!({
        "type": "context",
        "elements": [{"type": "mrkdwn", "text": copy.say(note)}]
    }));
    (blocks, format!("{title} — {doing}"))
}

/// Maps `RunProgress` to `(step, whether a progress card shows it, activity)`.
pub(super) fn describe_progress(
    progress: &RunProgress,
    elapsed_s: u64,
    copy: &Copy,
) -> (usize, bool, String) {
    let say = |text: &str| copy.say(text).to_owned();
    if progress.cancel_requested {
        return (2, true, say("Stopping"));
    }
    if progress.waiting_approval {
        return (2, true, say("Waiting for approval"));
    }
    if let Some(tool) = &progress.active_tool {
        let tool = copy.say(tool);
        return (
            2,
            true,
            copy.fill("Running tool: {tool}", &[("tool", tool)]),
        );
    }
    if let Some(agent) = &progress.active_agent {
        let agent = copy.say(agent.rsplit('/').next().unwrap_or(agent));
        return (
            2,
            true,
            copy.fill("Working as {agent}", &[("agent", agent)]),
        );
    }
    match progress.state {
        RunState::Ready => (0, false, say("Waiting in queue")),
        RunState::Retry => (2, true, say("Retrying")),
        RunState::Waiting => (2, true, say("Waiting on sub-task")),
        RunState::Leased if elapsed_s >= 15 => (2, true, say("Thinking deeply")),
        RunState::Leased => (2, true, say("Drafting reply")),
        RunState::Succeeded | RunState::Dead | RunState::Cancelled => {
            (3, false, say("Finishing up"))
        }
    }
}

pub(super) fn can_stop(
    snapshot: Option<&Snapshot>,
    actor: &PrincipalId,
    requester: &PrincipalId,
) -> bool {
    let Some(roles) = snapshot.and_then(|s| s.members.get(actor)) else {
        return false;
    };
    actor == requester
        || roles
            .iter()
            .any(|r| matches!(r.as_str(), "admin" | "owner"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_phrase_matches_only_exact_commands() {
        let extra = ["Halt now".to_owned(), "그만".to_owned()];
        for text in [
            "stop",
            "Cancel please",
            "STOP!",
            "  abort. ",
            "halt",
            "stop please Sent automatically · test",
            "halt NOW",
            "그만!",
        ] {
            assert!(is_stop_phrase(text, &extra), "{text}");
        }
        for text in [
            "stop this",
            "why is the server stopped",
            "don't stop",
            "",
            "그만두면 어때",
        ] {
            assert!(!is_stop_phrase(text, &extra), "{text}");
        }
        assert!(!is_stop_phrase("그만", &[]));
        assert!(!is_stop_phrase("", &["!".to_owned()]));
    }

    #[test]
    fn stepper_marks_done_current_and_stopped() {
        assert_eq!(
            stepper(2, false, &Copy::default()),
            "🟩 Request received  ›  🟩 Loading context  ›  🟨 Drafting reply  ›  ⬜ Sending"
        );
        assert_eq!(
            stepper(2, true, &Copy::default()),
            "🟩 Request received  ›  🟩 Loading context  ›  🟥 Drafting reply  ›  ⬜ Sending"
        );
    }

    #[test]
    fn describe_progress_prioritizes_cancel_approval_tool_and_agent() {
        let ready = RunProgress {
            state: RunState::Ready,
            cancel_requested: false,
            active_agent: None,
            active_tool: None,
            waiting_approval: false,
        };
        let told = |progress: &RunProgress, elapsed: u64| {
            let (_, shown, doing) = describe_progress(progress, elapsed, &Copy::default());
            (shown, doing)
        };
        assert!(!told(&ready, 0).0, "a queued run needs no card yet");
        let base = RunProgress {
            state: RunState::Leased,
            ..ready
        };
        assert_eq!(told(&base, 3), (true, "Drafting reply".into()));
        assert_eq!(told(&base, 20), (true, "Thinking deeply".into()));
        let with_agent = RunProgress {
            active_agent: Some("main/proxy".into()),
            ..base.clone()
        };
        assert_eq!(told(&with_agent, 5).1, "Working as proxy");
        let with_tool = RunProgress {
            active_tool: Some("proxy-stats.usage-chart".into()),
            ..with_agent.clone()
        };
        assert_eq!(
            told(&with_tool, 5).1,
            "Running tool: proxy-stats.usage-chart"
        );
        let waiting = RunProgress {
            waiting_approval: true,
            ..with_tool.clone()
        };
        assert_eq!(told(&waiting, 5).1, "Waiting for approval");
        let cancelling = RunProgress {
            cancel_requested: true,
            ..waiting
        };
        assert_eq!(told(&cancelling, 5).1, "Stopping");
    }

    #[test]
    fn can_stop_requires_current_membership_even_for_the_requester() {
        let mut snap = crate::testing::profile("personal")
            .member("slack:home/U1", &["member"])
            .member("slack:home/U2", &["admin"])
            .member("slack:home/U3", &["owner"])
            .member("slack:home/U4", &["member"])
            .build();
        let u1 = PrincipalId("slack:home/U1".into());
        let u2 = PrincipalId("slack:home/U2".into());
        let u3 = PrincipalId("slack:home/U3".into());
        let u4 = PrincipalId("slack:home/U4".into());
        assert!(can_stop(Some(&snap), &u1, &u1));
        assert!(can_stop(Some(&snap), &u2, &u1));
        assert!(can_stop(Some(&snap), &u3, &u1));
        assert!(!can_stop(Some(&snap), &u4, &u1));
        // Missing snapshot or revoked membership denies even the original requester.
        assert!(!can_stop(None, &u1, &u1));
        std::sync::Arc::make_mut(&mut snap).members.remove(&u1);
        assert!(!can_stop(Some(&snap), &u1, &u1));
    }
}
