//! Final reply normalization, opt-in push bubble splitting (`<next>` / `<next/>`), and attachment packing.

use super::Flow;
use bot_core::{
    attachments,
    command::{Failure, Finish, JsonPayload, RunOutcome},
    guard::GuardResultMeta,
    state::{ConversationKind, RunContext},
};
use serde_json::json;

const MAX_ANSWER_CHARS: usize = 12_000;
/// Matches the store-wide cap on replies per run (`bot-store` `MAX_ANSWERS = 16`).
const MAX_ANSWERS: usize = 16;
const MAX_TEXT_BUBBLES: usize = 2;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct AnswerOptions {
    pub reply_split: bool,
    pub structured_output: bool,
}

/// Only root push conversations (Slack/Telegram channel/DM) split inline `<attachment>` blocks and `<next>` bubbles;
/// child runs and CLI/HTTP preserve single-message output.
pub(super) fn splits_attachments(ctx: &RunContext) -> bool {
    ctx.root == ctx.attempt.run
        && matches!(
            ctx.conversation.kind,
            ConversationKind::Channel | ConversationKind::Direct
        )
}

fn fence_opener(trimmed: &str) -> Option<(char, usize)> {
    let ch = trimmed.chars().next()?;
    if !matches!(ch, '`' | '~') {
        return None;
    }
    let len = trimmed.chars().take_while(|&c| c == ch).count();
    if len < 3 {
        return None;
    }
    if ch == '`' && trimmed[len..].contains('`') {
        return None;
    }
    Some((ch, len))
}

fn is_closing_fence(trimmed: &str, (ch, min_len): (char, usize)) -> bool {
    let len = trimmed.chars().take_while(|&c| c == ch).count();
    len >= min_len && trimmed[len..].trim().is_empty()
}

fn is_next_marker(trimmed: &str) -> bool {
    trimmed.eq_ignore_ascii_case("<next>")
        || trimmed.eq_ignore_ascii_case("<next/>")
        || trimmed.eq_ignore_ascii_case("<next />")
}

/// True when a segment contains only trailing footnote lines (`※ ...`) and no body prose.
fn is_note_only_segment(segment: &str) -> bool {
    let mut has_line = false;
    for line in segment.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        has_line = true;
        if !trimmed.starts_with('※') {
            return false;
        }
    }
    has_line
}

/// Splits or strips standalone `<next>` / `<next/>` marker lines outside fenced code blocks.
///
/// Returns `(combined_text, text_bubbles)`:
/// - `combined_text` replaces markers with `\n\n` so `Finish.result` keeps the full reply for history.
/// - When `allow_split` is `true`, yields at most 2 bubbles (extra markers join into bubble 2, and
///   a note-only trailing `※` segment stays attached to the preceding bubble).
/// - When `allow_split` is `false`, strips standalone markers cleanly and returns 1 combined bubble.
pub(super) fn split_reply_bubbles(body: &str, allow_split: bool) -> (String, Vec<String>) {
    let mut segments: Vec<String> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mut saw_marker = false;

    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(open) = fence {
            if is_closing_fence(line.trim_start(), open) {
                fence = None;
            }
            current.push(line);
            continue;
        }
        if let Some(open) = fence_opener(line.trim_start()) {
            fence = Some(open);
            current.push(line);
            continue;
        }
        if is_next_marker(trimmed) {
            saw_marker = true;
            let part = current.join("\n");
            let part = part.trim();
            if !part.is_empty() {
                segments.push(part.to_owned());
            }
            current.clear();
            continue;
        }
        current.push(line);
    }
    let tail = current.join("\n");
    let tail = tail.trim();
    if !tail.is_empty() {
        segments.push(tail.to_owned());
    }

    if !saw_marker {
        let whole = body.trim().to_owned();
        if whole.is_empty() {
            return (String::new(), Vec::new());
        }
        return (whole.clone(), vec![whole]);
    }
    if segments.is_empty() {
        return (String::new(), Vec::new());
    }

    let combined = segments.join("\n\n");
    if !allow_split || segments.len() == 1 {
        return (combined.clone(), vec![combined]);
    }

    let mut bubbles = Vec::with_capacity(MAX_TEXT_BUBBLES);
    bubbles.push(segments.remove(0));
    let second = segments.join("\n\n");
    if is_note_only_segment(&second) {
        return (combined.clone(), vec![combined]);
    }
    bubbles.push(second);
    (combined, bubbles)
}

