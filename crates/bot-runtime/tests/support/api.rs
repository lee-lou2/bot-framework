//! Shared fixtures for direct API model runner tests: secret store and active-check fakes, dual-dialect reply builders, and runner assembly.
#![allow(dead_code)]

use super::upstream::{FakeApi, Reply, Seen};
use bot_core::{
    active::ActiveCheck,
    id::{ProfileId, SecretName},
    port::{Error, ProfileSecrets, Reply as Port, SecretStore, SecretValue},
};
use bot_runtime::model::{ApiEndpoint, ApiKind, ApiRunner, ApiSettings};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

pub const KEY: &str = "sk-test-0123456789abcdef";

pub struct Keys {
    values: BTreeMap<String, Vec<u8>>,
    unavailable: bool,
    reads: Arc<AtomicUsize>,
}

impl Keys {
    pub fn with(name: &str, value: &[u8]) -> Arc<Self> {
        Arc::new(Self {
            values: BTreeMap::from([(name.to_owned(), value.to_vec())]),
            unavailable: false,
            reads: Arc::default(),
        })
    }

    pub fn empty() -> Arc<Self> {
        Arc::new(Self {
            values: BTreeMap::new(),
            unavailable: false,
            reads: Arc::default(),
        })
    }

    pub fn unavailable() -> Arc<Self> {
        Arc::new(Self {
            values: BTreeMap::new(),
            unavailable: true,
            reads: Arc::default(),
        })
    }

    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

struct Handle {
    values: BTreeMap<String, Vec<u8>>,
    unavailable: bool,
    reads: Arc<AtomicUsize>,
}

impl SecretStore for Keys {
    fn for_profile(&self, _: ProfileId) -> Port<'_, Box<dyn ProfileSecrets>> {
        let handle = Handle {
            values: self.values.clone(),
            unavailable: self.unavailable,
            reads: self.reads.clone(),
        };
        Box::pin(async move {
            if handle.unavailable {
                return Err(Error::Unavailable);
            }
            Ok(Box::new(handle) as Box<dyn ProfileSecrets>)
        })
    }
}

impl ProfileSecrets for Handle {
    fn resolve(&self, name: SecretName) -> Port<'_, SecretValue> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let found = self.values.get(name.as_str()).cloned();
        Box::pin(async move { found.map(SecretValue).ok_or(Error::Missing) })
    }
}

/// Captures `bot_*` tracing event fields on the current thread to verify keys and payloads never leak to logs.
#[derive(Clone, Default)]
pub struct Logs(Arc<std::sync::Mutex<Vec<String>>>);

struct Fields(String);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!("{}={value:?} ", field.name()));
    }
}

impl tracing::Subscriber for Logs {
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        meta.target().starts_with("bot_")
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(fields.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

impl Logs {
    pub fn text(&self) -> String {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).join("\n")
    }

    pub fn len(&self) -> usize {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[derive(Clone, Copy)]
pub enum Gate {
    Open,
    Stale,
    Unreadable,
}

impl ActiveCheck for Gate {
    fn verify(&self) -> Port<'_, ()> {
        let verdict = match self {
            Gate::Open => Ok(()),
            Gate::Stale => Err(Error::Stale),
            Gate::Unreadable => Err(Error::Unavailable),
        };
        Box::pin(async move { verdict })
    }
}

/// Returns `Ok` before the key is read and `Stale` afterward to simulate activation change mid-flight.
pub struct RevokedByKeyRead(pub Arc<Keys>);

impl ActiveCheck for RevokedByKeyRead {
    fn verify(&self) -> Port<'_, ()> {
        let verdict = if self.0.reads() == 0 {
            Ok(())
        } else {
            Err(Error::Stale)
        };
        Box::pin(async move { verdict })
    }
}

pub fn endpoint(kind: ApiKind, api: &FakeApi) -> ApiEndpoint {
    let text = match kind {
        ApiKind::Anthropic | ApiKind::Gemini => api.url(),
        ApiKind::OpenAi | ApiKind::OpenAiResponses => format!("{}/v1", api.url()),
    };
    ApiEndpoint::parse(&text).expect("loopback endpoint")
}

pub fn path(kind: ApiKind) -> &'static str {
    match kind {
        ApiKind::Anthropic => "/v1/messages",
        ApiKind::OpenAi => "/v1/chat/completions",
        ApiKind::OpenAiResponses => "/v1/responses",
        ApiKind::Gemini => "/v1beta/models/model-x:generateContent",
    }
}

