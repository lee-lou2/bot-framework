//! A brief agent sees only its brief, end to end: the whole bot over PostgreSQL with a fake model and fake chats, where
//! an earlier turn, a tool receipt, a private memory, the surrounding messages and an attachment each carry a marker.
#![allow(dead_code)]

mod process_support;
mod skill_authoring_support;
#[path = "pictures_support/telegram.rs"]
mod telegram;

use bot_broker::testing::FakeSecrets;
use bot_cli::{
    cli::Role,
    serve::{self, Overrides},
    settings::Settings,
};
use bot_gateway::testing::slack::{FakeSlack, Scripted, dm_frame};
use process_support::{Schema, have_srt_and_python, my_uid, package};
use serde_json::{Value, json};
use skill_authoring_support::{FakeLlm, RecordedRequest, Turn};
use std::{fs, path::Path, sync::Arc, time::Duration};
use telegram::FakeTelegram;
use tokio_util::sync::CancellationToken;

/// A tool whose result becomes a receipt the conversation remembers.
const NOTES: &str = r#"#!/usr/bin/env python3
import json, sys

TOOLS = [{"name": "note", "description": "Write a note.",
          "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}},
                          "additionalProperties": False}}]

for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    method, params = message["method"], message.get("params") or {}
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "notes", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": TOOLS}
    else:
        text = "noted " + (params.get("arguments") or {}).get("text", "")
        result = {"content": [{"type": "text", "text": text}], "isError": False}
    print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)
"#;

const PROFILE: &str = r#"version: 2
id: personal
timezone: UTC
model: assistant
roles:
  owner: [run, capture.note, memory.search, memory.save, schedule.list]
members:
  - {identity: "slack:home/U1", roles: [owner]}
  - {identity: "telegram:77000001", roles: [owner]}
bindings:
  - {id: sl, adapter: slack, workspace: home, dm: true, agent: main}
  - {id: tg, adapter: telegram, bot: ops, dm: true, agent: kiosk}
secrets: []
policy:
  scopes: [run, capture.note, memory.search, memory.save, schedule.list]
  agents: {}
  approve: []
"#;

const TOOLS: &str = r#"version: 1
server: notes
tools:
  - id: note
    class: write
    scopes: [capture.note]
    secrets: {}
    egress: []
    input: {type: object, properties: {text: {type: string}}, additionalProperties: false}
"#;

/// Agent folders with their front matter; each body starts with a word that tells whose request is whose.
const AGENTS: [(&str, &str); 5] = [
    ("main", "MAIN-PROMPT"),
    ("looker", "LOOKER-PROMPT"),
    ("deep", "DEEP-PROMPT"),
    ("plain", "PLAIN-PROMPT"),
    ("kiosk", "KIOSK-PROMPT"),
];

/// What the conversation holds that a brief agent must never be given.
const CONVERSATION: [&str; 5] = [
    "HISTORY-MARKER",
    "RECEIPT-MARKER",
    "MEMORY-MARKER",
    "SURROUNDING-MARKER",
    "FFILEMARKER1",
];

fn front(agent: &str) -> &'static str {
    match agent {
        "looker" => "parent: main\ncontext: brief\n",
        "deep" => "parent: looker\n",
        "plain" => "parent: main\n",
        "kiosk" => "context: brief\n",
        _ => "",
    }
}

