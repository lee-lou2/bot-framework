//! Pure request-input extraction helpers separating caller text from inline vision images.

use super::{ContextError, chat};
use bot_core::{
    command::{JsonPayload, Target, Work},
    media::ImagePart,
    state::RunContext,
};
use serde_json::Value;

pub(super) fn body_text(body: &JsonPayload) -> String {
    match serde_json::from_str::<Value>(&body.0) {
        Ok(Value::Null) => String::new(),
        Ok(Value::Object(map)) if map.is_empty() => String::new(),
        Ok(Value::Object(mut map)) => match map.get("text") {
            Some(Value::String(text)) => text.clone(),
            _ => {
                map.remove("images");
                if map.is_empty() {
                    String::new()
                } else {
                    Value::Object(map).to_string()
                }
            }
        },
        Ok(Value::String(text)) => text,
        Ok(other) => other.to_string(),
        Err(_) => body.0.trim().to_owned(),
    }
}

pub(super) fn webhook_images(body: &JsonPayload) -> Vec<ImagePart> {
    serde_json::from_str::<Value>(&body.0)
        .ok()
        .and_then(|v| bot_core::media::extract_webhook_images(&v).ok())
        .map(|(_, images)| images)
        .unwrap_or_default()
}

/// Returns an explicit webhook `user_text` field when present (preserving empty strings for
/// image-only turns so prior history in `text` never fires input-scoped guard rules).
pub fn explicit_user_text(run: &RunContext) -> Option<String> {
    if chat::is_chat(run) {
        return None;
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&run.work.input.0) else {
        return None;
    };
    map.get("user_text")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

/// Raw caller user text excluding trigger instructions (used for pre-LLM input fast-path routes,
/// required-disclosure triggers, and selective L2 reviewer triggers). When an HTTP webhook sends
/// structured context in `text` alongside an explicit `user_text` field, `user_text` takes priority
/// even when empty (e.g. photo-only turn) so prior history never falsely fires input-scoped rules.
pub fn raw_user_text(run: &RunContext) -> String {
    if chat::is_chat(run) {
        return chat::read(run)
            .and_then(|body| chat::question(&body).map(|turn| turn.content.clone()))
            .unwrap_or_default();
    }
    if let Some(user_text) = explicit_user_text(run) {
        return user_text;
    }
    body_text(&run.work.input)
}

/// Query string for memory and knowledge lookup; API root runs use only the last user turn.
pub fn query_text(run: &RunContext) -> String {
    if chat::is_chat(run) {
        return chat::read(run)
            .and_then(|body| chat::question(&body).map(|turn| turn.content.clone()))
            .unwrap_or_default();
    }
    current_input(&run.work).unwrap_or_default()
}

pub(crate) fn current_input(work: &Work) -> Result<String, ContextError> {
    let Target::Agent { instruction, .. } = &work.target else {
        return Err(ContextError::NotAnAgentRun);
    };
    let (instruction, body) = (instruction.trim(), body_text(&work.input));
    let body = body.trim();
    Ok(match (instruction.is_empty(), body.is_empty()) {
        (true, _) => body.to_owned(),
        (false, true) => instruction.to_owned(),
        (false, false) if instruction == body => body.to_owned(),
        (false, false) => format!("{instruction}\n\nInput:\n{body}"),
    })
}
