//! The whole bot (`serve` gateway and worker) over PostgreSQL with a real stdio tool in `srt`, a fake model, and fake
//! Telegram and Slack.
#![allow(dead_code)]

mod telegram;

use crate::{
    process_support::{Schema, have_srt_and_python, my_uid, package},
    skill_authoring_support::{FakeLlm, RecordedRequest, tool_outputs},
};
use bot_broker::testing::FakeSecrets;
use bot_cli::{
    cli::Role,
    serve::{self, Overrides},
    settings::Settings,
};
use bot_gateway::testing::slack::FakeSlack;
use serde_json::json;
use std::{fs, path::Path, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

pub use telegram::{Call, FakeTelegram};

/// The tool server: `take` hands over pictures, `later` asks for a follow-up wake.
const CAMERA: &str = r#"#!/usr/bin/env python3
import base64, datetime, json, sys

TOOLS = [
    {"name": "take", "description": "Take pictures of a synthetic page.",
     "inputSchema": {"type": "object", "properties": {"shots": {"type": "integer"}, "tag": {"type": "string"}},
                     "additionalProperties": False}},
    {"name": "later", "description": "Look again shortly.",
     "inputSchema": {"type": "object", "properties": {"seconds": {"type": "integer"}},
                     "additionalProperties": False}},
]


def picture(tag, n):
    data = b"\x89PNG\r\n\x1a\n" + ("shot-%s-%d" % (tag, n)).encode()
    return {"type": "image", "mimeType": "image/png", "data": base64.b64encode(data).decode(),
            "annotations": {"audience": ["user"]}}


def answer(method, params):
    if method == "initialize":
        return {"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "camera", "version": "1"}}
    if method == "tools/list":
        return {"tools": TOOLS}
    args = params.get("arguments") or {}
    if params["name"] == "take":
        tag, shots = args.get("tag", "t"), args.get("shots", 1)
        content = [{"type": "text", "text": "captured %d" % shots}]
        return {"content": content + [picture(tag, n) for n in range(1, shots + 1)], "isError": False}
    at = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(seconds=args.get("seconds", 2))
    return {"content": [{"type": "text", "text": "will look again"}], "isError": False,
            "_meta": {"bot/wake": {"at": at.strftime("%Y-%m-%dT%H:%M:%SZ"), "instruction": "look again"}}}


for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    result = answer(message["method"], message.get("params") or {})
    print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)
"#;

const PROFILE: &str = r#"version: 2
id: personal
timezone: UTC
model: assistant
roles:
  owner: [run, capture.take, schedule.create]
members:
  - {identity: "telegram:77000001", roles: [owner]}
  - {identity: "slack:home/U1", roles: [owner]}
bindings:
  - {id: tg, adapter: telegram, bot: ops, dm: true, agent: main}
  - {id: sl, adapter: slack, workspace: home, dm: true, agent: main}
secrets: []
policy:
  scopes: [run, capture.take, schedule.create]
  agents:
    main/looker: [run, capture.take]
  approve: []
"#;

const TOOLS: &str = r#"version: 1
server: camera
tools:
  - id: take
    class: read
    scopes: [capture.take]
    secrets: {}
    egress: []
    input: {type: object, properties: {shots: {type: integer}, tag: {type: string}}, additionalProperties: false}
  - id: later
    class: write
    effects: true
    scopes: [capture.take, schedule.create]
    secrets: {}
    egress: []
    input: {type: object, properties: {seconds: {type: integer}}, additionalProperties: false}
"#;

fn write_profile(dir: &Path, extra: &[(&str, &str)]) {
    let profile = dir.join("personal");
    for sub in ["agents/main", "agents/looker", "skills/capture"] {
        fs::create_dir_all(profile.join(sub)).unwrap();
    }
    let put = |path: &str, text: &str| fs::write(profile.join(path), text).unwrap();
    put("profile.yaml", PROFILE);
    put(
        "agents/main/AGENT.md",
        "---\ndescription: Coordinator\n---\nHelp with pictures.\n",
    );
    put(
        "agents/looker/AGENT.md",
        "---\ndescription: Takes pictures\nparent: main\n---\nTake pictures.\n",
    );
    put(
        "skills/capture/SKILL.md",
        "Use capture.take to take pictures.\n",
    );
    put("skills/capture/tools.yaml", TOOLS);
    for (path, text) in extra {
        put(path, text);
    }
}

pub struct PictureBot {
    pub llm: FakeLlm,
    pub tg: FakeTelegram,
    pub slack: FakeSlack,
    pub schema: Schema,
    stop: CancellationToken,
    serving: Option<tokio::task::JoinHandle<Result<(), String>>>,
    next: std::cell::Cell<u64>,
    _dir: tempfile::TempDir,
}

impl Drop for PictureBot {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl PictureBot {
    /// `None` without PostgreSQL, `srt`, or `python3`.
    pub async fn start() -> Option<Self> {
        Self::start_with(&[]).await
    }

    /// Like `start`, with more files in the profile, each a path and its text.
    pub async fn start_with(extra: &[(&str, &str)]) -> Option<Self> {
        let schema = Schema::create()?;
        if !have_srt_and_python() {
            return None;
        }
        let dir = tempfile::Builder::new()
            .prefix("pic")
            .tempdir_in("/tmp")
            .unwrap();
        let profiles = dir.path().join("profiles");
        write_profile(&profiles, extra);
        let server = package(dir.path(), CAMERA);
        let llm = FakeLlm::start().await;
        let tg = FakeTelegram::start().await;
        let slack = FakeSlack::start().await;
        let host = dir.path().join("host.json");
        fs::write(
            &host,
            json!({
                "version": 1,
                "servers": {"camera": {"root": server, "command": ["bin/server", "--stdio"]}},
                "models": {"personal": ["assistant"]},
                "providers": {"assistant": {"kind": "openai-api", "model": "fake-llm", "endpoint": llm.endpoint()}},
                "gateway": {
                    "cli": {"accounts": {"owner": {"uid": my_uid()}}},
                    "stop_words": ["halt now"],
                    "telegram": {"bots": {"ops": {"bot_id": 200_300_400, "bot_token": "telegram-bot-token", "dm": true}}},
                    "slack": {"workspaces": {"home": {"team_id": "T1", "bot_token": "bot-token",
                                                      "app_token": "app-token", "dm": true}}}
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
                // Retried deliveries come back quickly enough to watch, but a run that hits a busy machine
                // (sandbox start-up) still spreads its attempts over a while.
                backoff_base: Duration::from_millis(500),
                backoff_cap: Duration::from_secs(5),
                // Many bots run side by side against one server.
                max_connections: 6,
                ..bot_store::Config::default()
            }),
        };
        let serving = tokio::spawn(async move {
            let roles = [Role::Gateway, Role::Scheduler, Role::Worker];
            serve::run_with(&settings, &roles, true, overrides).await
        });
        let mut rig = Self {
            llm,
            tg,
            slack,
            schema,
            stop,
            serving: Some(serving),
            next: std::cell::Cell::new(1),
            _dir: dir,
        };
        rig.until("serve did not start polling Telegram", |r| {
            !r.tg.calls(&["getMe"]).is_empty()
        })
        .await;
        rig.check_running().await;
        Some(rig)
    }

    async fn check_running(&mut self) {
        if self.serving.as_ref().is_some_and(|s| s.is_finished()) {
            let ended = self.serving.take().unwrap().await;
            panic!("serve stopped early: {ended:?}");
        }
    }

    /// Sends `text` to the bot in Telegram.
    pub fn say(&self, text: &str) {
        self.next.set(self.next.get() + 1);
        self.tg.say(self.next.get(), text);
    }

    pub async fn until(&mut self, what: &str, mut ready: impl FnMut(&Self) -> bool) {
        // Generous: several bots share this machine with other builds.
        for _ in 0..1200 {
            if ready(self) {
                return;
            }
            self.check_running().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{what}\n{}", self.dump());
    }

    /// What the store and Telegram saw, for a failure that needs explaining.
    fn dump(&self) -> String {
        let one = |sql: &str| self.schema.query(sql);
        format!(
            "runs: {}\nschedules: {}\ncalls: {}\noutbox: {}\naudit: {}\ntelegram: {:?}",
            one(
                "select string_agg(agent || ' ' || conv_kind || ' ' || state || ' ' || coalesce(error, '-') || ' attempts=' || attempts, '; ' order by created_ms) from {s}.bot_runs"
            ),
            one(
                "select string_agg(state || ' next=' || coalesce(next_ms::text, '-') || ' now=' || {s}.bot_now_ms() || ' ' || coalesce(close_reason, '-'), '; ') from {s}.bot_user_schedules"
            ),
            one(
                "select string_agg(tool || ' ' || state || ' ' || coalesce(reason, '-'), '; ') from {s}.bot_calls"
            ),
            one(
                "select string_agg(state || ' ' || coalesce(reason, '-'), '; ') from {s}.bot_outbox"
            ),
            one(
                "select string_agg(action || ':' || verdict, '; ' order by seq) from {s}.bot_audit where action like 'run.%' or action like 'call%' or action like 'schedule%'"
            ),
            self.tg
                .posts()
                .iter()
                .map(|c| (c.method.clone(), c.text(), c.shot()))
                .collect::<Vec<_>>(),
        )
    }

    pub fn count(&self, sql: &str) -> u64 {
        self.schema.query(sql).parse().unwrap()
    }

    /// Runs that are not over, and replies not yet sent.
    pub fn busy(&self) -> u64 {
        self.count("select count(*) from {s}.bot_runs where state not in ('succeeded', 'dead', 'cancelled')")
            + self.count("select count(*) from {s}.bot_outbox where state in ('pending', 'sending')")
    }

    /// Waits until everything accepted so far is answered and delivered, then a moment more for stragglers.
    pub async fn settle(&mut self, runs: u64) {
        self.until("runs did not settle", |r| {
            r.count("select count(*) from {s}.bot_runs") >= runs && r.busy() == 0
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let dead = self.count("select count(*) from {s}.bot_runs where state = 'dead'");
        assert_eq!(dead, 0, "a run died\n{}", self.dump());
    }

    pub fn held_pictures(&self) -> u64 {
        self.count("select count(*) from {s}.bot_pictures")
    }

    /// Everything the model read back from tools, over all requests so far.
    pub fn tool_results(seen: &[RecordedRequest]) -> String {
        seen.iter().map(tool_outputs).collect::<Vec<_>>().join("\n")
    }
}