pub fn settings(kind: ApiKind, api: &FakeApi, secret: Option<&str>) -> ApiSettings {
    ApiSettings {
        kind,
        endpoint: endpoint(kind, api),
        model: "model-x".into(),
        secret: secret.and_then(SecretName::parse),
        auth: None,
        max_tokens: None,
        limit_field: Default::default(),
        effort: None,
        cache_session: false,
    }
}

pub fn api_runner(kind: ApiKind, api: &FakeApi) -> ApiRunner {
    ApiRunner::new(
        settings(kind, api, Some("model-key")),
        Keys::with("model-key", KEY.as_bytes()),
        Arc::new(Gate::Open),
    )
    .expect("api runner")
}

pub const KINDS: [ApiKind; 4] = [
    ApiKind::Anthropic,
    ApiKind::OpenAi,
    ApiKind::OpenAiResponses,
    ApiKind::Gemini,
];

#[derive(Clone)]
pub struct Call {
    pub tool: &'static str,
    pub args: String,
    pub id: &'static str,
    pub signature: Option<&'static str>,
}

pub fn call(tool: &'static str, args: Value) -> Call {
    Call {
        tool,
        args: args.to_string(),
        id: "call_up",
        signature: None,
    }
}

fn usage_json(kind: ApiKind, usage: Option<(u64, u64)>) -> Value {
    match (kind, usage) {
        (_, None) => json!({}),
        (ApiKind::Anthropic | ApiKind::OpenAiResponses, Some((input, output))) => {
            json!({"input_tokens": input, "output_tokens": output})
        }
        (ApiKind::OpenAi, Some((prompt, completion))) => {
            json!({"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion})
        }
        (ApiKind::Gemini, Some((prompt, completion))) => {
            json!({"promptTokenCount": prompt, "candidatesTokenCount": completion})
        }
    }
}

pub fn text(kind: ApiKind, text: &str, usage: Option<(u64, u64)>) -> Reply {
    let body = match kind {
        ApiKind::Anthropic => json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
            "content": [{"type": "text", "text": text}],
            "stop_reason": "end_turn", "usage": usage_json(kind, usage),
        }),
        ApiKind::OpenAi => json!({
            "id": "chatcmpl-1", "object": "chat.completion",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
            "usage": usage_json(kind, usage),
        }),
        ApiKind::OpenAiResponses => json!({
            "id": "resp_1", "status": "completed",
            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}],
            "usage": usage_json(kind, usage),
        }),
        ApiKind::Gemini => json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": text}]}, "finishReason": "STOP"}],
            "usageMetadata": usage_json(kind, usage),
        }),
    };
    Reply::Json(200, body.to_string())
}

