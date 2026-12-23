//! OpenAI Responses API (`POST {endpoint}/responses`) wire serialization and SSE/JSON response parsing.
//!
//! Sends `store: false` and `stream: true` for native compatibility with both official OpenAI APIs
//! and Codex OAuth gateways; parses both SSE streams and plain JSON responses while preserving
//! opaque `reasoning` items and exact `call_id`s bound to `ApiSettings::fingerprint`.

use super::{
    Built, MAX_CALLS, args_object, checked_args, conversation, fail, invalid, name_table,
    result_text, role_name, schema_of, sse, token_usage,
};
use crate::model::{
    ModelError, ModelRequest, ModelStep, PendingCall,
    api::{names::NameTable, runner::ApiSettings},
    call_id,
};
use bot_core::command::{JsonPayload, RunOutcome, TokenUsage};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

pub(super) const PATH: &str = "/responses";
const STATE_KIND: &str = "responses";
const MAX_ORIGINAL_ID: usize = 128;
const MAX_REASONING_ITEMS: usize = 16;
const MAX_STATE_BYTES: usize = 128 * 1024;

pub(super) fn base_headers() -> Vec<(String, String)> {
    vec![
        ("content-type".into(), "application/json".into()),
        (
            "accept".into(),
            "text/event-stream, application/json".into(),
        ),
    ]
}