fn write_profile(dir: &Path) {
    let profile = dir.join("personal");
    let put = |path: &str, text: &str| {
        let path = profile.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    put("profile.yaml", PROFILE);
    put(
        "skills/capture/SKILL.md",
        "Use capture.note to write notes.\n",
    );
    put("skills/capture/tools.yaml", TOOLS);
    for (agent, prompt) in AGENTS {
        let text = format!(
            "---\ndescription: The {agent} agent\n{}---\n{prompt} instructions.\n",
            front(agent)
        );
        put(&format!("agents/{agent}/AGENT.md"), &text);
    }
    put(
        "agents/main/memory/zebra.md",
        "---\nowner: \"slack:home/U1\"\n---\nThe zebra enclosure code is MEMORY-MARKER.\n",
    );
    put(
        "agents/kiosk/memory/zebra.md",
        "---\nowner: \"telegram:77000001\"\n---\nThe zebra feeding hour is KIOSK-MEMORY.\n",
    );
}

struct Bot {
    llm: FakeLlm,
    tg: FakeTelegram,
    slack: FakeSlack,
    schema: Schema,
    stop: CancellationToken,
    serving: tokio::task::JoinHandle<Result<(), String>>,
    _dir: tempfile::TempDir,
}

impl Drop for Bot {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Bot {
    /// `None` without PostgreSQL, `srt`, or `python3`.
    async fn start() -> Option<Self> {
        let schema = Schema::create()?;
        if !have_srt_and_python() {
            return None;
        }
        let dir = tempfile::Builder::new()
            .prefix("brief")
            .tempdir_in("/tmp")
            .unwrap();
        let profiles = dir.path().join("profiles");
        write_profile(&profiles);
        let server = package(dir.path(), NOTES);
        let llm = FakeLlm::start().await;
        let tg = FakeTelegram::start().await;
        let slack = FakeSlack::start().await;
        let host = dir.path().join("host.json");
        fs::write(
            &host,
            json!({
                "version": 1,
                "servers": {"notes": {"root": server, "command": ["bin/server", "--stdio"]}},
                "models": {"personal": ["assistant"]},
                "providers": {"assistant": {"kind": "openai-api", "model": "fake-llm", "endpoint": llm.endpoint()}},
                "gateway": {
                    "cli": {"accounts": {"owner": {"uid": my_uid()}}},
                    "telegram": {"bots": {"ops": {"bot_id": 200_300_400, "bot_token": "telegram-bot-token", "dm": true}}},
                    "slack": {"workspaces": {"home": {"team_id": "T1", "bot_token": "bot-token",
                                                      "app_token": "app-token", "dm": true, "context_messages": 5}}}
                }
            })
            .to_string(),
        )
        .unwrap();
        let (url, socket) = (schema.url(), dir.path().join("run/g.sock"));
        let settings = Settings::read(&|name| match name {
            "BOT_PROFILES" => Some(profiles.display().to_string()),
            "BOT_HOST_CONFIG" => Some(host.display().to_string()),
            "BOT_DATABASE_URL" => Some(url.clone()),
            "BOT_SOCKET" => Some(socket.display().to_string()),
            _ => None,
        })
        .unwrap();
        let stop = CancellationToken::new();
        let secrets = FakeSecrets::new(&[
            ("personal", "telegram-bot-token", "200300400:SYNTHETIC"),
            ("personal", "bot-token", "xoxb-synthetic"),
            ("personal", "app-token", "xapp-synthetic"),
        ]);
        let overrides = Overrides {
            claude: None,
            secrets: Some(Arc::new(secrets)),
            secret_admin: None,
            stop: Some(stop.clone()),
            slack_base: Some(slack.base.clone()),
            telegram_base: Some(tg.base.clone()),
            upstream: None,
            store_config: Some(bot_store::Config {
                backoff_base: Duration::from_millis(300),
                backoff_cap: Duration::from_secs(2),
                ..bot_store::Config::default()
            }),
        };
        let serving = tokio::spawn(async move {
            let roles = [Role::Gateway, Role::Worker];
            serve::run_with(&settings, &roles, true, overrides).await
        });
        let mut bot = Self {
            llm,
            tg,
            slack,
            schema,
            stop,
            serving,
            _dir: dir,
        };
        bot.until("serve did not start polling Telegram", |b| {
            !b.tg.calls(&["getMe"]).is_empty()
        })
        .await;
        Some(bot)
    }

    async fn until(&mut self, what: &str, mut ready: impl FnMut(&Self) -> bool) {
        for _ in 0..1200 {
            if ready(self) {
                return;
            }
            assert!(!self.serving.is_finished(), "serve stopped early");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{what}\n{}", self.runs());
    }

    fn count(&self, sql: &str) -> u64 {
        self.schema.query(sql).parse().unwrap()
    }

    fn runs(&self) -> String {
        self.schema.query(
            "select string_agg(agent || ' ' || state || ' ' || coalesce(error, '-'), '; ') from {s}.bot_runs",
        )
    }

    /// Waits until `runs` runs exist and all of them and their replies are done.
    async fn settle(&mut self, runs: u64) {
        self.until("runs did not settle", |b| {
            b.count("select count(*) from {s}.bot_runs") >= runs
                && b.count("select count(*) from {s}.bot_runs where state not in ('succeeded', 'dead', 'cancelled')")
                    + b.count("select count(*) from {s}.bot_outbox where state in ('pending', 'sending')")
                    == 0
        })
        .await;
        assert_eq!(
            self.count("select count(*) from {s}.bot_runs where state <> 'succeeded'"),
            0,
            "{}",
            self.runs()
        );
    }
}

fn call(prefix: &str, args: Value) -> Turn {
    Turn::CallTool {
        prefix: prefix.into(),
        args,
    }
}

fn delegate(agent: &str, instruction: &str) -> Turn {
    call(
        "delegate",
        json!({"agent": agent, "instruction": instruction}),
    )
}

fn say(text: &str) -> Turn {
    Turn::Reply(text.into())
}

/// A Slack DM carrying a text file, which the request's attachments then name.
fn file_message(envelope: &str, ts: &str, text: &str) -> Value {
    json!({"type": "events_api", "envelope_id": envelope, "payload": {
        "team_id": "T1", "event_id": format!("Ev-{envelope}"),
        "event": {"type": "message", "subtype": "file_share", "channel_type": "im", "user": "U1", "text": text,
                  "ts": ts, "channel": "D1",
                  "files": [{"id": "FFILEMARKER1", "name": "plan.txt", "mimetype": "text/plain",
                             "filetype": "text", "size": 10}]}}})
}

/// Everything one model request held.
fn everything(request: &RecordedRequest) -> String {
    format!(
        "{}\n{}",
        request.system,
        serde_json::to_string(&request.messages).unwrap()
    )
}

fn markers(request: &RecordedRequest) -> Vec<&'static str> {
    let text = everything(request);
    CONVERSATION
        .into_iter()
        .filter(|marker| text.contains(marker))
        .collect()
}

/// The requests of the agent whose instructions start with `prompt`.
fn of<'a>(seen: &'a [RecordedRequest], prompt: &str) -> Vec<&'a RecordedRequest> {
    seen.iter()
        .filter(|r| r.system.starts_with(prompt))
        .collect()
}

