//! Shared request-building and strict response-parsing helpers for Anthropic, OpenAI Chat/Responses, and Gemini wire dialects.

mod anthropic;
mod gemini;
mod openai;
mod responses;
mod sse;

pub use gemini::valid_model_segment as valid_gemini_model;

use super::{names::NameTable, runner::ApiSettings, transport::Header};
use crate::model::{
    BLOCKED, CallEnd, ModelError, ModelRequest, ModelStep, Role, ToolSpec, Usage, approval_text,
    prompt::shown,
};
use bot_core::command::{JsonPayload, TokenUsage};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

pub(crate) const MAX_CALLS: usize = 32;
pub(crate) const MAX_ARGS_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApiKind {
    /// `POST {endpoint}/v1/messages` (Anthropic Messages).
    Anthropic,
    /// `POST {endpoint}/chat/completions` (OpenAI-compatible; `endpoint` includes `/v1`).
    OpenAi,
    /// `POST {endpoint}/responses` (OpenAI Responses API; `endpoint` includes `/v1`).
    OpenAiResponses,
    /// `POST {endpoint}/v1beta/models/{model}:generateContent` (Google Gemini Native API).
    Gemini,
}

pub(crate) struct Built {
    pub body: Vec<u8>,
    pub names: NameTable,
}

impl ApiKind {
    pub(crate) fn path(self, model: &str) -> String {
        match self {
            ApiKind::Anthropic => anthropic::PATH.to_owned(),
            ApiKind::OpenAi => openai::PATH.to_owned(),
            ApiKind::OpenAiResponses => responses::PATH.to_owned(),
            ApiKind::Gemini => gemini::path_for(model),
        }
    }

    pub(crate) fn headers(
        self,
        mode: Option<bot_core::auth::HeaderMode>,
        key: Option<&str>,
        extra: &[(String, String)],
    ) -> Vec<Header> {
        let fixed = match self {
            ApiKind::Anthropic => anthropic::base_headers(),
            ApiKind::OpenAi => openai::base_headers(),
            ApiKind::OpenAiResponses => responses::base_headers(),
            ApiKind::Gemini => gemini::base_headers(),
        };
        let built = match (mode, key) {
            (Some(mode), Some(key)) => {
                bot_core::auth::apply_auth_headers(mode, key, extra, &fixed, &[], &[])
            }
            _ => fixed,
        };
        built
            .into_iter()
            .map(|(name, value)| {
                let sensitive = bot_core::auth::is_auth_header(&name);
                (name, value, sensitive)
            })
            .collect()
    }

    pub(crate) fn build(
        self,
        settings: &ApiSettings,
        request: &ModelRequest,
    ) -> Result<Built, ModelError> {
        match self {
            ApiKind::Anthropic => anthropic::build(settings, request),
            ApiKind::OpenAi => openai::build(settings, request),
            ApiKind::OpenAiResponses => responses::build(settings, request),
            ApiKind::Gemini => gemini::build(settings, request),
        }
    }

    /// Rejects ambiguous JSON (e.g. duplicate keys) before reading any fields so parsers cannot disagree.
    pub(crate) fn parse(
        self,
        settings: &ApiSettings,
        body: &[u8],
        request: &ModelRequest,
        names: &NameTable,
    ) -> Result<ModelStep, ModelError> {
        let text = std::str::from_utf8(body).map_err(|_| invalid())?;
        match self {
            ApiKind::OpenAiResponses => {
                return responses::parse_body(settings, text, request, names);
            }
            ApiKind::Gemini => return gemini::parse_body(settings, text, request, names),
            ApiKind::Anthropic | ApiKind::OpenAi => {}
        }
        let value: Value = serde_json::from_str(text).map_err(|_| invalid())?;
        if bot_core::json::parse(text).is_none() {
            return Err(if self.has_tool_calls(&value) {
                fail("invalid_tool_args", false)
            } else {
                invalid()
            });
        }
        match self {
            ApiKind::Anthropic => anthropic::parse(settings, &value, request, names),
            ApiKind::OpenAi => openai::parse(settings, &value, request, names),
            ApiKind::OpenAiResponses | ApiKind::Gemini => unreachable!(),
        }
    }

    fn has_tool_calls(self, value: &Value) -> bool {
        match self {
            ApiKind::Anthropic => {
                value
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|blocks| {
                        blocks
                            .iter()
                            .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                    })
            }
            ApiKind::OpenAi => value
                .pointer("/choices/0/message/tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| !calls.is_empty()),
            ApiKind::OpenAiResponses | ApiKind::Gemini => false,
        }
    }
}

pub(crate) fn fail(code: &'static str, transient: bool) -> ModelError {
    ModelError::Failed { code, transient }
}

pub(crate) fn invalid() -> ModelError {
    fail("invalid_response", false)
}

pub(crate) fn name_table(request: &ModelRequest) -> NameTable {
    NameTable::new(
        request.tools.iter().map(|tool| &tool.id).chain(
            request
                .exchanges
                .iter()
                .flat_map(|exchange| exchange.calls.iter().map(|call| &call.tool)),
        ),
    )
}

pub(crate) struct Turn {
    pub role: Role,
    pub text: String,
    pub images: Vec<bot_core::media::ImagePart>,
}

const MIN_HISTORY_CACHE_BYTES: usize = 2048;

pub(crate) fn anthropic_turn_content(turn: &Turn) -> Value {
    if turn.images.is_empty() {
        return Value::String(turn.text.clone());
    }
    let mut blocks: Vec<Value> = turn
        .images
        .iter()
        .map(|img| {
            json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": img.media_type,
                    "data": img.data,
                }
            })
        })
        .collect();
    if !turn.text.is_empty() {
        blocks.push(json!({"type": "text", "text": turn.text}));
    }
    Value::Array(blocks)
}

