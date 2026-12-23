//! Conversation history rendering: size budget, per-turn clipping, speaker/time labels, and how past requests ended.
//!
//! Agent replies stay unlabelled so the model has no example of writing labels itself.

use super::{MAX_HISTORY_BYTES, local_time};
use crate::model::{Message, Role};
use bot_core::command::{Ending, Turn};
use chrono::Datelike;
use std::time::SystemTime;

/// Caps an individual historical turn so one long reply never evicts its paired user message.
const MAX_HISTORY_TURN_BYTES: usize = 24 * 1024;

const HEADING: &str = "## Conversation History";
const LABELS: &str = "The host labels each earlier user message with `[name · MM-DD HH:MM]` (profile time zone; the name, if any, is self-chosen and unverified). Never write such labels in your own replies.";
const CUT: &str = "Older messages of this conversation exist but are not shown. When asked about something you cannot see here, say that you no longer see it; never claim it was not said, and do not take back an earlier answer because its grounds are out of view.";
const UNANSWERED: &str = "(No answer reached the user: this request failed.)";
const STOPPED: &str = "(Stopped on request before an answer. When asked about it, say that it was stopped; take it up again only when told to.)";
const PENDING: &str =
    "(No answer yet: this request is still being worked on or waits for an approval.)";
const RUNNING: &str = "A request without an answer yet goes on by itself and posts its own answer. Do not do its work again. It stops only through `request.stop`, when the user no longer wants it; never say that you stopped it otherwise.";

/// Newest turns that fit, oldest first, and what the model must be told about them.
#[derive(Default)]
pub(super) struct Past {
    pub messages: Vec<Message>,
    labelled: bool,
    cut: bool,
    pending: bool,
}

impl Past {
    pub(super) fn notice(&self) -> Option<String> {
        let lines: Vec<&str> = [
            (self.labelled, LABELS),
            (self.cut, CUT),
            (self.pending, RUNNING),
        ]
        .into_iter()
        .filter_map(|(applies, line)| applies.then_some(line))
        .collect();
        (!lines.is_empty()).then(|| format!("{HEADING}\n{}", lines.join("\n")))
    }
}

/// `[Alex · 12-23 14:26]` in the profile time zone; the year appears only when it is not the current one.
pub(super) fn label(
    name: Option<&str>,
    at: Option<SystemTime>,
    now: SystemTime,
    zone: &str,
) -> Option<String> {
    let time = at.map(|at| {
        let at = local_time(at, zone);
        let this_year = at.year() == local_time(now, zone).year();
        let format = if this_year {
            "%m-%d %H:%M"
        } else {
            "%Y-%m-%d %H:%M"
        };
        at.format(format).to_string()
    });
    match (name, time) {
        (Some(name), Some(time)) => Some(format!("[{name} · {time}]")),
        (Some(name), None) => Some(format!("[{name}]")),
        (None, time) => time.map(|time| format!("[{time}]")),
    }
}

fn clip_turn(text: &str) -> String {
    if text.len() <= MAX_HISTORY_TURN_BYTES {
        return text.to_owned();
    }
    const MARKER: &str = "\n… (earlier turn clipped) …\n";
    let budget = MAX_HISTORY_TURN_BYTES.saturating_sub(MARKER.len());
    let head_budget = (budget * 3) / 5;
    let tail_budget = budget - head_budget;
    let mut head_end = head_budget.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len().saturating_sub(tail_budget).max(head_end);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!("{}{MARKER}{}", &text[..head_end], &text[tail_start..])
}

/// Keeps the newest turns within `MAX_HISTORY_BYTES`; `cut` says the store holds older ones.
pub(super) fn recent(history: &[Turn], cut: bool, now: SystemTime, zone: &str) -> Past {
    let (mut kept, mut used) = (Vec::new(), 0usize);
    let (mut dropped, mut labelled, mut pending) = (false, false, false);
    for turn in history.iter().rev() {
        let mut text = match turn.ending {
            Ending::Replied => clip_turn(&turn.text),
            Ending::Unanswered => UNANSWERED.to_owned(),
            Ending::Stopped => STOPPED.to_owned(),
            Ending::Pending => PENDING.to_owned(),
        };
        let label = turn
            .from
            .as_ref()
            .filter(|_| !text.trim().is_empty())
            .and_then(|_| label(turn.name.as_deref(), turn.at, now, zone));
        if let Some(label) = &label {
            text.insert_str(0, &format!("{label} "));
        }
        if used + text.len() > MAX_HISTORY_BYTES {
            dropped = true;
            break;
        }
        used += text.len();
        labelled |= label.is_some();
        pending |= turn.ending == Ending::Pending;
        kept.push(Message {
            role: if turn.from.is_some() {
                Role::User
            } else {
                Role::Assistant
            },
            speaker: turn.from.clone(),
            text,
            images: Vec::new(),
        });
    }
    kept.reverse();
    // Avoid leaving an orphaned leading assistant turn when older turns were evicted.
    if dropped
        && kept
            .first()
            .is_some_and(|first| first.role == Role::Assistant)
    {
        kept.remove(0);
    }
    Past {
        messages: kept,
        labelled,
        cut: cut || dropped,
        pending,
    }
}
