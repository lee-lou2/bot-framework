//! Pure unit tests for direct API runner endpoints, tool aliasing, request building, and response parsing.

mod anthropic;
mod anthropic_cache;
mod endpoint;
mod names;
mod openai;
mod strict;

use super::{ApiEndpoint, ApiKind, ApiSettings, wire};
use crate::model::{
    CallEnd, DoneCall, Exchange, Limits, Message, ModelRequest, Role, ToolKind, ToolSpec,
};
use bot_core::{
    command::JsonPayload,
    id::{
        Attempt, CallId, ClaimEpoch, Generation, PrincipalId, ProfileId, RunId, SecretName, ToolId,
    },
    state::Risk,
};
use serde_json::Value;
use std::collections::BTreeSet;
use tokio::sync::watch;

pub(super) fn user(text: &str) -> Message {
    Message {
        role: Role::User,
        speaker: Some(PrincipalId("local:owner".into())),
        text: text.into(),
        images: Vec::new(),
    }
}

pub(super) fn assistant(text: &str) -> Message {
    Message {
        role: Role::Assistant,
        speaker: None,
        text: text.into(),
        images: Vec::new(),
    }
}

pub(super) fn tool(id: &str, description: &str, schema: &str) -> ToolSpec {
    ToolSpec {
        id: ToolId(id.into()),
        kind: ToolKind::Skill,
        class: Risk::Read,
        description: description.into(),
        input: JsonPayload(schema.into()),
    }
}

pub(super) fn request(
    conversation: Vec<Message>,
    tools: Vec<ToolSpec>,
    exchanges: Vec<Exchange>,
) -> ModelRequest {
    ModelRequest {
        attempt: Attempt {
            profile: ProfileId("personal".into()),
            run: RunId("run-1".into()),
            generation: Generation(1),
            claim: Some(ClaimEpoch(1)),
        },
        model: "assistant".into(),
        system: "You are a schedule assistant. Summarize the user's schedule concisely.".into(),
        conversation,
        tools,
        exchanges,
        limits: Limits::default(),
        cancel: watch::channel(false).1,
        builtin: BTreeSet::new(),
        relay: None,
        session: None,
    }
}

pub(super) fn settings(kind: ApiKind) -> ApiSettings {
    ApiSettings {
        kind,
        endpoint: ApiEndpoint::parse("https://api.example.com/v1").unwrap(),
        model: "model-x".into(),
        secret: SecretName::parse("model-key"),
        auth: None,
        max_tokens: None,
        limit_field: Default::default(),
        effort: None,
        cache_session: false,
    }
}

pub(super) fn done_call(id: &str, tool: &str, args: &str, end: CallEnd) -> DoneCall {
    DoneCall {
        call: CallId(id.into()),
        tool: ToolId(tool.into()),
        args: JsonPayload(args.into()),
        end,
    }
}

pub(super) fn exchange(text: &str, calls: Vec<DoneCall>, state: Option<&str>) -> Exchange {
    Exchange {
        text: text.into(),
        calls,
        state: state.map(str::to_owned),
    }
}

pub(super) fn body_of(kind: ApiKind, request: &ModelRequest) -> Value {
    let built = kind
        .build(&settings(kind), request)
        .unwrap_or_else(|e| panic!("failed to build request: {e:?}"));
    serde_json::from_slice(&built.body).unwrap()
}

#[test]
fn multimodal_images_serialize_for_all_four_api_dialects() {
    let png = bot_core::media::ImagePart::validated(
        "image/png",
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
    )
    .unwrap();
    let mut msg = user("Check this receipt");
    msg.images = vec![png.clone()];
    let req = request(vec![msg], vec![], vec![]);
    for kind in [
        ApiKind::Anthropic,
        ApiKind::OpenAi,
        ApiKind::OpenAiResponses,
        ApiKind::Gemini,
    ] {
        let mut s = settings(kind);
        if kind == ApiKind::Gemini {
            s.model = "gemini-3-flash".into();
        }
        let body: Value = serde_json::from_slice(&kind.build(&s, &req).unwrap().body).unwrap();
        match kind {
            ApiKind::Anthropic => {
                assert_eq!(body["messages"][0]["content"][0]["type"], "image");
                assert_eq!(
                    body["messages"][0]["content"][0]["source"]["media_type"],
                    "image/png"
                );
                assert_eq!(body["messages"][0]["content"][1]["type"], "text");
            }
            ApiKind::OpenAi => {
                let p = &body["messages"][1]["content"];
                assert_eq!(p[0]["type"], "text");
                assert_eq!(p[1]["type"], "image_url");
                assert!(
                    p[1]["image_url"]["url"]
                        .as_str()
                        .unwrap()
                        .starts_with("data:image/png;base64,")
                );
            }
            ApiKind::OpenAiResponses => {
                let p = &body["input"][0]["content"];
                assert_eq!(p[0]["type"], "input_text");
                assert_eq!(p[1]["type"], "input_image");
                assert!(
                    p[1]["image_url"]
                        .as_str()
                        .unwrap()
                        .starts_with("data:image/png;base64,")
                );
            }
            ApiKind::Gemini => {
                let p = &body["contents"][0]["parts"];
                assert_eq!(p[0]["inlineData"]["mimeType"], "image/png");
                assert_eq!(p[0]["inlineData"]["data"], png.data);
                assert!(p[1]["text"].is_string());
            }
        }
    }
}

#[test]
fn schema_of_drops_only_duplicate_root_description_and_preserves_top_level_and_nested() {
    let dup = tool(
        "agenda.list",
        "List agenda events",
        r#"{"type":"object","description":"List agenda events","properties":{"day":{"type":"string","description":"List agenda events"}}}"#,
    );
    let distinct = tool(
        "agenda.find",
        "Find agenda events",
        r#"{"type":"object","description":"Search parameters","properties":{"q":{"type":"string"}}}"#,
    );
    let empty_top = tool(
        "agenda.raw",
        "",
        r#"{"type":"object","description":"Schema only description"}"#,
    );
    let dup_schema = wire::schema_of(&dup);
    assert!(dup_schema.get("description").is_none());
    assert_eq!(
        dup_schema["properties"]["day"]["description"],
        "List agenda events"
    );
    assert_eq!(
        wire::schema_of(&distinct)["description"],
        "Search parameters"
    );
    assert_eq!(
        wire::schema_of(&empty_top)["description"],
        "Schema only description"
    );
    let req = request(vec![user("check")], vec![dup, distinct], vec![]);
    let body = body_of(ApiKind::Anthropic, &req);
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools[0]["description"], "List agenda events");
    assert!(tools[0]["input_schema"].get("description").is_none());
    assert_eq!(tools[1]["description"], "Find agenda events");
    assert_eq!(tools[1]["input_schema"]["description"], "Search parameters");
}