fn id_ok(id: &str) -> bool {
    (1..=MAX_ORIGINAL_ID).contains(&id.len()) && id.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn reasoning_item(item: &Value) -> Option<Value> {
    if item.get("type").and_then(Value::as_str) != Some("reasoning") {
        return None;
    }
    let encrypted = item.get("encrypted_content").and_then(Value::as_str)?;
    if encrypted.is_empty() {
        return None;
    }
    let summary = item
        .get("summary")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Some(json!({
        "type": "reasoning",
        "summary": summary,
        "encrypted_content": encrypted,
    }))
}

struct TurnState {
    reasoning: Vec<Value>,
    ids: Vec<Option<String>>,
}

fn encode_state(
    reasoning: &[Value],
    ids: &[Option<String>],
    provider: &str,
) -> Result<Option<String>, ModelError> {
    if reasoning.len() > MAX_REASONING_ITEMS {
        return Err(fail("unsupported_tool_signature", false));
    }
    let has_ids = ids.iter().any(Option::is_some);
    if reasoning.is_empty() && !has_ids {
        return Ok(None);
    }
    let mut obj = Map::new();
    obj.insert("v".to_owned(), json!(1));
    obj.insert("k".to_owned(), json!(STATE_KIND));
    obj.insert("p".to_owned(), json!(provider));
    if !reasoning.is_empty() {
        obj.insert("r".to_owned(), Value::Array(reasoning.to_vec()));
    }
    if has_ids {
        obj.insert(
            "c".to_owned(),
            Value::Array(
                ids.iter()
                    .map(|id| {
                        id.as_deref()
                            .map_or(Value::Null, |s| Value::String(s.into()))
                    })
                    .collect(),
            ),
        );
    }
    let encoded = Value::Object(obj).to_string();
    if encoded.len() > MAX_STATE_BYTES {
        return Err(fail("unsupported_tool_signature", false));
    }
    Ok(Some(encoded))
}

fn decode_state(state: Option<&str>, calls: usize, provider: &str) -> TurnState {
    let mut out = TurnState {
        reasoning: Vec::new(),
        ids: vec![None; calls],
    };
    let Some(value) = state.and_then(|text| serde_json::from_str::<Value>(text).ok()) else {
        return out;
    };
    if value.get("v").and_then(Value::as_u64) != Some(1)
        || value.get("k").and_then(Value::as_str) != Some(STATE_KIND)
        || value.get("p").and_then(Value::as_str) != Some(provider)
    {
        return out;
    }
    if let Some(items) = value.get("r").and_then(Value::as_array) {
        out.reasoning = items
            .iter()
            .take(MAX_REASONING_ITEMS)
            .filter_map(reasoning_item)
            .collect();
    }
    if let Some(items) = value.get("c").and_then(Value::as_array) {
        for (slot, item) in out.ids.iter_mut().zip(items) {
            *slot = item.as_str().filter(|id| id_ok(id)).map(str::to_owned);
        }
    }
    out
}

fn pick_id(saved: Option<&str>, turn: usize, index: usize, used: &mut HashSet<String>) -> String {
    if let Some(id) = saved
        && used.insert(id.to_owned())
    {
        return id.to_owned();
    }
    let mut candidate = format!("fc_{turn}_{index}");
    let mut round = 0u32;
    while !used.insert(candidate.clone()) {
        round += 1;
        candidate = format!("fc_{turn}_{index}_{round}");
    }
    candidate
}

pub(super) fn build(settings: &ApiSettings, request: &ModelRequest) -> Result<Built, ModelError> {
    let names = name_table(request);
    let turns = conversation(request);
    if turns.is_empty() {
        return Err(fail("invalid_request", false));
    }
    let mut input: Vec<Value> = turns
        .into_iter()
        .map(|turn| {
            let content = if turn.images.is_empty() {
                Value::String(turn.text)
            } else {
                let mut parts = Vec::with_capacity(turn.images.len() + 1);
                if !turn.text.is_empty() {
                    parts.push(json!({"type": "input_text", "text": turn.text}));
                }
                for img in &turn.images {
                    parts.push(json!({
                        "type": "input_image",
                        "image_url": img.to_data_url(),
                    }));
                }
                Value::Array(parts)
            };
            json!({"role": role_name(turn.role), "content": content})
        })
        .collect();
    let mut used: HashSet<String> = HashSet::new();
    let provider = settings.fingerprint();
    for (turn, exchange) in request.exchanges.iter().enumerate() {
        let state = if exchange.calls.is_empty() {
            TurnState {
                reasoning: Vec::new(),
                ids: Vec::new(),
            }
        } else {
            decode_state(exchange.state.as_deref(), exchange.calls.len(), &provider)
        };
        input.extend(state.reasoning);
        if !exchange.text.trim().is_empty() {
            input.push(json!({"role": "assistant", "content": exchange.text.trim()}));
        }
        let mut outputs = Vec::new();
        for (index, (call, saved_id)) in exchange.calls.iter().zip(state.ids).enumerate() {
            let id = pick_id(saved_id.as_deref(), turn, index, &mut used);
            let name = names
                .alias(&call.tool)
                .ok_or_else(|| fail("invalid_request", false))?;
            input.push(json!({
                "type": "function_call",
                "call_id": id,
                "name": name,
                "arguments": args_object(&call.args).to_string(),
            }));
            let (text, _) = result_text(&call.end, request.limits.tool_result_chars);
            outputs.push(json!({
                "type": "function_call_output",
                "call_id": id,
                "output": text,
            }));
        }
        input.extend(outputs);
    }
    let mut body = json!({
        "model": settings.model,
        "input": input,
        "store": false,
        "stream": true,
    });
    if !request.system.trim().is_empty() {
        body["instructions"] = Value::String(request.system.clone());
    }
    if let Some(limit) = settings.max_tokens {
        body["max_output_tokens"] = json!(limit);
    }
    if let Some(effort) = settings.effort {
        body["reasoning"] = json!({"effort": effort.as_str()});
        body["include"] = json!(["reasoning.encrypted_content"]);
    }
    if !request.tools.is_empty() {
        let tools = request
            .tools
            .iter()
            .map(|tool| {
                let name = names
                    .alias(&tool.id)
                    .ok_or_else(|| fail("invalid_request", false))?;
                Ok(json!({
                    "type": "function",
                    "name": name,
                    "description": tool.description,
                    "parameters": schema_of(tool),
                    "strict": false,
                }))
            })
            .collect::<Result<Vec<Value>, ModelError>>()?;
        body["tools"] = Value::Array(tools);
    }
    let body = serde_json::to_vec(&body).map_err(|_| fail("invalid_request", false))?;
    Ok(Built { body, names })
}

pub(super) fn parse_body(
    settings: &ApiSettings,
    text: &str,
    request: &ModelRequest,
    names: &NameTable,
) -> Result<ModelStep, ModelError> {
    if sse::looks_like_sse(text) {
        return parse_sse(settings, text, request, names);
    }
    let value = parse_strict_json(text)?;
    parse_response_object(settings, &value, request, names)
}

fn parse_strict_json(text: &str) -> Result<Value, ModelError> {
    let value: Value = serde_json::from_str(text).map_err(|_| invalid())?;
    if bot_core::json::parse(text).is_none() {
        return Err(if has_function_calls(&value) {
            fail("invalid_tool_args", false)
        } else {
            invalid()
        });
    }
    Ok(value)
}

fn has_function_calls(value: &Value) -> bool {
    let output = value
        .get("output")
        .or_else(|| value.pointer("/response/output"))
        .and_then(Value::as_array);
    output.is_some_and(|items| {
        items
            .iter()
            .any(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
    })
}

fn parse_sse(
    settings: &ApiSettings,
    text: &str,
    request: &ModelRequest,
    names: &NameTable,
) -> Result<ModelStep, ModelError> {
    let mut terminal: Option<Value> = None;
    let mut done_items: Vec<Value> = Vec::new();
    let mut text_deltas = String::new();
    for (event_name, payload) in sse::frames(text) {
        let value = parse_strict_json(&payload)?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .or(event_name.as_deref());
        match kind {
            Some("response.completed" | "response.incomplete" | "response.failed") => {
                let response = value.get("response").cloned().unwrap_or(value);
                terminal = Some(response);
            }
            Some("response.output_item.done") => {
                if let Some(item) = value.get("item") {
                    done_items.push(item.clone());
                }
            }
            Some("response.output_text.delta") => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    text_deltas.push_str(delta);
                }
            }
            Some("error") => {
                return Err(classify_stream_error(&value));
            }
            _ => {}
        }
    }
    let mut response = terminal.ok_or_else(invalid)?;
    if response
        .get("output")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
    {
        if !done_items.is_empty() {
            response["output"] = Value::Array(done_items);
        } else if !text_deltas.is_empty() {
            response["output"] = json!([{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": text_deltas}],
            }]);
        }
    }
    parse_response_object(settings, &response, request, names)
}

