//! A brief agent is listed no tool over stored data through the relay, and a call by name is refused.

use super::*;

#[tokio::test]
async fn a_brief_agent_is_listed_no_tool_over_stored_data_and_cannot_call_one() {
    let r = plain().await;
    let mut source = (*world()).clone();
    let main = source.agents.get_mut(&AgentId("main".into())).unwrap();
    main.context = bot_core::profile::AgentContext::Brief;
    r.catalog.publish(Arc::new(source));

    let list = rpc(&r, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).await;
    let value: serde_json::Value = serde_json::from_str(&list.body).unwrap();
    let names: Vec<&str> = value["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["echo_drop", "echo_say"]);

    // Called by name all the same, as a model told to by a page might.
    let call = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"request_stop","arguments":{},"_meta":{"claudecode/toolUseId":"toolu_s1"}}}"#;
    let reply = rpc(&r, call).await;
    let value: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(
        value["result"]["content"][0]["text"], "denied",
        "{}",
        reply.body
    );
    assert!(r.runner.jobs().is_empty());
}
