//! Markdown stdin conversation rendering and tool-output clipping for CLI model runners.

use super::{BLOCKED, CallEnd, ModelRequest, Role, approval_text};
use serde_json::Value;

pub(crate) const INSTRUCTION: &str =
    "Read the conversation from stdin and reply to the last user message.";
/// Fixed instruction for resumed sessions (original prompt is already in session history).
pub(crate) const RESUME_INSTRUCTION: &str =
    "Continue the interrupted task and provide the final answer to the user.";
const MAX_RESULT_CHARS: usize = 8_000;

/// Clips plain text keeping 60% head and 40% tail so stack traces and summaries survive truncation.
fn clip_head_tail(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let omitted_est = total - max_chars;
    let marker = format!("\n… (truncated {omitted_est} chars) …\n");
    let marker_chars = marker.chars().count();
    if max_chars <= marker_chars + 16 {
        let end = text
            .char_indices()
            .nth(max_chars.saturating_sub(1))
            .map_or(text.len(), |(i, _)| i);
        return format!("{}…", &text[..end]);
    }
    let budget = max_chars - marker_chars;
    let head_chars = (budget * 3) / 5;
    let tail_chars = budget - head_chars;
    let head_end = text
        .char_indices()
        .nth(head_chars)
        .map_or(text.len(), |(i, _)| i);
    let tail_start = text
        .char_indices()
        .nth(total.saturating_sub(tail_chars))
        .map_or(text.len(), |(i, _)| i)
        .max(head_end);
    let actual_omitted = text[head_end..tail_start].chars().count();
    format!(
        "{}\n… (truncated {actual_omitted} chars) …\n{}",
        &text[..head_end],
        &text[tail_start..]
    )
}

fn largest_string_mut(value: &mut Value) -> Option<(&mut String, usize)> {
    match value {
        Value::String(s) => {
            let len = s.chars().count();
            Some((s, len))
        }
        Value::Array(items) => items
            .iter_mut()
            .filter_map(largest_string_mut)
            .max_by_key(|(_, len)| *len),
        Value::Object(map) => map
            .values_mut()
            .filter_map(largest_string_mut)
            .max_by_key(|(_, len)| *len),
        _ => None,
    }
}

/// Truncates tool results to `MAX_RESULT_CHARS` while preserving JSON validity, metadata (`isError`), and tails.
pub(crate) fn clip(text: &str) -> String {
    if text.len() <= MAX_RESULT_CHARS || text.chars().count() <= MAX_RESULT_CHARS {
        return text.to_owned();
    }
    if text.trim_start().starts_with('{')
        && let Ok(mut parsed @ Value::Object(_)) = serde_json::from_str::<Value>(text)
    {
        for _ in 0..8 {
            let Ok(encoded) = serde_json::to_string(&parsed) else {
                break;
            };
            let current = encoded.chars().count();
            if current <= MAX_RESULT_CHARS {
                return encoded;
            }
            let excess = current - MAX_RESULT_CHARS;
            let Some((field, field_len)) = largest_string_mut(&mut parsed) else {
                break;
            };
            if field_len <= 64 {
                break;
            }
            // Account for JSON escape expansion (~1.15x) so convergence completes in 1-2 passes.
            let target = field_len
                .saturating_sub(excess.saturating_add(excess / 6).max(64))
                .max(64);
            *field = clip_head_tail(field, target);
        }
        if let Ok(encoded) = serde_json::to_string(&parsed)
            && encoded.chars().count() <= MAX_RESULT_CHARS
        {
            return encoded;
        }
    }
    clip_head_tail(text, MAX_RESULT_CHARS)
}

