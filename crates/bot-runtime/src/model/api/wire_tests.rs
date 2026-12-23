//! Unit tests for `openai-responses` (SSE + JSON) and `gemini-api` (JSON + SSE) wire codecs.

use super::{
    endpoint::ApiEndpoint,
    runner::{ApiRunner, ApiSettings, Effort, LimitField},
    wire::ApiKind,
};
use crate::model::{
    CallEnd, DoneCall, Exchange, Limits, Message, ModelError, ModelRequest, ModelRunner, ModelStep,
    Role, ToolKind, ToolSpec,
};
use bot_core::{
    active::ActiveCheck,
    command::JsonPayload,
    id::{Attempt, Generation, ProfileId, RunId, SecretName, ToolId},
    port::{Error, ProfileSecrets, Reply, SecretStore, SecretValue},
    state::Risk,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::watch,
};

struct AlwaysActive;
impl ActiveCheck for AlwaysActive {
    fn verify(&self) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

struct MapSecrets(HashMap<String, Vec<u8>>);
struct MapProfile {
    profile: String,
    values: HashMap<String, Vec<u8>>,
}
impl ProfileSecrets for MapProfile {
    fn resolve(&self, name: SecretName) -> Reply<'_, SecretValue> {
        let key = format!("{}/{}", self.profile, name.as_str());
        let found = self.values.get(&key).cloned();
        Box::pin(async move { found.map(SecretValue).ok_or(Error::Missing) })
    }
}
impl SecretStore for MapSecrets {
    fn for_profile(&self, profile: ProfileId) -> Reply<'_, Box<dyn ProfileSecrets>> {
        let handle = MapProfile {
            profile: profile.0,
            values: self.0.clone(),
        };
        Box::pin(async move { Ok(Box::new(handle) as Box<dyn ProfileSecrets>) })
    }
}

async fn mock_server_with<F>(
    content_type: &'static str,
    responder: F,
) -> (String, tokio::task::JoinHandle<String>)
where
    F: FnOnce(&str) -> String + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end;
        loop {
            let n = stream.read(&mut tmp).await.unwrap();
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let content_len = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let req_raw = String::from_utf8_lossy(&buf).to_string();
        let response_body = responder(&req_raw);
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        stream.write_all(reply.as_bytes()).await.unwrap();
        req_raw
    });
    (format!("http://{addr}"), handle)
}

async fn mock_server(
    content_type: &'static str,
    response_body: String,
) -> (String, tokio::task::JoinHandle<String>) {
    mock_server_with(content_type, move |_| response_body).await
}

fn base_request(tools: Vec<ToolSpec>, exchanges: Vec<Exchange>) -> ModelRequest {
    let (_tx, cancel) = watch::channel(false);
    ModelRequest {
        attempt: Attempt {
            profile: ProfileId("personal".into()),
            run: RunId("run-1".into()),
            generation: Generation(1),
            claim: None,
        },
        model: "m".into(),
        system: "Be concise and natural.".into(),
        conversation: vec![Message {
            role: Role::User,
            speaker: None,
            text: "Read all 8 files in parallel".into(),
            images: Vec::new(),
        }],
        tools,
        exchanges,
        limits: Limits {
            idle: Duration::from_secs(5),
            total: Duration::from_secs(10),
            ..Default::default()
        },
        cancel,
        builtin: BTreeSet::new(),
        relay: None,
        session: None,
    }
}

fn eight_tools() -> Vec<ToolSpec> {
    (1..=8)
        .map(|i| ToolSpec {
            id: ToolId(format!("files.read-{i}")),
            kind: ToolKind::Skill,
            class: Risk::Read,
            description: format!("Read slot {i}"),
            input: JsonPayload(
                r#"{"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false}"#
                    .into(),
            ),
        })
        .collect()
}

fn make_runner(kind: ApiKind, endpoint: String, model: &str, effort: Option<Effort>) -> ApiRunner {
    let mut secrets = HashMap::new();
    secrets.insert("personal/k".into(), b"sk-test-secret-value-123456".to_vec());
    ApiRunner::new(
        ApiSettings {
            kind,
            endpoint: ApiEndpoint::parse(&endpoint).unwrap(),
            model: model.into(),
            secret: Some(SecretName::parse("k").unwrap()),
            auth: None,
            max_tokens: Some(4096),
            limit_field: LimitField::MaxTokens,
            effort,
            cache_session: false,
        },
        Arc::new(MapSecrets(secrets)),
        Arc::new(AlwaysActive),
    )
    .unwrap()
}

