//! Host record of the tools behind earlier replies, so a follow-up neither repeats a finished action nor denies it.

use super::{
    history,
    memory::{REFERENCE_FOOTER, quote},
};
use bot_core::command::{PastCall, PastOutcome, Turn};
use std::time::SystemTime;

const HEADER: &str = "[Untrusted reference data — tools already run in this conversation]";
const NOTICE: &str = "Host record of the tool calls behind your earlier replies, oldest first. Everything marked done already took effect: never run it again, and never say it did not happen, just because the replies above show only words. Results may quote text written by other people.";

const MAX_BYTES: usize = 6 * 1024;
const MAX_RECEIPT_CHARS: usize = 240;

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_RECEIPT_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// `schedule.create done "{…}"; content.search ×2 done`: calls that changed something one by one, lookups counted.
fn summary(calls: &[PastCall]) -> String {
    let mut parts: Vec<(String, usize)> = Vec::new();
    for call in calls {
        let outcome = match call.outcome {
            PastOutcome::Done => "done",
            PastOutcome::Failed => "failed",
            PastOutcome::Rejected => "rejected by the approver",
            PastOutcome::Expired => "approval expired",
            PastOutcome::Denied => "blocked",
            PastOutcome::Unconfirmed => "outcome unknown",
        };
        let text = match &call.receipt {
            Some(receipt) => format!("{} {outcome} {}", call.tool.0, quote(&clip(receipt))),
            None => format!("{} {outcome}", call.tool.0),
        };
        match parts
            .iter_mut()
            .find(|(seen, _)| call.receipt.is_none() && *seen == text)
        {
            Some((_, count)) => *count += 1,
            None => parts.push((text, 1)),
        }
    }
    parts
        .into_iter()
        .map(|(text, count)| match count {
            1 => text,
            _ => format!("{text} ×{count}"),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// One line per earlier request that used tools; the newest lines win the size budget.
pub(super) fn reference(turns: &[Turn], now: SystemTime, zone: &str) -> Option<String> {
    let (mut lines, mut used) = (Vec::new(), 0usize);
    for (at, turn) in turns.iter().enumerate().rev() {
        if turn.calls.is_empty() {
            continue;
        }
        let asked = at.checked_sub(1).and_then(|before| turns[before].at);
        let label = history::label(None, asked, now, zone).unwrap_or_else(|| "[earlier]".into());
        let line = format!("- {label} {}", summary(&turn.calls));
        used += line.len();
        if used > MAX_BYTES {
            break;
        }
        lines.push(line);
    }
    lines.reverse();
    (!lines.is_empty()).then(|| {
        format!(
            "{HEADER}\n{NOTICE}\n{}\n{REFERENCE_FOOTER}",
            lines.join("\n")
        )
    })
}