pub(crate) fn render_stdin(request: &ModelRequest) -> String {
    let mut out = String::from("# Conversation\n");
    for message in &request.conversation {
        match (message.role, &message.speaker) {
            (Role::User, Some(who)) => out.push_str(&format!("\n### User ({})\n", who.0)),
            (Role::User, None) => out.push_str("\n### User\n"),
            (Role::Assistant, _) => out.push_str("\n### Assistant\n"),
        }
        out.push_str(message.text.trim());
        out.push('\n');
    }
    if !request.exchanges.is_empty() {
        out.push_str("\n# Completed steps in this request\n");
        for exchange in &request.exchanges {
            if !exchange.text.trim().is_empty() {
                out.push_str(&format!("\n{}\n", exchange.text.trim()));
            }
            for call in &exchange.calls {
                let result = match &call.end {
                    CallEnd::Done(result) => format!("result: {}", clip(&result.0)),
                    CallEnd::Failed(code) => match approval_text(code) {
                        Some(text) => text.to_owned(),
                        None => format!("failed: {code}"),
                    },
                    CallEnd::Denied => BLOCKED.to_owned(),
                };
                out.push_str(&format!(
                    "- `{}` args {} → {result}\n",
                    call.tool.0,
                    clip(&call.args.0)
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DoneCall, Exchange, Limits, Message};
    use bot_core::{command::JsonPayload, id::*};
    use tokio::sync::watch;

    fn request(conversation: Vec<Message>, exchanges: Vec<Exchange>) -> ModelRequest {
        ModelRequest {
            attempt: Attempt {
                profile: ProfileId("p".into()),
                run: RunId("r".into()),
                claim: Some(bot_core::id::ClaimEpoch(1)),
                generation: Generation(1),
            },
            model: "assistant".into(),
            system: String::new(),
            conversation,
            tools: vec![],
            exchanges,
            limits: Limits::default(),
            cancel: watch::channel(false).1,
            builtin: Default::default(),
            relay: None,
            session: None,
        }
    }

    #[test]
    fn renders_speakers_and_the_last_message_last() {
        let user = |who: Option<&str>, text: &str| Message {
            role: Role::User,
            speaker: who.map(|w| PrincipalId(w.into())),
            text: text.into(),
            images: Vec::new(),
        };
        let reply = Message {
            role: Role::Assistant,
            speaker: None,
            text: "Sure".into(),
            images: Vec::new(),
        };
        let doc = render_stdin(&request(
            vec![
                user(Some("local:owner"), "Hello"),
                reply,
                user(None, "Show today's agenda\n"),
            ],
            vec![],
        ));
        assert_eq!(
            doc,
            "# Conversation\n\n### User (local:owner)\nHello\n\n### Assistant\nSure\n\n### User\nShow today's agenda\n"
        );
    }

    #[test]
    fn renders_calls_and_clips_long_results() {
        let long = format!("\"{}\"", "€".repeat(MAX_RESULT_CHARS + 10));
        let exchange = Exchange {
            text: "Checking now".into(),
            calls: vec![
                DoneCall {
                    call: CallId("c".into()),
                    tool: ToolId("agenda.list".into()),
                    args: JsonPayload("{}".into()),
                    end: CallEnd::Done(JsonPayload(long)),
                },
                DoneCall {
                    call: CallId("d".into()),
                    tool: ToolId("agenda.delete".into()),
                    args: JsonPayload(r#"{"event":"e1"}"#.into()),
                    end: CallEnd::Denied,
                },
            ],
            state: None,
        };
        let doc = render_stdin(&request(vec![], vec![exchange]));
        assert!(doc.contains("# Completed steps in this request\n\nChecking now\n"));
        assert!(doc.contains("- `agenda.list` args {} → result: \"€"));
        assert!(doc.contains("… (truncated "));
        assert!(doc.contains(" chars) …"));
        assert!(doc.contains(
            "- `agenda.delete` args {\"event\":\"e1\"} → Blocked by a rule; not executed.\n"
        ));
        assert!(!doc.contains(&"€".repeat(MAX_RESULT_CHARS + 1)));
    }

    #[test]
    fn clip_preserves_json_validity_is_error_and_tail_stack_trace() {
        let log = format!(
            "HEADER-START\n{}\nTraceback (most recent call last):\nKeyError: 'missing_key'",
            "line of output\n".repeat(1200)
        );
        let payload = serde_json::json!({
            "content": [{"type": "text", "text": log}],
            "isError": true,
            "structuredContent": {"code": "E_FAIL"}
        })
        .to_string();
        assert!(payload.len() > MAX_RESULT_CHARS);
        let clipped = clip(&payload);
        assert!(clipped.chars().count() <= MAX_RESULT_CHARS);
        let parsed: serde_json::Value =
            serde_json::from_str(&clipped).expect("clipped MCP payload must remain valid JSON");
        assert_eq!(parsed["isError"], true);
        assert_eq!(parsed["structuredContent"]["code"], "E_FAIL");
        let text = parsed["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("HEADER-START"), "{text}");
        assert!(text.contains("KeyError: 'missing_key'"), "{text}");
    }
}