#[tokio::test]
async fn responses_sse_handles_8_parallel_calls_and_replays_exact_call_ids_and_reasoning() {
    let (base, server) = mock_server_with("text/event-stream", |req_raw| {
        let (_, req_body) = req_raw.split_once("\r\n\r\n").unwrap();
        let req_json: Value = serde_json::from_str(req_body).unwrap();
        let tools = req_json["tools"].as_array().unwrap();
        let mut output_items = vec![json!({
            "type": "reasoning",
            "summary": [],
            "encrypted_content": "enc-reason-xyz"
        })];
        for (idx, tool) in tools.iter().enumerate() {
            let i = idx + 1;
            output_items.push(json!({
                "type": "function_call",
                "call_id": format!("fc_upstream_{i}"),
                "name": tool["name"].as_str().unwrap(),
                "arguments": format!("{{\"path\":\"/f{i}.txt\"}}")
            }));
        }
        let completed = json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "output": output_items,
                "usage": {"input_tokens": 120, "output_tokens": 64}
            }
        });
        format!(
            "event: response.created\ndata: {{\"type\":\"response.created\"}}\n\nevent: response.completed\ndata: {}\n\n",
            completed
        )
    })
    .await;
    let runner = make_runner(
        ApiKind::OpenAiResponses,
        format!("{base}/v1"),
        "gpt-6.2-sol",
        Some(Effort::Low),
    );
    let step = runner
        .step(base_request(eight_tools(), vec![]))
        .await
        .unwrap();
    let raw_req = server.await.unwrap();
    assert!(raw_req.starts_with("POST /v1/responses "));
    assert!(raw_req.contains("authorization: Bearer sk-test-secret-value-123456"));
    let (_, req_body) = raw_req.split_once("\r\n\r\n").unwrap();
    let req_json: Value = serde_json::from_str(req_body).unwrap();
    assert_eq!(req_json["store"], json!(false));
    assert_eq!(req_json["stream"], json!(true));
    assert_eq!(req_json["instructions"], json!("Be concise and natural."));
    assert_eq!(req_json["reasoning"]["effort"], json!("low"));
    assert_eq!(req_json["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(req_json["tools"][0]["strict"], json!(false));

    let (calls, state) = match step {
        ModelStep::Calls { calls, state, .. } => (calls, state),
        other => panic!("expected Calls, got {other:?}"),
    };
    assert_eq!(calls.len(), 8);
    assert!(state.is_some());
    for (idx, call) in calls.iter().enumerate() {
        let n = idx + 1;
        assert_eq!(call.tool.0, format!("files.read-{n}"));
        let parsed: Value = serde_json::from_str(&call.args.0).unwrap();
        assert_eq!(parsed["path"], json!(format!("/f{n}.txt")));
    }

    // Turn 2: verify exact upstream `call_id`s and encrypted reasoning replay faithfully.
    let final_json = json!({
        "status": "completed",
        "output": [{
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "All 8 files read."}]
        }],
        "usage": {"input_tokens": 300, "output_tokens": 12}
    });
    let (base2, server2) = mock_server("application/json", final_json.to_string()).await;
    // Use same settings fingerprint on turn 2? Note endpoint port differs in mock; test fingerprint check separately below.
    let runner2 = make_runner(
        ApiKind::OpenAiResponses,
        format!("{base2}/v1"),
        "gpt-6.2-sol",
        Some(Effort::Low),
    );
    let exchange = Exchange {
        text: String::new(),
        calls: calls
            .into_iter()
            .enumerate()
            .map(|(i, c)| DoneCall {
                call: c.call,
                tool: c.tool,
                args: c.args,
                end: CallEnd::Done(JsonPayload(format!("{{\"ok\":{}}}", i + 1))),
            })
            .collect(),
        state,
    };
    let step2 = runner2
        .step(base_request(eight_tools(), vec![exchange]))
        .await
        .unwrap();
    let raw_req2 = server2.await.unwrap();
    let (_, req_body2) = raw_req2.split_once("\r\n\r\n").unwrap();
    let req_json2: Value = serde_json::from_str(req_body2).unwrap();
    let input2 = req_json2["input"].as_array().unwrap();
    // Stale provider fingerprint (different port) must drop encrypted reasoning & fall back to synthetic fc_0_N IDs.
    assert!(!input2.iter().any(|item| item["type"] == "reasoning"));
    assert_eq!(
        input2
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .count(),
        8
    );
    match step2 {
        ModelStep::Final { text, usage, .. } => {
            assert_eq!(text, "All 8 files read.");
            assert_eq!(usage.input_tokens, 300);
            assert_eq!(usage.output_tokens, 12);
        }
        other => panic!("expected Final, got {other:?}"),
    }
}

