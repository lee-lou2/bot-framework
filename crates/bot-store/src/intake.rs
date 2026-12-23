//! Chat fields read back from accepted request payloads: Telegram message IDs and unverified display names.

use bot_core::{identity::display_name, state::IntakeMeta};
use serde_json::Value;

fn positive_decimal_id(raw: &str) -> Option<String> {
    raw.parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
        .map(|id| id.to_string())
}

fn message_id_from_request(request: &str) -> Option<String> {
    let rest = request.strip_prefix("tg.")?;
    let (chat_id, msg_id) = rest.rsplit_once('.')?;
    if chat_id.parse::<i64>().ok().is_none_or(|id| id == 0) {
        return None;
    }
    positive_decimal_id(msg_id)
}

/// Payload of a Slack or Telegram message request, which only the gateway writes; other bodies are
/// caller-controlled, so their look-alike fields are ignored.
fn chat_payload(transport: Option<&str>, origin: &str, input: &str) -> Option<Value> {
    (matches!(transport, Some("slack" | "telegram")) && origin == "message")
        .then(|| serde_json::from_str(input).unwrap_or_default())
}

fn name(payload: &Value, key: &str) -> Option<String> {
    payload[key].as_str().and_then(display_name)
}

/// Unverified display name of whoever sent a past chat request.
pub(crate) fn chat_sender(transport: Option<&str>, origin: &str, input: &str) -> Option<String> {
    name(&chat_payload(transport, origin, input)?, "sender_name")
}

/// `IntakeMeta` holding only the chat fields of the root request.
pub(crate) fn chat_intake(
    transport: Option<&str>,
    origin: &str,
    request: Option<&str>,
    input: &str,
) -> IntakeMeta {
    let (Some(payload), Some(request)) = (chat_payload(transport, origin, input), request) else {
        return IntakeMeta::default();
    };
    let telegram = transport == Some("telegram");
    let id = |key: &str| {
        let field = payload.get(key).filter(|_| telegram)?;
        field
            .as_str()
            .and_then(positive_decimal_id)
            .or_else(|| field.as_u64().filter(|id| *id > 0).map(|id| id.to_string()))
    };
    IntakeMeta {
        message_id: id("message_id").or_else(|| message_id_from_request(request)),
        reply_to_message_id: id("reply_to_message_id"),
        sender_name: name(&payload, "sender_name"),
        channel_name: name(&payload, "channel_name").filter(|_| !telegram),
        ..IntakeMeta::default()
    }
}

#[cfg(test)]
#[path = "intake_tests.rs"]
mod tests;
