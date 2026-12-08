//! Tests for `/mcp` Streamable HTTP SSE keepalive streaming and disconnect durability.

use super::*;

fn post_mcp_accept(token: &str, accept: &str, body: &str) -> Vec<u8> {
    format!(
        "POST /mcp HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nAccept: {accept}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn content_type(reply: &Reply) -> Option<&str> {
    reply
        .headers
        .iter()
        .find(|(k, _)| k == "content-type")
        .map(|(_, v)| v.as_str())
}

#[tokio::test]
async fn mcp_tools_call_streams_sse_keepalives_when_client_accepts_event_stream() {
    let r = rig(|cfg| cfg.mcp_keepalive = Duration::from_millis(20), |_| {}).await;
    let gate = r.runner.hold_next();
    r.runner.script(Ran::Done(JsonPayload(
        r#"{"content":[{"text":"slow-ok","type":"text"}],"isError":false}"#.into(),
    )));
    let call = r#"{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"echo_say","arguments":{"text":"hi"},"_meta":{"claudecode/toolUseId":"toolu_sse1"}}}"#;
    let req = post_mcp_accept(&r.token, "application/json, text/event-stream", call);
    let addr = r.front.addr();
    let client = tokio::spawn(async move { raw(addr, &req).await });
    tokio::time::sleep(Duration::from_millis(75)).await;
    gate.add_permits(1);
    let reply = client.await.unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(
        content_type(&reply),
        Some("text/event-stream; charset=utf-8")
    );
    let keepalives = reply.body.matches(": keepalive\n\n").count();
    assert!(
        keepalives >= 2,
        "expected >= 2 keepalives while waiting, got {keepalives}: {:?}",
        reply.body
    );
    let data = reply
        .body
        .split("event: message\ndata: ")
        .nth(1)
        .and_then(|rest| rest.strip_suffix("\n\n"))
        .expect("SSE message frame");
    let value: serde_json::Value = serde_json::from_str(data).unwrap();
    assert_eq!(value["id"], 42);
    assert_eq!(value["result"]["content"][0]["text"], "slow-ok");
}

#[tokio::test]
async fn mcp_non_call_methods_and_non_sse_accept_keep_plain_json_responses() {
    let r = plain().await;
    let accept_both = "application/json, text/event-stream";
    let init = raw(
        r.front.addr(),
        &post_mcp_accept(
            &r.token,
            accept_both,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
        ),
    )
    .await;
    assert_eq!(init.status, 200);
    assert_eq!(content_type(&init), Some("application/json"));

    let list = raw(
        r.front.addr(),
        &post_mcp_accept(
            &r.token,
            accept_both,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        ),
    )
    .await;
    assert_eq!(list.status, 200);
    assert_eq!(content_type(&list), Some("application/json"));

    let notify = raw(
        r.front.addr(),
        &post_mcp_accept(
            &r.token,
            accept_both,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        ),
    )
    .await;
    assert_eq!(notify.status, 202);

    let bad = raw(
        r.front.addr(),
        &post_mcp_accept(&r.token, accept_both, "not json"),
    )
    .await;
    assert_eq!(bad.status, 400);
    assert_eq!(content_type(&bad), Some("application/json"));

    let call = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"echo_say","arguments":{},"_meta":{"claudecode/toolUseId":"toolu_plain1"}}}"#;
    for accept in ["application/json", "text/event-stream;q=0"] {
        let reply = raw(r.front.addr(), &post_mcp_accept(&r.token, accept, call)).await;
        assert_eq!(reply.status, 200, "{accept}");
        assert_eq!(content_type(&reply), Some("application/json"), "{accept}");
    }
}

#[tokio::test]
async fn sse_client_disconnect_mid_call_does_not_abort_broker_settlement() {
    let r = rig(|cfg| cfg.mcp_keepalive = Duration::from_millis(15), |_| {}).await;
    let gate = r.runner.hold_next();
    r.runner.script(Ran::Done(JsonPayload(
        r#"{"content":[{"text":"settled","type":"text"}],"isError":false}"#.into(),
    )));
    let call = r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"echo_say","arguments":{},"_meta":{"claudecode/toolUseId":"toolu_drop1"}}}"#;
    let req = post_mcp_accept(&r.token, "application/json, text/event-stream", call);
    let mut stream = TcpStream::connect(r.front.addr()).await.unwrap();
    stream.write_all(&req).await.unwrap();
    // Wait for the initial SSE response head + keepalive, then abruptly drop the client socket.
    let mut buf = [0u8; 256];
    let n = timeout(Duration::from_secs(2), stream.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&buf[..n]).contains("text/event-stream"),
        "expected SSE response head"
    );
    drop(stream);
    // Let at least one keepalive tick hit the closed socket before releasing the tool.
    tokio::time::sleep(Duration::from_millis(50)).await;
    gate.add_permits(1);
    let call_id = CallId("m-toolu_drop1".into());
    for _ in 0..40 {
        if let Some(rec) = r
            .ledger
            .lookup(r.attempt.clone(), call_id.clone())
            .await
            .unwrap()
            && matches!(rec.phase, bot_core::ledger::CallPhase::Done(_))
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    panic!("broker call did not settle to Done after SSE client disconnect");
}