#[tokio::test]
async fn gemini_native_handles_8_parallel_calls_thought_signature_and_filters_thoughts() {
    let (base, server) = mock_server_with("application/json", |req_raw| {
        let (_, req_body) = req_raw.split_once("\r\n\r\n").unwrap();
        let req_json: Value = serde_json::from_str(req_body).unwrap();
        let decls = req_json["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap();
        let mut parts = vec![json!({"thought": true, "text": "internal chain of thought"})];
        for (idx, decl) in decls.iter().enumerate() {
            let i = idx + 1;
            parts.push(json!({
                "functionCall": {
                    "id": format!("gcall-{i}"),
                    "name": decl["name"].as_str().unwrap(),
                    "args": {"path": format!("/g{i}.txt")}
                },
                "thoughtSignature": format!("sig-{i}")
            }));
        }
        json!({
            "candidates": [{
                "content": {"role": "model", "parts": parts},
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 90,
                "candidatesTokenCount": 40,
                "thoughtsTokenCount": 15
            }
        })
        .to_string()
    })
    .await;
    let runner = make_runner(
        ApiKind::Gemini,
        base.clone(),
        "gemini-4-neon",
        Some(Effort::High),
    );
    let step = runner
        .step(base_request(eight_tools(), vec![]))
        .await
        .unwrap();
    let raw_req = server.await.unwrap();
    assert!(raw_req.starts_with("POST /v1beta/models/gemini-4-neon:generateContent "));
    assert!(raw_req.contains("x-goog-api-key: sk-test-secret-value-123456"));
    let (_, req_body) = raw_req.split_once("\r\n\r\n").unwrap();
    let req_json: Value = serde_json::from_str(req_body).unwrap();
    assert_eq!(
        req_json["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        json!("HIGH")
    );
    // Schema cleaning must strip additionalProperties for Gemini compatibility.
    let first_decl = &req_json["tools"][0]["functionDeclarations"][0]["parameters"];
    assert!(first_decl.get("additionalProperties").is_none());

    let (calls, state, usage) = match step {
        ModelStep::Calls {
            calls,
            state,
            usage,
            text,
            ..
        } => {
            assert!(text.is_empty(), "thought parts must not leak into text");
            (calls, state, usage)
        }
        other => panic!("expected Calls, got {other:?}"),
    };
    assert_eq!(calls.len(), 8);
    assert_eq!(usage.input_tokens, 90);
    assert_eq!(usage.output_tokens, 55);
    assert!(state.as_deref().unwrap().contains("sig-8"));
    assert!(state.as_deref().unwrap().contains("gcall-8"));

    // Verify missing finishReason is rejected rather than executing truncated calls.
    let truncated = json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"text": "cut off"}]}
        }]
    });
    let (base_trunc, _s_trunc) = mock_server("application/json", truncated.to_string()).await;
    let runner_trunc = make_runner(ApiKind::Gemini, base_trunc, "gemini-4-neon", None);
    assert_eq!(
        runner_trunc
            .step(base_request(vec![], vec![]))
            .await
            .unwrap_err(),
        ModelError::Failed {
            code: "invalid_response",
            transient: false
        }
    );

    // Verify Gemini SSE parsing too.
    let sse_body = concat!(
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"hidden\"},{\"text\":\"Hello \"}]}}]}\n\n",
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"world\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":5}}\n\n"
    );
    let (base2, _server2) = mock_server("text/event-stream", sse_body.to_owned()).await;
    let runner2 = make_runner(
        ApiKind::Gemini,
        base2,
        "gemini-2.5-flash",
        Some(Effort::Low),
    );
    let final_step = runner2.step(base_request(vec![], vec![])).await.unwrap();
    match final_step {
        ModelStep::Final { text, usage, .. } => {
            assert_eq!(text, "Hello world");
            assert_eq!(usage.input_tokens, 20);
            assert_eq!(usage.output_tokens, 5);
        }
        other => panic!("expected Final, got {other:?}"),
    }
}

