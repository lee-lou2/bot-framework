//! Google Gemini Native API (`POST {endpoint}/v1beta/models/{model}:generateContent`) wire codec.
//!
//! Parses both JSON and SSE responses, cleans Gemini-unsupported JSON Schema keywords (while the broker
//! still validates against the full original schema), and preserves `thoughtSignature` across turns.

use super::{
    Built, MAX_CALLS, args_object, checked_args, conversation, fail, invalid, name_table,
    result_text, schema_of, sse, token_usage,
};
use crate::model::{
    ModelError, ModelRequest, ModelStep, PendingCall, Role, ToolSpec,
    api::{
        names::NameTable,
        runner::{ApiSettings, Effort},
    },
    call_id,
};
use bot_core::command::{JsonPayload, RunOutcome};
use serde_json::{Map, Value, json};

const STATE_KIND: &str = "gemini";
const MAX_CALL_ID: usize = 256;
const MAX_SIGNATURE: usize = 32 * 1024;
const MAX_STATE_BYTES: usize = 128 * 1024;
const MAX_SCHEMA_DEPTH: usize = 12;

#[derive(Clone, Default)]
struct CallState {
    id: Option<String>,
    signature: Option<String>,
}

pub(super) fn base_headers() -> Vec<(String, String)> {
    vec![
        ("content-type".into(), "application/json".into()),
        (
            "accept".into(),
            "application/json, text/event-stream".into(),
        ),
    ]
}

/// Validates a Gemini model identifier before interpolating into `/v1beta/models/{model}:generateContent`.
pub fn valid_model_segment(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 128
        && !model.starts_with('.')
        && !model.contains("..")
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(super) fn path_for(model: &str) -> String {
    format!("/v1beta/models/{model}:generateContent")
}

fn encode_state(calls: &[CallState], provider: &str) -> Result<Option<String>, ModelError> {
    if calls
        .iter()
        .all(|c| c.id.is_none() && c.signature.is_none())
    {
        return Ok(None);
    }
    let items: Vec<Value> = calls
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "sig": c.signature,
            })
        })
        .collect();
    let encoded = json!({"v": 2, "k": STATE_KIND, "p": provider, "c": items}).to_string();
    if encoded.len() > MAX_STATE_BYTES {
        return Err(fail("unsupported_tool_signature", false));
    }
    Ok(Some(encoded))
}

fn decode_state(state: Option<&str>, calls: usize, provider: &str) -> Vec<CallState> {
    let mut out = vec![CallState::default(); calls];
    let Some(value) = state.and_then(|text| serde_json::from_str::<Value>(text).ok()) else {
        return out;
    };
    if value.get("k").and_then(Value::as_str) != Some(STATE_KIND)
        || value.get("p").and_then(Value::as_str) != Some(provider)
    {
        return out;
    }
    match value.get("v").and_then(Value::as_u64) {
        Some(2) => {
            if let Some(items) = value.get("c").and_then(Value::as_array) {
                for (slot, item) in out.iter_mut().zip(items) {
                    slot.id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty() && s.len() <= MAX_CALL_ID)
                        .map(str::to_owned);
                    slot.signature = item
                        .get("sig")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty() && s.len() <= MAX_SIGNATURE)
                        .map(str::to_owned);
                }
            }
        }
        Some(1) => {
            if let Some(items) = value.get("s").and_then(Value::as_array) {
                for (slot, item) in out.iter_mut().zip(items) {
                    slot.signature = item
                        .as_str()
                        .filter(|sig| !sig.is_empty() && sig.len() <= MAX_SIGNATURE)
                        .map(str::to_owned);
                }
            }
        }
        _ => {}
    }
    out
}

fn clean_schema(value: Value, depth: usize) -> Value {
    if depth >= MAX_SCHEMA_DEPTH {
        return json!({"type": "object"});
    }
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "$schema" | "additionalProperties" | "default" | "$defs" | "definitions"
                ) {
                    continue;
                }
                if k == "type"
                    && let Value::Array(arr) = &v
                {
                    if let Some(primary) =
                        arr.iter().filter_map(Value::as_str).find(|t| *t != "null")
                    {
                        out.insert("type".to_owned(), Value::String(primary.to_owned()));
                        if arr.iter().any(|t| t.as_str() == Some("null")) {
                            out.insert("nullable".to_owned(), Value::Bool(true));
                        }
                    }
                    continue;
                }
                if k == "properties"
                    && let Value::Object(props) = v
                {
                    let cleaned: Map<String, Value> = props
                        .into_iter()
                        .map(|(pk, pv)| (pk, clean_schema(pv, depth + 1)))
                        .collect();
                    out.insert(k, Value::Object(cleaned));
                    continue;
                }
                out.insert(k, clean_schema(v, depth + 1));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| clean_schema(item, depth + 1))
                .collect(),
        ),
        other => other,
    }
}

