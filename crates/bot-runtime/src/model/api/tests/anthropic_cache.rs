//! Anthropic KV-cache breakpoint tests for prior history tail and the 4-breakpoint cap.

use super::{assistant, body_of, done_call, exchange, request, tool, user};
use crate::model::CallEnd;
use crate::model::api::ApiKind;
use serde_json::{Value, json};

const KIND: ApiKind = ApiKind::Anthropic;
const SCHEMA: &str = r#"{"type":"object","properties":{"event":{"type":"string"}}}"#;

fn count_cache_control(value: &Value) -> usize {
    match value {
        Value::Object(map) => {
            usize::from(map.contains_key("cache_control"))
                + map.values().map(count_cache_control).sum::<usize>()
        }
        Value::Array(items) => items.iter().map(count_cache_control).sum(),
        _ => 0,
    }
}

fn tiny_png() -> bot_core::media::ImagePart {
    bot_core::media::ImagePart::validated(
        "image/png",
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
    )
    .unwrap()
}

#[test]
fn turn_zero_marks_long_history_tail_and_stays_within_four_breakpoints() {
    let history = "h".repeat(2048);
    let req = request(
        vec![
            user("earlier question"),
            assistant(&history),
            user("current"),
        ],
        vec![tool("agenda.list", "List agenda events", SCHEMA)],
        vec![],
    );
    let body = body_of(KIND, &req);
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["content"], "earlier question");
    assert_eq!(
        messages[1]["content"],
        json!([{
            "type": "text",
            "text": history,
            "cache_control": {"type": "ephemeral"},
        }])
    );
    assert_eq!(messages[2]["content"], "current");
    assert_eq!(count_cache_control(&body), 3);
}

#[test]
fn short_history_or_long_current_turn_alone_adds_no_history_breakpoint() {
    let below = "a".repeat(2046);
    let req = request(
        vec![user("q"), assistant(&below), user(&"z".repeat(4096))],
        vec![tool("agenda.list", "List agenda events", SCHEMA)],
        vec![],
    );
    // History bytes = 1 ("q") + 2046 = 2047 < 2048.
    let body = body_of(KIND, &req);
    let messages = body["messages"].as_array().unwrap();
    assert!(messages[1]["content"].is_string());
    assert_eq!(count_cache_control(&body), 2);
}

#[test]
fn exact_threshold_across_history_messages_marks_array_history_tail_last_block() {
    let mut prior = assistant(&"b".repeat(1048));
    prior.images = vec![tiny_png()];
    let req = request(
        vec![user(&"a".repeat(1000)), prior, user("follow-up")],
        vec![],
        vec![],
    );
    let body = body_of(KIND, &req);
    let blocks = body["messages"][1]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "image");
    assert!(blocks[0].get("cache_control").is_none());
    assert_eq!(blocks[1]["type"], "text");
    assert_eq!(blocks[1]["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(count_cache_control(&body), 2);

    let mut image_only = assistant("");
    image_only.images = vec![tiny_png()];
    let req = request(
        vec![user(&"a".repeat(2048)), image_only, user("describe")],
        vec![],
        vec![],
    );
    let body = body_of(KIND, &req);
    let blocks = body["messages"][1]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["type"], "image");
    assert_eq!(blocks[0]["cache_control"], json!({"type": "ephemeral"}));
}

#[test]
fn multiturn_exchange_with_long_history_uses_four_distinct_breakpoints() {
    let history = "h".repeat(2200);
    let req = request(
        vec![user("old"), assistant(&history), user("now")],
        vec![tool("agenda.list", "List agenda events", SCHEMA)],
        vec![exchange(
            "checking",
            vec![done_call(
                "run-1:0:0",
                "agenda.list",
                "{}",
                CallEnd::Done(bot_core::command::JsonPayload(r#"{"events":[]}"#.into())),
            )],
            None,
        )],
    );
    let body = body_of(KIND, &req);
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 5);
    assert_eq!(
        messages[1]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(
        messages[4]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(
        body["system"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(
        body["tools"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(count_cache_control(&body), 4);
}