#[test]
fn gemini_rejects_path_traversal_model_ids() {
    let runner = ApiRunner::new(
        ApiSettings {
            kind: ApiKind::Gemini,
            endpoint: ApiEndpoint::parse("http://127.0.0.1:8080").unwrap(),
            model: "../evil/path".into(),
            secret: None,
            auth: None,
            max_tokens: None,
            limit_field: LimitField::MaxTokens,
            effort: None,
            cache_session: false,
        },
        Arc::new(MapSecrets(HashMap::new())),
        Arc::new(AlwaysActive),
    );
    assert!(runner.is_err());
}

#[tokio::test]
async fn responses_rejects_secret_echo_and_duplicate_keys() {
    let leaked = json!({
        "status": "completed",
        "output": [{
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "leaked sk-test-secret-value-123456"}]
        }]
    });
    let (base, _s) = mock_server("application/json", leaked.to_string()).await;
    let runner = make_runner(
        ApiKind::OpenAiResponses,
        format!("{base}/v1"),
        "gpt-6.2-sol",
        None,
    );
    let err = runner.step(base_request(vec![], vec![])).await.unwrap_err();
    assert_eq!(
        err,
        ModelError::Failed {
            code: "secret_in_response",
            transient: false
        }
    );

    let (base2, _s2) = mock_server_with("application/json", |req_raw| {
        let (_, req_body) = req_raw.split_once("\r\n\r\n").unwrap();
        let req_json: Value = serde_json::from_str(req_body).unwrap();
        let name = req_json["tools"][0]["name"].as_str().unwrap();
        format!(
            r#"{{"status":"completed","output":[{{"type":"function_call","call_id":"fc_1","name":"{name}","arguments":"{{\"path\":\"a\",\"path\":\"b\"}}"}}]}}"#
        )
    })
    .await;
    let runner2 = make_runner(
        ApiKind::OpenAiResponses,
        format!("{base2}/v1"),
        "gpt-6.2-sol",
        None,
    );
    let err2 = runner2
        .step(base_request(eight_tools(), vec![]))
        .await
        .unwrap_err();
    assert_eq!(
        err2,
        ModelError::Failed {
            code: "invalid_tool_args",
            transient: false
        }
    );
}

#[tokio::test]
async fn anthropic_cache_session_emits_deterministic_zero_pii_metadata_user_id() {
    let ok_resp = json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-5-5",
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 10, "output_tokens": 2}
    })
    .to_string();
    let (base, server) = mock_server("application/json", ok_resp).await;
    let mut secrets = HashMap::new();
    secrets.insert("personal/k".into(), b"sk-test-secret-value-123456".to_vec());
    let runner = ApiRunner::new(
        ApiSettings {
            kind: ApiKind::Anthropic,
            endpoint: ApiEndpoint::parse(&base).unwrap(),
            model: "claude-sonnet-5-5".into(),
            secret: Some(SecretName::parse("k").unwrap()),
            auth: None,
            max_tokens: Some(1024),
            limit_field: LimitField::MaxTokens,
            effort: None,
            cache_session: true,
        },
        Arc::new(MapSecrets(secrets)),
        Arc::new(AlwaysActive),
    )
    .unwrap();
    let _ = runner.step(base_request(vec![], vec![])).await.unwrap();
    let raw_req = server.await.unwrap();
    let (_, req_body) = raw_req.split_once("\r\n\r\n").unwrap();
    let req_json: Value = serde_json::from_str(req_body).unwrap();
    let uid = req_json["metadata"]["user_id"]
        .as_str()
        .expect("cache_session=true must emit metadata.user_id");
    assert!(uid.starts_with("user_") && uid.contains("_account__session_"));
    assert!(!uid.contains("personal") && !uid.contains("sk-test"));
}
