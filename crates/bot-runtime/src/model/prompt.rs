//! Markdown stdin conversation rendering and tool-output clipping for CLI model runners.

use super::{BLOCKED, CallEnd, ModelRequest, Role, approval_text};
use serde_json::Value;

pub(crate) const INSTRUCTION: &str =
    "Read the conversation from stdin and reply to the last user message.";
/// Fixed instruction for resumed sessions (original prompt is already in session history).
pub(crate) const RESUME_INSTRUCTION: &str =
    "Continue the interrupted task and provide the final answer to the user.";
/// Used unless the host sets `limits.tool_result_chars`.
pub const DEFAULT_RESULT_CHARS: usize = 8_000;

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

/// The text of a successful result that carries nothing else.
fn only_text(payload: &str) -> Option<String> {
    let value: Value = serde_json::from_str(payload).ok()?;
    let fields = value.as_object()?;
    let known = |key: &String| matches!(key.as_str(), "content" | "isError");
    if !fields.keys().all(known) || fields.get("isError").is_some_and(|flag| flag != false) {
        return None;
    }
    let texts: Option<Vec<&str>> = fields
        .get("content")?
        .as_array()?
        .iter()
        .map(|item| (item["type"] == "text").then(|| item["text"].as_str())?)
        .collect();
    texts
        .filter(|texts| !texts.is_empty())
        .map(|texts| texts.join("\n"))
}

/// A tool result as the model reads it: plain text without its JSON wrapping, whose escapes only cost room.
pub(crate) fn shown(payload: &str, max_chars: usize) -> String {
    match only_text(payload) {
        Some(text) => clip_head_tail(&text, max_chars),
        None => clip(payload, max_chars),
    }
}

/// Truncates tool results to `max_chars` while preserving JSON validity, metadata (`isError`), and tails.
pub(crate) fn clip(text: &str, max_chars: usize) -> String {
    if text.len() <= max_chars || text.chars().count() <= max_chars {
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
            if current <= max_chars {
                return encoded;
            }
            let excess = current - max_chars;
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
            && encoded.chars().count() <= max_chars
        {
            return encoded;
        }
    }
    clip_head_tail(text, max_chars)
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
    let max_chars = request.limits.tool_result_chars;
    if !request.exchanges.is_empty() {
        out.push_str("\n# Completed steps in this request\n");
        for exchange in &request.exchanges {
            if !exchange.text.trim().is_empty() {
                out.push_str(&format!("\n{}\n", exchange.text.trim()));
            }
            for call in &exchange.calls {
                let result = match &call.end {
                    CallEnd::Done(result) => format!("result: {}", shown(&result.0, max_chars)),
                    CallEnd::Failed(code) => match approval_text(code) {
                        Some(text) => text.to_owned(),
                        None => format!("failed: {code}"),
                    },
                    CallEnd::Denied => BLOCKED.to_owned(),
                };
                out.push_str(&format!(
                    "- `{}` args {} → {result}\n",
                    call.tool.0,
                    clip(&call.args.0, max_chars)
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
        let long = format!("\"{}\"", "€".repeat(DEFAULT_RESULT_CHARS + 10));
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
        assert!(!doc.contains(&"€".repeat(DEFAULT_RESULT_CHARS + 1)));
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
        assert!(payload.len() > DEFAULT_RESULT_CHARS);
        let clipped = clip(&payload, DEFAULT_RESULT_CHARS);
        assert!(clipped.chars().count() <= DEFAULT_RESULT_CHARS);
        let parsed: serde_json::Value =
            serde_json::from_str(&clipped).expect("clipped MCP payload must remain valid JSON");
        assert_eq!(parsed["isError"], true);
        assert_eq!(parsed["structuredContent"]["code"], "E_FAIL");
        let text = parsed["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("HEADER-START"), "{text}");
        assert!(text.contains("KeyError: 'missing_key'"), "{text}");
    }

    #[test]
    fn a_plain_text_result_is_shown_without_its_wrapping_and_within_the_hosts_limit() {
        let of = |value: Value| value.to_string();
        let text = |text: &str| serde_json::json!({"type": "text", "text": text});
        let rows = r#"{"rows":[{"name":"A"}]}"#;
        let plain = of(serde_json::json!({"content": [text(rows), text("two")], "isError": false}));
        assert_eq!(shown(&plain, 100), format!("{rows}\ntwo"));
        let long = of(serde_json::json!({"content": [text(&"\"".repeat(300))]}));
        assert_eq!(shown(&long, 300), "\"".repeat(300), "escapes do not count");
        let cut = shown(&long, 200);
        assert!(cut.contains("truncated") && cut.chars().count() <= 200);
        // An error, structured data, and a tool that answers in its own JSON keep their shape.
        for kept in [
            serde_json::json!({"content": [text("boom")], "isError": true}),
            serde_json::json!({"content": [text("x")], "structuredContent": {"a": 1}}),
            serde_json::json!({"content": []}),
            serde_json::json!({"events": []}),
        ] {
            assert_eq!(shown(&of(kept.clone()), 300), of(kept));
        }
    }
}