pub fn calls(kind: ApiKind, text: &str, calls: Vec<Call>, usage: Option<(u64, u64)>) -> Reply {
    let text = text.to_owned();
    Reply::With(Arc::new(move |seen: &Seen| {
        let body = match kind {
            ApiKind::Anthropic => {
                let mut content = Vec::new();
                if !text.is_empty() {
                    content.push(json!({"type": "text", "text": text}));
                }
                for call in &calls {
                    let input: Value = serde_json::from_str(&call.args).unwrap();
                    content.push(json!({"type": "tool_use", "id": call.id, "name": seen.alias(call.tool), "input": input}));
                }
                json!({
                    "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
                    "content": content, "stop_reason": "tool_use", "usage": usage_json(kind, usage),
                })
            }
            ApiKind::OpenAi => {
                let items: Vec<Value> = calls
                    .iter()
                    .map(|call| {
                        let mut item = json!({
                            "id": call.id, "type": "function",
                            "function": {"name": seen.alias(call.tool), "arguments": call.args},
                        });
                        if let Some(signature) = call.signature {
                            item["extra_content"] =
                                json!({"google": {"thought_signature": signature}});
                        }
                        item
                    })
                    .collect();
                json!({
                    "id": "chatcmpl-1", "object": "chat.completion",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": if text.is_empty() { Value::Null } else { Value::String(text.clone()) }, "tool_calls": items}, "finish_reason": "tool_calls"}],
                    "usage": usage_json(kind, usage),
                })
            }
            ApiKind::OpenAiResponses => {
                let mut output = Vec::new();
                if !text.is_empty() {
                    output.push(json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}));
                }
                for call in &calls {
                    if let Some(signature) = call.signature {
                        output.push(json!({"type": "reasoning", "summary": [], "encrypted_content": signature}));
                    }
                    output.push(json!({
                        "type": "function_call", "call_id": call.id,
                        "name": seen.alias(call.tool), "arguments": call.args,
                    }));
                }
                json!({
                    "id": "resp_1", "status": "completed", "output": output,
                    "usage": usage_json(kind, usage),
                })
            }
            ApiKind::Gemini => {
                let mut parts = Vec::new();
                if !text.is_empty() {
                    parts.push(json!({"text": text}));
                }
                for call in &calls {
                    let args: Value = serde_json::from_str(&call.args).unwrap();
                    let mut fc = json!({"name": seen.alias(call.tool), "args": args});
                    if !call.id.is_empty() {
                        fc["id"] = json!(call.id);
                    }
                    let mut part = json!({"functionCall": fc});
                    if let Some(signature) = call.signature {
                        part["thoughtSignature"] = json!(signature);
                    }
                    parts.push(part);
                }
                json!({
                    "candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": "STOP"}],
                    "usageMetadata": usage_json(kind, usage),
                })
            }
        };
        Reply::Json(200, body.to_string())
    }))
}

pub fn system_slot(kind: ApiKind, body: &Value) -> String {
    match kind {
        ApiKind::Anthropic => body["system"].to_string(),
        ApiKind::OpenAi => body["messages"][0].to_string(),
        ApiKind::OpenAiResponses => body["instructions"].to_string(),
        ApiKind::Gemini => body["systemInstruction"].to_string(),
    }
}

pub fn convo_slot(kind: ApiKind, body: &Value) -> String {
    match kind {
        ApiKind::Anthropic | ApiKind::OpenAi => body["messages"].to_string(),
        ApiKind::OpenAiResponses => body["input"].to_string(),
        ApiKind::Gemini => body["contents"].to_string(),
    }
}