fn gemini_schema(tool: &ToolSpec) -> Value {
    clean_schema(schema_of(tool), 0)
}

fn thinking_config(model: &str, effort: Effort) -> Value {
    if model.contains("2.5") {
        let budget = match (model.contains("pro"), effort) {
            (_, Effort::Low) => 2048,
            (_, Effort::Medium) => 8192,
            (true, Effort::High | Effort::Xhigh | Effort::Max) => 32768,
            (false, Effort::High | Effort::Xhigh | Effort::Max) => 24576,
        };
        json!({"includeThoughts": true, "thinkingBudget": budget})
    } else {
        let level = match effort {
            Effort::Low => "LOW",
            Effort::Medium => "MEDIUM",
            Effort::High | Effort::Xhigh | Effort::Max => "HIGH",
        };
        json!({"includeThoughts": true, "thinkingLevel": level})
    }
}

pub(super) fn build(settings: &ApiSettings, request: &ModelRequest) -> Result<Built, ModelError> {
    if !valid_model_segment(&settings.model) {
        return Err(fail("invalid_request", false));
    }
    let names = name_table(request);
    let turns = conversation(request);
    if turns.is_empty() {
        return Err(fail("invalid_request", false));
    }
    let mut contents: Vec<Value> = turns
        .into_iter()
        .map(|turn| {
            let role = match turn.role {
                Role::User => "user",
                Role::Assistant => "model",
            };
            let mut parts = Vec::with_capacity(turn.images.len() + 1);
            for img in &turn.images {
                parts.push(json!({
                    "inlineData": {
                        "mimeType": img.media_type,
                        "data": img.data,
                    }
                }));
            }
            if !turn.text.is_empty() || parts.is_empty() {
                parts.push(json!({"text": turn.text}));
            }
            json!({"role": role, "parts": parts})
        })
        .collect();
    let provider = settings.fingerprint();
    for exchange in &request.exchanges {
        let sigs = if exchange.calls.is_empty() {
            Vec::new()
        } else {
            decode_state(exchange.state.as_deref(), exchange.calls.len(), &provider)
        };
        let mut model_parts = Vec::new();
        if !exchange.text.trim().is_empty() {
            model_parts.push(json!({"text": exchange.text.trim()}));
        }
        let mut user_parts = Vec::new();
        for (call, saved) in exchange.calls.iter().zip(sigs) {
            let name = names
                .alias(&call.tool)
                .ok_or_else(|| fail("invalid_request", false))?;
            let mut fc_obj = json!({
                "name": name,
                "args": args_object(&call.args),
            });
            if let Some(provider_id) = &saved.id {
                fc_obj["id"] = Value::String(provider_id.clone());
            }
            let mut fc_part = json!({ "functionCall": fc_obj });
            if let Some(signature) = saved.signature {
                fc_part["thoughtSignature"] = Value::String(signature);
            }
            model_parts.push(fc_part);
            let (text, failed) = result_text(&call.end, request.limits.tool_result_chars);
            let payload = if failed {
                json!({"error": text})
            } else {
                json!({"result": text})
            };
            let mut fr_obj = json!({
                "name": name,
                "response": payload,
            });
            if let Some(provider_id) = saved.id {
                fr_obj["id"] = Value::String(provider_id);
            }
            user_parts.push(json!({ "functionResponse": fr_obj }));
        }
        if !model_parts.is_empty() {
            contents.push(json!({"role": "model", "parts": model_parts}));
        }
        if !user_parts.is_empty() {
            contents.push(json!({"role": "user", "parts": user_parts}));
        }
    }
    let mut body = json!({"contents": contents});
    if !request.system.trim().is_empty() {
        body["systemInstruction"] = json!({"parts": [{"text": request.system}]});
    }
    let mut gen_cfg = Map::new();
    if let Some(limit) = settings.max_tokens {
        gen_cfg.insert("maxOutputTokens".to_owned(), json!(limit));
    }
    if let Some(effort) = settings.effort {
        gen_cfg.insert(
            "thinkingConfig".to_owned(),
            thinking_config(&settings.model, effort),
        );
    }
    if !gen_cfg.is_empty() {
        body["generationConfig"] = Value::Object(gen_cfg);
    }
    if !request.tools.is_empty() {
        let decls = request
            .tools
            .iter()
            .map(|tool| {
                let name = names
                    .alias(&tool.id)
                    .ok_or_else(|| fail("invalid_request", false))?;
                Ok(json!({
                    "name": name,
                    "description": tool.description,
                    "parameters": gemini_schema(tool),
                }))
            })
            .collect::<Result<Vec<Value>, ModelError>>()?;
        body["tools"] = json!([{"functionDeclarations": decls}]);
    }
    let body = serde_json::to_vec(&body).map_err(|_| fail("invalid_request", false))?;
    Ok(Built { body, names })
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
    value
        .pointer("/candidates/0/content/parts")
        .and_then(Value::as_array)
        .is_some_and(|parts| parts.iter().any(|p| p.get("functionCall").is_some()))
}