pub(super) fn answer(
    ctx: &RunContext,
    text: &str,
    mut outcome: RunOutcome,
    usage_whole: bool,
    guard_meta: Option<GuardResultMeta>,
    opts: AnswerOptions,
) -> Flow {
    let text = text.trim();
    if text.is_empty() {
        return Flow::Fail(Failure::Permanent("empty_answer"));
    }
    let push = splits_attachments(ctx);
    let (body, files) = if push {
        attachments::split(text)
    } else {
        (text.to_owned(), Vec::new())
    };
    let body = body.trim();
    if body.is_empty() {
        return Flow::Fail(Failure::Permanent("empty_answer"));
    }
    let (combined, raw_bubbles) = if opts.structured_output {
        (body.to_owned(), vec![body.to_owned()])
    } else {
        split_reply_bubbles(body, opts.reply_split && push)
    };
    if combined.trim().is_empty() || raw_bubbles.is_empty() {
        return Flow::Fail(Failure::Permanent("empty_answer"));
    }

    let mut text_bubbles = Vec::with_capacity(raw_bubbles.len());
    for bubble in raw_bubbles {
        let clipped: String = bubble.chars().take(MAX_ANSWER_CHARS).collect();
        outcome.truncated |= clipped.len() < bubble.len();
        text_bubbles.push(clipped);
    }
    let result_text = text_bubbles.join("\n\n");
    let max_attachment_answers = MAX_ANSWERS.saturating_sub(text_bubbles.len());
    let (extra, extra_truncated) = attachments::pack_answers(&files, max_attachment_answers);
    outcome.truncated |= extra_truncated;
    if !usage_whole {
        outcome.usage = None;
    }
    let result = match guard_meta {
        None => JsonPayload(json!({ "text": result_text }).to_string()),
        Some(meta) => JsonPayload(json!({ "text": result_text, "guard": meta }).to_string()),
    };
    let mut answers = Vec::with_capacity(text_bubbles.len() + extra.len());
    for bubble in text_bubbles {
        answers.push(JsonPayload(json!({ "text": bubble }).to_string()));
    }
    answers.extend(extra);
    Flow::Done(Finish { result, answers }, outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_at_most_two_bubbles_and_preserves_fenced_markers() {
        let text = "Intro\n```xml\n<next>\n```\n<next/>\nMiddle\n<next>\nTail\n\n※ Note";
        let (combined, bubbles) = split_reply_bubbles(text, true);
        assert_eq!(
            combined,
            "Intro\n```xml\n<next>\n```\n\nMiddle\n\nTail\n\n※ Note"
        );
        assert_eq!(
            bubbles,
            vec![
                "Intro\n```xml\n<next>\n```".to_owned(),
                "Middle\n\nTail\n\n※ Note".to_owned(),
            ]
        );
    }

    #[test]
    fn strips_standalone_markers_when_split_disabled_and_keeps_note_only_tail_attached() {
        let (combined, bubbles) = split_reply_bubbles("First\n\n<next>\n\nSecond", false);
        assert_eq!(combined, "First\n\nSecond");
        assert_eq!(bubbles, vec!["First\n\nSecond".to_owned()]);

        let (note_combined, note_bubbles) =
            split_reply_bubbles("Body reply\n\n<next>\n\n※ Source: KB", true);
        assert_eq!(note_combined, "Body reply\n\n※ Source: KB");
        assert_eq!(note_bubbles, vec!["Body reply\n\n※ Source: KB".to_owned()]);

        assert_eq!(
            split_reply_bubbles("<next>\n<next/>", true),
            (String::new(), vec![])
        );
    }
}