pub fn last_tool_output(kind: ApiKind, body: &Value) -> Option<String> {
    match kind {
        ApiKind::Anthropic => {
            let content = &body["messages"].as_array()?.last()?["content"];
            content
                .as_str()
                .or_else(|| content[0]["content"].as_str())
                .map(str::to_owned)
        }
        ApiKind::OpenAi => body["messages"]
            .as_array()?
            .last()?
            .get("content")?
            .as_str()
            .map(str::to_owned),
        ApiKind::OpenAiResponses => body["input"]
            .as_array()?
            .iter()
            .rev()
            .find(|item| item["type"] == "function_call_output")?
            .get("output")?
            .as_str()
            .map(str::to_owned),
        ApiKind::Gemini => {
            let resp = body["contents"]
                .as_array()?
                .last()?
                .get("parts")?
                .as_array()?
                .last()?
                .get("functionResponse")?
                .get("response")?;
            resp.get("result")
                .or_else(|| resp.get("error"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        }
    }
}

pub fn assert_replayed_call_and_signature(kind: ApiKind, body: &Value, id: &str, sig: &str) {
    match kind {
        ApiKind::Anthropic => {
            let text = body["messages"].to_string();
            assert!(text.contains("tool_use") && text.contains("tool_result"));
        }
        ApiKind::OpenAi => {
            let messages = body["messages"].as_array().unwrap();
            let a = messages
                .iter()
                .find(|m| m["tool_calls"].is_array())
                .unwrap();
            assert_eq!(a["tool_calls"][0]["id"], id);
            assert_eq!(
                a["tool_calls"][0]["extra_content"],
                json!({"google": {"thought_signature": sig}})
            );
            let r = messages.iter().find(|m| m["role"] == "tool").unwrap();
            assert_eq!(r["tool_call_id"], id);
        }
        ApiKind::OpenAiResponses => {
            let input = body["input"].as_array().unwrap();
            assert!(
                input
                    .iter()
                    .any(|i| i["type"] == "reasoning" && i["encrypted_content"] == sig)
            );
            assert!(
                input
                    .iter()
                    .any(|i| i["type"] == "function_call" && i["call_id"] == id)
            );
            assert!(
                input
                    .iter()
                    .any(|i| i["type"] == "function_call_output" && i["call_id"] == id)
            );
        }
        ApiKind::Gemini => {
            let contents = body["contents"].as_array().unwrap();
            let model = contents.iter().find(|c| c["role"] == "model").unwrap();
            let fc_part = model["parts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p.get("functionCall").is_some())
                .unwrap();
            assert_eq!(fc_part["thoughtSignature"], sig);
            assert_eq!(fc_part["functionCall"]["id"], id);
            let user = contents.iter().rev().find(|c| c["role"] == "user").unwrap();
            let fr_part = user["parts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p.get("functionResponse").is_some())
                .unwrap();
            assert_eq!(fr_part["functionResponse"]["id"], id);
        }
    }
}

pub fn cut(kind: ApiKind, with_call: bool) -> Reply {
    Reply::With(Arc::new(move |seen: &Seen| {
        let body = match kind {
            ApiKind::Anthropic => {
                let content = if with_call {
                    json!([{"type": "tool_use", "id": "t", "name": seen.alias("agenda.delete"), "input": {"event": "e"}}])
                } else {
                    json!([{"type": "text", "text": "partial answer"}])
                };
                json!({"type": "message", "content": content, "stop_reason": "max_tokens", "usage": {"input_tokens": 5, "output_tokens": 4096}})
            }
            ApiKind::OpenAi => {
                let message = if with_call {
                    json!({"content": null, "tool_calls": [{"id": "t", "type": "function", "function": {"name": seen.alias("agenda.delete"), "arguments": "{\"event\":\"e"}}]})
                } else {
                    json!({"content": "partial answer"})
                };
                json!({"choices": [{"message": message, "finish_reason": "length"}], "usage": {"prompt_tokens": 5, "completion_tokens": 4096}})
            }
            ApiKind::OpenAiResponses => {
                let output = if with_call {
                    json!([{"type": "function_call", "call_id": "t", "name": seen.alias("agenda.delete"), "arguments": "{\"event\":\"e"}])
                } else {
                    json!([{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "partial answer"}]}])
                };
                json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "output": output, "usage": {"input_tokens": 5, "output_tokens": 4096}})
            }
            ApiKind::Gemini => {
                let parts = if with_call {
                    json!([{"functionCall": {"name": seen.alias("agenda.delete"), "args": {"event": "e"}}}])
                } else {
                    json!([{"text": "partial answer"}])
                };
                json!({"candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": "MAX_TOKENS"}], "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 4096}})
            }
        };
        Reply::Json(200, body.to_string())
    }))
}
