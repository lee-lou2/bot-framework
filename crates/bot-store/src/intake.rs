//! Telegram fields read back from accepted request payloads: verified message IDs and the sender's unverified display name.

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

/// Payload of a Telegram message request; other bodies are caller-controlled, so their look-alike fields are ignored.
fn telegram_payload(transport: Option<&str>, origin: &str, input: &str) -> Option<Value> {
    (transport == Some("telegram") && origin == "message")
        .then(|| serde_json::from_str(input).unwrap_or_default())
}

fn sender_name(payload: &Value) -> Option<String> {
    payload["sender_name"].as_str().and_then(display_name)
}

/// Unverified display name of whoever sent a past Telegram request.
pub(crate) fn telegram_sender(
    transport: Option<&str>,
    origin: &str,
    input: &str,
) -> Option<String> {
    sender_name(&telegram_payload(transport, origin, input)?)
}

/// `IntakeMeta` holding only the Telegram fields of the root request.
pub(crate) fn telegram_intake(
    transport: Option<&str>,
    origin: &str,
    request: Option<&str>,
    input: &str,
) -> IntakeMeta {
    let (Some(payload), Some(request)) = (telegram_payload(transport, origin, input), request)
    else {
        return IntakeMeta::default();
    };
    let id = |key: &str| {
        let field = payload.get(key)?;
        field
            .as_str()
            .and_then(positive_decimal_id)
            .or_else(|| field.as_u64().filter(|id| *id > 0).map(|id| id.to_string()))
    };
    IntakeMeta {
        message_id: id("message_id").or_else(|| message_id_from_request(request)),
        reply_to_message_id: id("reply_to_message_id"),
        sender_name: sender_name(&payload),
        ..IntakeMeta::default()
    }
}

#[cfg(test)]
#[path = "intake_tests.rs"]
mod tests;
