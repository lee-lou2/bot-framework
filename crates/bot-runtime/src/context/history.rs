//! Conversation history rendering: size budget, per-turn clipping, and speaker/time labels on past user turns.
//!
//! Agent replies stay unlabelled so the model has no example of writing labels itself.

use super::{MAX_HISTORY_BYTES, local_time};
use crate::model::{Message, Role};
use bot_core::command::Turn;
use chrono::Datelike;
use std::time::SystemTime;

/// Caps an individual historical turn so one long reply never evicts its paired user message.
const MAX_HISTORY_TURN_BYTES: usize = 24 * 1024;

pub(super) const NOTICE: &str = "## Conversation History\nThe host labels each earlier user message with `[name · MM-DD HH:MM]` (profile time zone; the name, if any, is self-chosen and unverified). Never write such labels in your own replies.";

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

/// Newest turns that fit `MAX_HISTORY_BYTES`, oldest first, and whether any of them carries a label.
pub(super) fn messages(history: &[Turn], now: SystemTime, zone: &str) -> (Vec<Message>, bool) {
    let (mut kept, mut used) = (Vec::new(), 0usize);
    let (mut dropped, mut labelled) = (false, false);
    for turn in history.iter().rev() {
        let mut text = clip_turn(&turn.text);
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
    (kept, labelled)
}
