//! Verifies host `serve` wiring: calls rejected by tool input validation persist a refusal marker in the run checkpoint
//! (`PlannedCalls::with_preflight`), and a chat service that is out holds back only itself.
//!
//! Run: `BOT_CLAUDE_CANARY=required BOT_TEST_DATABASE_URL=... cargo test -p bot-cli --test claude_wiring`
mod claude_support;
mod process_support;

use bot_cli::cli::Role;
use bot_gateway::testing::slack::{FakeSlack, Scripted};
use claude_support::*;
use process_support::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cli_call_the_broker_confirms_as_refused_leaves_the_refusal_marker_in_the_run_checkpoint()
{
    let Some(schema) = Schema::create() else {
        eprintln!("skipped: BOT_TEST_DATABASE_URL not set");
        return;
    };
    let Some(claude) = claude_bin() else {
        return;
    };
    if !have_srt() {
        return;
    }
    let dir = tempfile::Builder::new()
        .prefix("w")
        .tempdir_in("/tmp")
        .unwrap();
    let pkg = package(dir.path(), "#!/bin/sh\nexit 0\n");
    let profile = r#"version: 1
id: personal
timezone: UTC
model: assistant
roles:
  owner: [run, calendar.read]
members:
  - {identity: "local:owner", roles: [owner]}
bindings:
  - {id: desk, adapter: cli, account: owner, agent: main}
secrets: []
policy:
  scopes: [run, calendar.read]
  approve: []
"#;
    let tools = "version: 1\nserver: agenda\ntools:\n  - id: list\n    class: read\n    scopes: [calendar.read]\n    secrets: {}\n    egress: []\n    input: {type: object, properties: {}, additionalProperties: false}\n";
    let rig = Rig::start_hosted(
        schema,
        claude,
        profile,
        &[
            ("agents/main/skills/agenda/SKILL.md", "Queries the agenda."),
            ("agents/main/skills/agenda/tools.yaml", tools),
        ],
        &cli_gateway(),
        &format!(
            r#", "servers": {{"agenda": {{"root": "{}", "command": ["bin/server"]}}}}"#,
            pkg.display()
        ),
        &[Role::Gateway, Role::Worker],
    )
    .await;
    // Undeclared arg `bogus` triggers a pre-execution `Invalid` refusal; preflight records a marker.
    rig.script(tool_turn(
        "msg_w1",
        "toolu_w1",
        "mcp__relay__agenda_list",
        r#"{"bogus":1}"#,
    ));
    rig.script(final_turn(
        "msg_w2",
        "Could not query the agenda due to invalid tool arguments",
    ));
    let out = rig.chat("w1", "Show today's agenda").await;
    assert!(out.status.success(), "{}", said(&out));
    assert!(
        said(&out).contains("invalid tool arguments"),
        "{}",
        said(&out)
    );
    assert_eq!(
        rig.query("select count(*) from {s}.bot_steps where key like 'cli-refusal-%'"),
        "1",
        "confirmed refusal marker must be persisted in run checkpoint"
    );
    assert_eq!(
        rig.query("select body from {s}.bot_steps where key like 'cli-refusal-%'"),
        "\"invalid\""
    );
    assert_eq!(
        rig.query("select count(*) from {s}.bot_calls where state = 'started'"),
        "0"
    );
}

const DESK_AND_SLACK: &str = r#"version: 1
id: personal
timezone: UTC
model: assistant
roles:
  owner: [run]
members:
  - {identity: "local:owner", roles: [owner]}
  - {identity: "slack:home/U1", roles: [owner]}
bindings:
  - {id: desk, adapter: cli, account: owner, agent: main}
  - {id: team, adapter: slack, workspace: home, channel: planning, agent: main}
secrets: []
policy:
  scopes: [run]
  approve: []
"#;

fn slack_is_out(slack: &FakeSlack, times: usize) {
    for _ in 0..times {
        let answer = Scripted::Raw {
            status: 503,
            retry_after: None,
            body: String::new(),
        };
        slack.script("auth.test", answer);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_set_needs_slack_but_one_that_already_ran_starts_without_it_and_slack_joins_later() {
    let (Some(refused), Some(schema)) = (Schema::create(), Schema::create()) else {
        eprintln!("skipped: BOT_TEST_DATABASE_URL not set");
        return;
    };
    let Some(claude) = claude_bin() else {
        return;
    };
    let slack = FakeSlack::start().await;
    let roles = [Role::Gateway];

    slack_is_out(&slack, 1);
    let mut rig = Rig::launch(
        refused,
        claude.clone(),
        DESK_AND_SLACK,
        &[],
        &card_gateway(),
        &roles,
        slack_key_store(),
        "",
        Some(&slack.base),
    )
    .await;
    let why = rig.failure().await;
    assert!(why.contains("failed to authenticate bot token"), "{why}");
    assert_eq!(rig.schema.active(), "", "nothing was published");

    let mut rig = Rig::start_slack(
        schema,
        claude,
        DESK_AND_SLACK,
        &card_gateway(),
        &roles,
        &slack.base,
    )
    .await;
    assert!(slack.connected().await, "Slack socket did not connect");
    slack_is_out(&slack, 3);
    rig.restart_same(&roles).await;
    rig.until("the terminal entrance did not open", 30, |rig| {
        let hello = ["chat", "--no-wait", "--request-id", "r1", "hello"];
        bot(&refs(&rig.env), &hello).status.success()
    })
    .await;
    assert_eq!(slack.connects(), 1, "Slack is still out");
    rig.until("Slack did not join", 30, |_| slack.connects() == 2)
        .await;
    rig.stop().await;
}