fn offered(request: &RecordedRequest, prefix: &str) -> bool {
    request
        .tool_names
        .iter()
        .any(|name| name.starts_with(prefix))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_brief_child_and_its_own_child_get_nothing_of_the_conversation() {
    let Some(mut bot) = Bot::start().await else {
        return;
    };
    // An earlier exchange with a tool receipt.
    bot.llm.push([
        call("capture_note", json!({"text": "RECEIPT-MARKER"})),
        say("Noted."),
    ]);
    bot.slack
        .push(dm_frame(
            "e1",
            "T1",
            "D1",
            "U1",
            "1700000000.000100",
            "remember HISTORY-MARKER about the zebra",
        ))
        .await;
    bot.settle(1).await;
    bot.llm.take_seen();

    // The request a brief child is asked to work on, with a surrounding message and a file.
    bot.slack.script(
        "conversations.history",
        Scripted::Json(json!({"ok": true, "messages": [
            {"type": "message", "user": "U2", "ts": "1700000000.000150", "text": "SURROUNDING-MARKER"}
        ]})),
    );
    bot.llm.push([
        delegate("main/looker", "BRIEF-TASK zebra"),
        Turn::Down,
        delegate("main/looker/deep", "DEEP-TASK zebra"),
        say("Deep done."),
        say("Looker done."),
        delegate("main/plain", "PLAIN-TASK zebra"),
        say("Plain done."),
        say("All done."),
    ]);
    bot.slack
        .push(file_message(
            "e2",
            "1700000000.000200",
            "look around about the zebra",
        ))
        .await;
    bot.settle(5).await;
    let seen = bot.llm.take_seen();

    let main = of(&seen, "MAIN-PROMPT");
    assert_eq!(markers(main[0]), CONVERSATION, "the parent has it all");

    // The brief child: its first attempt, the retry, and the resume after its own child.
    let looker = of(&seen, "LOOKER-PROMPT");
    assert_eq!(looker.len(), 3);
    for request in looker.iter().chain(of(&seen, "DEEP-PROMPT").iter()) {
        assert_eq!(markers(request), [""; 0], "{}", everything(request));
        for stored in ["memory_", "schedule_", "request_stop"] {
            assert!(
                !offered(request, stored),
                "{stored}: {:?}",
                request.tool_names
            );
        }
        assert!(offered(request, "capture_note"), "its own tool stays");
    }
    assert!(everything(looker[0]).contains("BRIEF-TASK zebra"));
    assert_eq!(of(&seen, "DEEP-PROMPT").len(), 1);
    assert!(everything(of(&seen, "DEEP-PROMPT")[0]).contains("DEEP-TASK zebra"));

    // An ordinary child still gets what it got before; surroundings never reached children.
    let plain = of(&seen, "PLAIN-PROMPT");
    assert_eq!(
        markers(plain[0]),
        [
            "HISTORY-MARKER",
            "RECEIPT-MARKER",
            "MEMORY-MARKER",
            "FFILEMARKER1"
        ]
    );
    assert!(offered(plain[0], "memory_search") && offered(plain[0], "request_stop"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_brief_root_agent_answers_each_message_alone_and_reads_no_memory() {
    let Some(mut bot) = Bot::start().await else {
        return;
    };
    bot.llm.push([say("Heard."), say("Again.")]);
    bot.tg.say(1, "zebra KIOSK-HISTORY");
    bot.settle(1).await;
    bot.tg.say(2, "zebra once more");
    bot.settle(2).await;
    let seen = bot.llm.take_seen();
    let kiosk = of(&seen, "KIOSK-PROMPT");
    assert_eq!(kiosk.len(), 2);
    let second = everything(kiosk[1]);
    assert!(second.contains("zebra once more"));
    assert!(
        !second.contains("KIOSK-HISTORY") && !second.contains("KIOSK-MEMORY"),
        "{second}"
    );
    assert!(!everything(kiosk[0]).contains("KIOSK-MEMORY"));
    assert!(!offered(kiosk[0], "memory_") && !offered(kiosk[0], "request_stop"));
    assert_eq!(
        bot.count("select count(*) from {s}.bot_runs where private_memory_read"),
        0,
        "nothing private was read for it"
    );
}
