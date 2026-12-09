//! Built-in `tool.search` authorization, ranking, preflight, and ledger idempotency tests.

use super::*;
use crate::service::preflight::Preflight;
use bot_core::{cli::CliRefusal, profile::Tool};
use serde_json::Value;

fn described_tool(risk: Risk, scopes: &[&str], desc: &str) -> Tool {
    let mut t = tool(risk, scopes);
    t.description = Some(desc.into());
    t
}

fn search_world() -> World {
    let w = World::new();
    let scopes = [
        "run",
        "orders.read",
        "orders.refund",
        "admin.secret",
        "calendar.read",
    ];
    let mut secret_tool = described_tool(Risk::Read, &["orders.read"], "Needs undeclared secret");
    secret_tool.secrets.insert(
        "API_KEY".into(),
        SecretName::parse("undeclared-key").unwrap(),
    );
    let snap = snapshot("personal", "r1")
        .role("member", &["run", "orders.read", "calendar.read"])
        .role("admin", &scopes)
        .member("local:owner", &["member"])
        .policy_scopes(&scopes)
        .tool(
            "main",
            "orders.lookup",
            described_tool(
                Risk::Read,
                &["orders.read"],
                "주문 번호로 배송과 결제 상태를 조회한다",
            ),
        )
        .tool(
            "main",
            "orders.refund",
            described_tool(Risk::Write, &["orders.refund"], "주문 환불을 실행한다"),
        )
        .tool("main", "orders.hidden_secret", secret_tool)
        .tool(
            "main",
            "agenda.list",
            described_tool(Risk::Read, &["calendar.read"], "List calendar events"),
        )
        .build();
    w.publish(snap);
    w.ledger.add_run(run_context(
        "personal",
        "r1",
        1,
        "local:owner",
        "main",
        &["run", "orders.read", "calendar.read"],
    ));
    w
}

fn call_search(w: &World, call: &str, args: &str) -> Result<Value, Error> {
    let raw = done(w.call(call, "tool.search", args));
    Ok(serde_json::from_str(&raw).unwrap())
}

#[test]
fn search_returns_only_authorized_tools_and_supports_korean_queries() {
    let w = search_world();
    let res = call_search(&w, "c1", r#"{"query":"주문 배송 조회"}"#).unwrap();
    // Only `orders.lookup` and `agenda.list` are authorized (refund lacks scope; hidden_secret has undeclared secret).
    assert_eq!(res["total_available"].as_u64(), Some(2));
    let matched = res["matched"].as_array().unwrap();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0]["id"].as_str(), Some("orders.lookup"));
    assert_eq!(matched[0]["class"].as_str(), Some("read"));

    // Explicit query for an unauthorized tool must never reveal its existence.
    let unauth = call_search(&w, "c2", r#"{"query":"orders.refund 환불"}"#).unwrap();
    let ids: Vec<&str> = unauth["matched"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["id"].as_str())
        .collect();
    assert!(
        !ids.contains(&"orders.refund") && !ids.contains(&"orders.hidden_secret"),
        "unauthorized tools leaked: {ids:?}"
    );
}

#[test]
fn search_respects_revocations_in_current_revision() {
    let w = search_world();
    // Publish r2 that removes `orders.lookup` while the run stays pinned to r1.
    let snap_r2 = snapshot("personal", "r2")
        .role("member", &["run", "orders.read", "calendar.read"])
        .member("local:owner", &["member"])
        .policy_scopes(&["run", "orders.read", "calendar.read"])
        .tool(
            "main",
            "agenda.list",
            described_tool(Risk::Read, &["calendar.read"], "List calendar events"),
        )
        .build();
    w.publish(snap_r2);
    let res = call_search(&w, "c1", r#"{"query":"orders.lookup"}"#).unwrap();
    assert_eq!(res["total_available"].as_u64(), Some(1));
    assert!(res["matched"].as_array().unwrap().is_empty());
}

#[test]
fn search_replay_strips_tools_revoked_in_newer_revision() {
    let w = search_world();
    // Initial search under r1 returns `orders.lookup`.
    let first = call_search(&w, "c1", r#"{"query":"orders.lookup"}"#).unwrap();
    assert_eq!(first["matched"].as_array().unwrap().len(), 1);
    assert_eq!(first["matched"][0]["id"].as_str(), Some("orders.lookup"));

    // Publish r2 removing `orders.lookup` and replay the same call ID `c1`.
    let snap_r2 = snapshot("personal", "r2")
        .role("member", &["run", "orders.read", "calendar.read"])
        .member("local:owner", &["member"])
        .policy_scopes(&["run", "orders.read", "calendar.read"])
        .tool(
            "main",
            "agenda.list",
            described_tool(Risk::Read, &["calendar.read"], "List calendar events"),
        )
        .build();
    w.publish(snap_r2);
    let replayed = call_search(&w, "c1", r#"{"query":"orders.lookup"}"#).unwrap();
    assert_eq!(replayed["total_available"].as_u64(), Some(1));
    assert!(
        replayed["matched"].as_array().unwrap().is_empty(),
        "replayed result leaked revoked tool metadata: {replayed}"
    );
}

#[test]
fn search_replays_idempotently_and_rejects_invalid_or_conflicting_calls() {
    let w = search_world();
    let first = done(w.call("c1", "tool.search", r#"{"query":"calendar","limit":5}"#));
    let replay = done(w.call("c1", "tool.search", r#"{"limit":5,"query":"calendar"}"#));
    assert_eq!(first, replay);
    assert!(matches!(
        w.call("c1", "tool.search", r#"{"query":"orders","limit":5}"#),
        Err(Error::Conflict)
    ));
    for bad in [
        r#"{"query":""}"#,
        r#"{"query":"   "}"#,
        r#"{"query":"a","limit":0}"#,
        r#"{"query":"a","limit":21}"#,
        r#"{"query":"a","extra":1}"#,
        r#"{"query":"bad\u0000byte"}"#,
    ] {
        assert!(
            matches!(w.call("c-bad", "tool.search", bad), Err(Error::Invalid)),
            "{bad}"
        );
    }
}

#[test]
fn preflight_validates_tool_search_arguments() {
    let w = search_world();
    let attempt = Attempt {
        profile: ProfileId("personal".into()),
        run: RunId("r1".into()),
        generation: Generation(1),
        claim: Some(w.ledger.claim_epoch("r1")),
    };
    let ok = block_on(w.broker.refusal(
        attempt.clone(),
        ToolId("tool.search".into()),
        JsonPayload(r#"{"query":"orders"}"#.into()),
    ))
    .unwrap();
    assert_eq!(ok, None);
    let bad = block_on(w.broker.refusal(
        attempt,
        ToolId("tool.search".into()),
        JsonPayload(r#"{"query":""}"#.into()),
    ))
    .unwrap();
    assert_eq!(bad, Some(CliRefusal::Invalid));
}