pub(super) fn parse_body(
    settings: &ApiSettings,
    text: &str,
    request: &ModelRequest,
    names: &NameTable,
) -> Result<ModelStep, ModelError> {
    let chunks: Vec<Value> = if sse::looks_like_sse(text) {
        let mut out = Vec::new();
        for (_, payload) in sse::frames(text) {
            out.push(parse_strict_json(&payload)?);
        }
        if out.is_empty() {
            return Err(invalid());
        }
        out
    } else {
        vec![parse_strict_json(text)?]
    };

    let mut texts = Vec::new();
    let mut calls = Vec::new();
    let mut sigs = Vec::new();
    let mut last_finish: Option<String> = None;
    let mut prompt_tokens: Option<u64> = None;
    let mut out_tokens: Option<u64> = None;
    let mut saw_candidate = false;
    let turn = request.exchanges.len();

    for chunk in &chunks {
        if let Some(usage) = chunk.get("usageMetadata") {
            if let Some(p) = usage.get("promptTokenCount").and_then(Value::as_u64) {
                prompt_tokens = Some(p);
            }
            let cand = usage.get("candidatesTokenCount").and_then(Value::as_u64);
            let thoughts = usage
                .get("thoughtsTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if let Some(c) = cand {
                out_tokens = Some(c.saturating_add(thoughts));
            }
        }
        let Some(candidate) = chunk
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        else {
            continue;
        };
        saw_candidate = true;
        if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
            last_finish = Some(reason.to_owned());
        }
        if let Some(parts) = candidate
            .pointer("/content/parts")
            .and_then(Value::as_array)
        {
            for part in parts {
                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                if let Some(t) = part.get("text").and_then(Value::as_str)
                    && !t.is_empty()
                {
                    texts.push(t.to_owned());
                }
                if let Some(fc) = part.get("functionCall") {
                    if calls.len() >= MAX_CALLS {
                        return Err(fail("too_many_calls", false));
                    }
                    let raw_name = fc.get("name").and_then(Value::as_str).ok_or_else(invalid)?;
                    let tool = names
                        .tool(raw_name)
                        .ok_or_else(|| fail("unknown_tool", false))?;
                    let args = match fc.get("args") {
                        Some(val) => checked_args(val.clone())?,
                        None => return Err(fail("invalid_tool_args", false)),
                    };
                    let provider_id = fc
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    if provider_id.is_some_and(|s| s.len() > MAX_CALL_ID) {
                        return Err(invalid());
                    }
                    let sig = part
                        .get("thoughtSignature")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    if sig.is_some_and(|s| s.len() > MAX_SIGNATURE) {
                        return Err(fail("unsupported_tool_signature", false));
                    }
                    let index = calls.len();
                    calls.push(PendingCall {
                        call: call_id(&request.attempt.run, turn, index),
                        tool: tool.clone(),
                        args: JsonPayload(args),
                    });
                    sigs.push(CallState {
                        id: provider_id.map(str::to_owned),
                        signature: sig.map(str::to_owned),
                    });
                }
            }
        }
    }

    if !saw_candidate {
        return Err(invalid());
    }
    match last_finish.as_deref() {
        Some("MAX_TOKENS") => return Err(fail("output_limit", false)),
        Some(
            "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY",
        ) => return Err(fail("content_filter", false)),
        Some("MALFORMED_FUNCTION_CALL") => return Err(fail("invalid_tool_args", false)),
        Some("STOP") => {}
        Some(_) | None => return Err(invalid()),
    }

    let (usage, measured) = token_usage(prompt_tokens, out_tokens);
    let text = texts.concat();
    if calls.is_empty() {
        return Ok(ModelStep::Final {
            text,
            usage,
            outcome: RunOutcome {
                usage: measured,
                truncated: false,
            },
        });
    }
    let state = encode_state(&sigs, &settings.fingerprint())?;
    Ok(ModelStep::Calls {
        text,
        calls,
        usage,
        measured,
        state,
    })
}
