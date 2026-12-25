//! Pure progress and stop card copy (no external I/O).
use crate::copy::Copy;
use bot_core::{intake::RunProgress, state::RunState};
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

fn elapsed_label(secs: u64, copy: &Copy) -> String {
    let (minutes, seconds) = ((secs / 60).to_string(), (secs % 60).to_string());
    let text = if secs >= 60 {
        "{minutes}m {seconds}s"
    } else {
        "{seconds}s"
    };
    copy.fill(text, &[("minutes", &minutes), ("seconds", &seconds)])
}

fn stepper(step: usize, copy: &Copy) -> String {
    STEPS
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let mark = if i < step {
                "🟩"
            } else if i == step {
                "🟨"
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
    run_id: &str,
    copy: &Copy,
) -> (Vec<Value>, String) {
    let bar = stepper(step, copy);
    let time = elapsed_label(elapsed_s, copy);
    let state = copy.fill(
        "{doing} · {time} elapsed",
        &[("doing", doing), ("time", &time)],
    );
    let title = copy.say("⏳ Task in progress");
    let blocks = vec![
        json!({"type": "header", "text": {"type": "plain_text", "text": title, "emoji": true}}),
        json!({"type": "section", "text": {"type": "mrkdwn", "text": format!("{bar}\n\n{state}")}}),
        json!({
            "type": "actions",
            "elements": [
                {
                    "type": "button",
                    "action_id": STOP_CONFIRM,
                    "style": "danger",
                    "text": {"type": "plain_text", "text": copy.say("Stop here"), "emoji": true},
                    "value": run_id
                },
                {
                    "type": "button",
                    "action_id": STOP_CONTINUE,
                    "text": {"type": "plain_text", "text": copy.say("Continue"), "emoji": true},
                    "value": run_id
                }
            ]
        }),
        json!({
            "type": "context",
            "elements": [{"type": "mrkdwn", "text": copy.say("Stopping now discards the reply.")}]
        }),
    ];
    (blocks, format!("{title} — {doing}"))
}

/// A stopped run is over: the notice says so and never what the run was doing.
pub(super) fn stopped_blocks(copy: &Copy) -> (Vec<Value>, String) {
    let title = copy.say("🛑 Stopped");
    let note = copy.say("Nothing was posted. Ask again if you still need it.");
    let blocks = vec![
        json!({"type": "section", "text": {"type": "plain_text", "text": title, "emoji": true}}),
        json!({"type": "context", "elements": [{"type": "mrkdwn", "text": note}]}),
    ];
    (blocks, format!("{title} {note}"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stepper_marks_done_and_current() {
        assert_eq!(
            stepper(2, &Copy::default()),
            "🟩 Request received  ›  🟩 Loading context  ›  🟨 Drafting reply  ›  ⬜ Sending"
        );
    }

    #[test]
    fn a_stopped_run_is_not_shown_as_still_working() {
        let (blocks, fallback) = stopped_blocks(&Copy::default());
        assert_eq!(
            fallback,
            "🛑 Stopped Nothing was posted. Ask again if you still need it."
        );
        let shown = serde_json::to_string(&blocks).unwrap();
        for step in STEPS {
            assert!(!shown.contains(step), "{step}");
        }
        assert!(blocks.iter().all(|b| b["type"] != "actions"));
    }

    #[test]
    fn describe_progress_prioritizes_cancel_approval_tool_and_agent() {
        let ready = RunProgress {
            state: RunState::Ready,
            cancel_requested: false,
            active_agent: None,
            active_tool: None,
            waiting_approval: false,
            acted: false,
            replies: Default::default(),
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
}