fn classify_stream_error(value: &Value) -> ModelError {
    let code = value
        .pointer("/error/code")
        .or_else(|| value.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let kind = value
        .pointer("/error/type")
        .or_else(|| value.pointer("/response/error/type"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match (code, kind) {
        ("context_length_exceeded", _) | (_, "context_length_exceeded") => {
            fail("context_limit", false)
        }
        ("insufficient_quota", _) | (_, "insufficient_quota") => fail("quota_exhausted", false),
        ("rate_limit_exceeded" | "too_many_requests", _) | (_, "rate_limit_error") => {
            fail("rate_limited", true)
        }
        ("server_error" | "internal_error" | "upstream_error" | "overloaded", _)
        | (_, "server_error" | "upstream_error" | "overloaded_error") => fail("overloaded", true),
        _ => fail("upstream_rejected", false),
    }
}

fn call_args(arguments: Option<&Value>) -> Result<String, ModelError> {
    match arguments {
        Some(Value::String(text)) => match bot_core::json::parse(text) {
            Some(value) => checked_args(value),
            None => Err(fail("invalid_tool_args", false)),
        },
        Some(object) if object.is_object() => checked_args(object.clone()),
        _ => Err(fail("invalid_tool_args", false)),
    }
}

fn usage_of(usage: Option<&Value>) -> (crate::model::Usage, Option<TokenUsage>) {
    let field = |key: &str| usage.and_then(|u| u.get(key)).and_then(Value::as_u64);
    token_usage(field("input_tokens"), field("output_tokens"))
}

fn parse_response_object(
    settings: &ApiSettings,
    value: &Value,
    request: &ModelRequest,
    names: &NameTable,
) -> Result<ModelStep, ModelError> {
    match value.get("status").and_then(Value::as_str) {
        Some("completed") | None => {}
        Some("incomplete") => {
            let reason = value
                .pointer("/incomplete_details/reason")
                .and_then(Value::as_str);
            return Err(match reason {
                Some("max_output_tokens") => fail("output_limit", false),
                Some("content_filter") => fail("content_filter", false),
                _ => invalid(),
            });
        }
        Some("failed") => return Err(classify_stream_error(value)),
        _ => return Err(invalid()),
    }
    let (usage, measured) = usage_of(value.get("usage"));
    let output = value
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let mut texts = Vec::new();
    let mut saw_refusal = false;
    let mut reasoning = Vec::new();
    let mut calls = Vec::new();
    let mut ids = Vec::new();
    let mut seen_ids = HashSet::new();
    let turn = request.exchanges.len();

    for item in output {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    for part in parts {
                        match part.get("type").and_then(Value::as_str) {
                            Some("output_text" | "text") => {
                                if let Some(text) = part.get("text").and_then(Value::as_str)
                                    && !text.is_empty()
                                {
                                    texts.push(text);
                                }
                            }
                            Some("refusal") => saw_refusal = true,
                            _ => {}
                        }
                    }
                }
            }
            Some("reasoning") => {
                if let Some(saved) = reasoning_item(item) {
                    reasoning.push(saved);
                }
            }
            Some("function_call") => {
                if calls.len() >= MAX_CALLS {
                    return Err(fail("too_many_calls", false));
                }
                let raw_name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?;
                let tool = names
                    .tool(raw_name)
                    .ok_or_else(|| fail("unknown_tool", false))?;
                let args = call_args(item.get("arguments"))?;
                let orig_id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .filter(|id| id_ok(id))
                    .map(str::to_owned);
                if let Some(id) = orig_id.as_deref()
                    && !seen_ids.insert(id.to_owned())
                {
                    return Err(invalid());
                }
                let index = calls.len();
                calls.push(PendingCall {
                    call: call_id(&request.attempt.run, turn, index),
                    tool: tool.clone(),
                    args: JsonPayload(args),
                });
                ids.push(orig_id);
            }
            _ => {}
        }
    }

    let text = texts.join("\n\n");
    if calls.is_empty() {
        if saw_refusal && text.trim().is_empty() {
            return Err(fail("refused", false));
        }
        return Ok(ModelStep::Final {
            text,
            usage,
            outcome: RunOutcome {
                usage: measured,
                truncated: false,
            },
        });
    }
    let state = encode_state(&reasoning, &ids, &settings.fingerprint())?;
    Ok(ModelStep::Calls {
        text,
        calls,
        usage,
        measured,
        state,
    })
}