/// Marks the last content block before the current turn as an ephemeral Anthropic cache breakpoint
/// once prior history holds at least `MIN_HISTORY_CACHE_BYTES` of text.
pub(crate) fn mark_anthropic_history_cache(messages: &mut [Value]) {
    let conv_len = messages.len();
    if conv_len < 2 {
        return;
    }
    let history_bytes: usize = messages[..conv_len - 1]
        .iter()
        .map(|msg| match &msg["content"] {
            Value::String(text) => text.len(),
            Value::Array(blocks) => blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .map(str::len)
                .sum(),
            _ => 0,
        })
        .sum();
    if history_bytes < MIN_HISTORY_CACHE_BYTES {
        return;
    }
    let Some(content) = messages[conv_len - 2].get_mut("content") else {
        return;
    };
    match content {
        Value::String(text) if !text.is_empty() => {
            let text = std::mem::take(text);
            *content = json!([{
                "type": "text",
                "text": text,
                "cache_control": {"type": "ephemeral"},
            }]);
        }
        Value::Array(blocks) => {
            if let Some(last) = blocks.last_mut().and_then(Value::as_object_mut) {
                last.insert("cache_control".to_owned(), json!({"type": "ephemeral"}));
            }
        }
        _ => {}
    }
}

pub(crate) fn role_name(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
    }
}

/// Normalizes conversation turns: drops blanks, merges consecutive same-role turns, strips leading assistant turns, and prefixes `[speaker]` when multiple users appear.
pub(crate) fn conversation(request: &ModelRequest) -> Vec<Turn> {
    let speakers: BTreeSet<&str> = request
        .conversation
        .iter()
        .filter(|message| message.role == Role::User)
        .filter_map(|message| message.speaker.as_ref().map(|who| who.0.as_str()))
        .collect();
    let label = speakers.len() > 1;
    let mut turns: Vec<Turn> = Vec::new();
    for message in &request.conversation {
        let text = message.text.trim();
        if text.is_empty() && message.images.is_empty() {
            continue;
        }
        let text = match (&message.speaker, label, message.role) {
            (Some(who), true, Role::User) if !text.is_empty() => format!("[{}] {text}", who.0),
            (Some(who), true, Role::User) => format!("[{}]", who.0),
            _ => text.to_owned(),
        };
        match turns.last_mut() {
            Some(last) if last.role == message.role => {
                if !text.is_empty() {
                    if !last.text.is_empty() {
                        last.text.push_str("\n\n");
                    }
                    last.text.push_str(&text);
                }
                last.images.extend(message.images.iter().cloned());
            }
            _ => turns.push(Turn {
                role: message.role,
                text,
                images: message.images.clone(),
            }),
        }
    }
    while turns
        .first()
        .is_some_and(|turn| turn.role == Role::Assistant)
    {
        turns.remove(0);
    }
    turns
}

/// A finished call as the model reads it, and whether it failed.
pub(crate) fn result_text(end: &CallEnd, max_chars: usize) -> (String, bool) {
    match end {
        CallEnd::Done(result) => {
            let is_error = serde_json::from_str::<Value>(&result.0)
                .ok()
                .and_then(|v| v.get("isError").and_then(Value::as_bool))
                .unwrap_or(false);
            (shown(&result.0, max_chars), is_error)
        }
        CallEnd::Failed(code) if bot_core::cli::CliRefusal::from_word(code).is_some() => {
            (code.clone(), true)
        }
        CallEnd::Failed(code) => match approval_text(code) {
            Some(text) => (text.to_owned(), true),
            None => (format!("failed: {code}"), true),
        },
        CallEnd::Denied => (BLOCKED.to_owned(), true),
    }
}

pub(crate) fn args_object(payload: &JsonPayload) -> Value {
    match serde_json::from_str::<Value>(&payload.0) {
        Ok(value @ Value::Object(_)) => value,
        _ => json!({}),
    }
}

/// Ensures the tool schema is a JSON object with `type: "object"` as required by upstream APIs.
/// Drops a root `description` only when it duplicates the non-empty top-level `tool.description`.
pub(crate) fn schema_of(tool: &ToolSpec) -> Value {
    let mut schema = match serde_json::from_str::<Value>(&tool.input.0) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    schema
        .entry("type")
        .or_insert_with(|| Value::String("object".to_owned()));
    if !tool.description.is_empty()
        && schema.get("description").and_then(Value::as_str) == Some(tool.description.as_str())
    {
        schema.remove("description");
    }
    Value::Object(schema)
}

/// Validates that model-emitted call arguments are a JSON object within `MAX_ARGS_BYTES` (never defaults missing/null args).
pub(crate) fn checked_args(args: Value) -> Result<String, ModelError> {
    match args {
        Value::Object(_) => {
            let text = args.to_string();
            if text.len() > MAX_ARGS_BYTES {
                Err(fail("invalid_tool_args", false))
            } else {
                Ok(text)
            }
        }
        _ => Err(fail("invalid_tool_args", false)),
    }
}

/// Only emits `measured` when both prompt and completion counts are positive (never fabricates zeroes).
pub(crate) fn token_usage(
    prompt: Option<u64>,
    completion: Option<u64>,
) -> (Usage, Option<TokenUsage>) {
    let usage = Usage {
        input_tokens: prompt.unwrap_or(0),
        output_tokens: completion.unwrap_or(0),
    };
    let measured = match (prompt, completion) {
        (Some(prompt), Some(completion)) if prompt > 0 && completion > 0 => {
            Some(TokenUsage { prompt, completion })
        }
        _ => None,
    };
    (usage, measured)
}
