//! A real `bot serve` (gateway, worker, scheduler) over PostgreSQL with a fake Telegram Bot API and a fake model.
#![allow(dead_code)]

use crate::{
    process_support::{Schema, bot, my_uid, text},
    skill_authoring_support::{FakeLlm, RecordedRequest, Turn},
};
use bot_broker::testing::FakeSecrets;
use bot_cli::{
    cli::Role,
    serve::{self, Overrides},
    settings::Settings,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

pub const OWNER: u64 = 111_000_001;
pub const KIM: u64 = 222_000_002;
const BOT_ID: u64 = 200_300_400;
const TOKEN: &str = "200300400:SYNTHETIC_ACCESS_TOKEN";
const WAIT: Duration = Duration::from_secs(30);

const PROFILE: &str = r#"version: 1
id: personal
timezone: UTC
model: assistant
roles:
  owner: [run, math.eval, schedule.create, schedule.list, schedule.cancel, access.list, access.grant, access.revoke]
  member: [run, schedule.create, schedule.list, schedule.cancel]
members:
  - {identity: "telegram:111000001", roles: [owner]}
super_admins: ["telegram:111000001"]
features:
  calculator: {title: Calculator, read: [math.eval]}
  reminders: {title: Reminders, read: [schedule.list], write: [schedule.create, schedule.cancel]}
bindings:
  - {id: tg, adapter: telegram, bot: ops, dm: true, agent: main}
policy:
  scopes: [run, math.eval, schedule.create, schedule.list, schedule.cancel, access.list, access.grant, access.revoke]
  approve: [schedule.create]
"#;

#[derive(Default)]
struct TelegramState {
    updates: Mutex<VecDeque<Value>>,
    calls: Mutex<Vec<(String, Value)>>,
    next_message: AtomicU64,
}

async fn answer(state: &TelegramState, method: &str, body: Value) -> Value {
    state
        .calls
        .lock()
        .unwrap()
        .push((method.to_owned(), body.clone()));
    match method {
        "getMe" => {
            json!({"ok": true, "result": {"id": BOT_ID, "is_bot": true, "username": "ops_bot"}})
        }
        "getUpdates" => {
            let next = state.updates.lock().unwrap().pop_front();
            match next {
                Some(update) => json!({"ok": true, "result": [update]}),
                None => {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    json!({"ok": true, "result": []})
                }
            }
        }
        "sendMessage" => {
            let id = state.next_message.fetch_add(1, Ordering::SeqCst) + 500;
            json!({"ok": true, "result": {"message_id": id, "chat": {"id": body["chat_id"], "type": "private"}}})
        }
        _ => json!({"ok": true, "result": true}),
    }
}

async fn serve_telegram(listener: TcpListener, state: Arc<TelegramState>) {
    while let Ok((mut stream, _)) = listener.accept().await {
        let state = state.clone();
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let head_end = loop {
                if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at;
                }
                match stream.read(&mut tmp).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                }
            };
            let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let mut body = buf[head_end + 4..].to_vec();
            while body.len() < length {
                match stream.read(&mut tmp).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => body.extend_from_slice(&tmp[..n]),
                }
            }
            let method = head
                .split_whitespace()
                .nth(1)
                .and_then(|path| path.rsplit('/').next())
                .unwrap_or_default()
                .to_owned();
            let parsed = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let reply = answer(&state, &method, parsed).await.to_string();
            let out = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = stream.write_all(out.as_bytes()).await;
        });
    }
}

pub struct Card {
    pub approve: String,
    pub message_id: u64,
    pub text: String,
}

pub struct Rig {
    pub schema: Schema,
    pub llm: FakeLlm,
    telegram: Arc<TelegramState>,
    env: Vec<(String, String)>,
    stop: CancellationToken,
    serve: Option<JoinHandle<Result<(), String>>>,
    seen: Mutex<Vec<RecordedRequest>>,
    update: AtomicU64,
    message: AtomicU64,
    _dir: tempfile::TempDir,
    _telegram: JoinHandle<()>,
}

async fn until<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(found) = ready() {
            return found;
        }
        assert!(start.elapsed() < WAIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

fn files(dir: &std::path::Path) -> PathBuf {
    let profiles = dir.join("profiles");
    let profile = profiles.join("personal");
    std::fs::create_dir_all(profile.join("agents/main/agents/helper")).unwrap();
    std::fs::write(profile.join("profile.yaml"), PROFILE).unwrap();
    std::fs::write(
        profile.join("agents/main/AGENT.md"),
        "---\ndescription: \"Main assistant\"\n---\nHelp the person.\n",
    )
    .unwrap();
    std::fs::write(
        profile.join("agents/main/agents/helper/AGENT.md"),
        "---\ndescription: \"Helper for calculations\"\n---\nCalculate.\n",
    )
    .unwrap();
    profiles
}

impl Rig {
    /// `None` without a test database.
    pub async fn start() -> Option<Self> {
        let schema = Schema::create()?;
        let dir = tempfile::Builder::new()
            .prefix("access-e2e-")
            .tempdir_in("/tmp")
            .unwrap();
        let profiles = files(dir.path());
        let llm = FakeLlm::start().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let telegram = Arc::new(TelegramState::default());
        let server = tokio::spawn(serve_telegram(listener, telegram.clone()));
        let host = dir.path().join("host.json");
        std::fs::write(
            &host,
            json!({
                "version": 1,
                "models": {"personal": ["assistant"]},
                "super_admins": {"personal": [format!("telegram:{OWNER}")]},
                "providers": {"assistant": {"kind": "openai-api", "model": "fake-llm", "endpoint": llm.endpoint()}},
                "gateway": {
                    "cli": {"accounts": {"owner": {"uid": my_uid()}}},
                    "telegram": {"bots": {"ops": {"bot_id": BOT_ID, "bot_token": "telegram-bot-token", "dm": true}}}
                }
            })
            .to_string(),
        )
        .unwrap();
        let env: Vec<(String, String)> = [
            ("BOT_PROFILES", profiles.to_str().unwrap().to_owned()),
            ("BOT_HOST_CONFIG", host.to_str().unwrap().to_owned()),
            ("BOT_DATABASE_URL", schema.url()),
            (
                "BOT_SOCKET",
                dir.path()
                    .join("run/gateway.sock")
                    .to_str()
                    .unwrap()
                    .to_owned(),
            ),
        ]
        .map(|(k, v)| (k.to_owned(), v))
        .into();
        let lookup = env.clone();
        let settings = Settings::read(&|name| {
            lookup
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        })
        .unwrap();
        let stop = CancellationToken::new();
        let overrides = Overrides {
            claude: None,
            secrets: Some(Arc::new(FakeSecrets::new(&[(
                "personal",
                "telegram-bot-token",
                TOKEN,
            )]))),
            secret_admin: None,
            stop: Some(stop.clone()),
            slack_base: None,
            telegram_base: Some(base),
            upstream: None,
            store_config: None,
        };
        let serve = tokio::spawn(async move {
            serve::run_with(
                &settings,
                &[Role::Gateway, Role::Worker, Role::Scheduler],
                true,
                overrides,
            )
            .await
        });
        let rig = Self {
            schema,
            llm,
            telegram,
            env,
            stop,
            serve: Some(serve),
            seen: Mutex::new(Vec::new()),
            update: AtomicU64::new(1),
            message: AtomicU64::new(1),
            _dir: dir,
            _telegram: server,
        };
        until("the gateway to poll", || {
            (!rig.calls("getUpdates").is_empty()).then_some(())
        })
        .await;
        Some(rig)
    }

    pub async fn shutdown(mut self) {
        self.stop.cancel();
        if let Some(serve) = self.serve.take() {
            let done = tokio::time::timeout(Duration::from_secs(30), serve)
                .await
                .expect("serve stops");
            assert_eq!(done.unwrap(), Ok(()));
        }
    }

    fn push(&self, mut update: Value) {
        update["update_id"] = json!(self.update.fetch_add(1, Ordering::SeqCst));
        self.telegram.updates.lock().unwrap().push_back(update);
    }

    /// A private message from `user`, as Telegram delivers it.
    pub fn dm(&self, user: u64, name: &str, words: &str) {
        let id = self.message.fetch_add(1, Ordering::SeqCst);
        self.push(json!({"message": {
            "message_id": id,
            "date": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
            "from": {"id": user, "is_bot": false, "first_name": name},
            "chat": {"id": user, "type": "private"},
            "text": words,
        }}));
    }

    /// `user` presses a button of the card shown in their own chat.
    pub fn press(&self, user: u64, card: &Card) {
        self.push(json!({"callback_query": {
            "id": format!("cb-{}", self.message.fetch_add(1, Ordering::SeqCst)),
            "from": {"id": user, "is_bot": false, "first_name": "Presser"},
            "data": card.approve,
            "message": {"message_id": card.message_id, "chat": {"id": user, "type": "private"}},
        }}));
    }

    fn calls(&self, method: &str) -> Vec<Value> {
        self.telegram
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, body)| body.clone())
            .collect()
    }

    pub fn messages_to(&self, chat: u64) -> Vec<String> {
        self.calls("sendMessage")
            .into_iter()
            .filter(|body| body["chat_id"].as_u64() == Some(chat))
            .filter_map(|body| body["text"].as_str().map(str::to_owned))
            .collect()
    }

    pub async fn told(&self, chat: u64, words: &str) {
        until(&format!("`{words}` for {chat}"), || {
            self.messages_to(chat)
                .iter()
                .any(|m| m.contains(words))
                .then_some(())
        })
        .await;
    }

    /// The next approval card sent to `chat` after `skip` earlier ones.
    pub async fn card(&self, chat: u64, skip: usize) -> Card {
        until("an approval card", || {
            self.calls("sendMessage")
                .into_iter()
                .enumerate()
                .filter(|(_, body)| {
                    body["chat_id"].as_u64() == Some(chat)
                        && body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                            .is_string()
                })
                .nth(skip)
                .map(|(at, body)| Card {
                    approve: body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                    // `sendMessage` answers number from 500 in order.
                    message_id: 500 + at as u64,
                    text: body["text"].as_str().unwrap_or_default().to_owned(),
                })
        })
        .await
    }

    pub fn toasts(&self) -> Vec<String> {
        self.calls("answerCallbackQuery")
            .into_iter()
            .filter_map(|body| body["text"].as_str().map(str::to_owned))
            .collect()
    }

    /// Scripts the model's next turns.
    pub fn script(&self, turns: impl IntoIterator<Item = Turn>) {
        self.llm.push(turns);
    }

    /// The `n`th request the model got, waiting for it.
    pub async fn request(&self, n: usize) -> RecordedRequest {
        until(&format!("model request {n}"), || {
            let mut seen = self.seen.lock().unwrap();
            seen.extend(self.llm.take_seen());
            seen.get(n).map(|r| RecordedRequest {
                system: r.system.clone(),
                tool_names: r.tool_names.clone(),
                messages: r.messages.clone(),
            })
        })
        .await
    }

    pub fn requests_so_far(&self) -> usize {
        let mut seen = self.seen.lock().unwrap();
        seen.extend(self.llm.take_seen());
        seen.len()
    }

    /// `bot access ...` from another process.
    pub fn cli(&self, args: &[&str]) -> String {
        let env: Vec<(&str, &str)> = self
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let mut all = vec!["access"];
        all.extend_from_slice(args);
        let out = bot(&env, &all);
        assert!(out.status.success(), "{args:?}: {}", text(&out));
        text(&out)
    }

    pub fn sql(&self, query: &str) -> String {
        let out = std::process::Command::new("psql")
            .args([&self.schema.url(), "-qAtc", query])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{query}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    pub async fn row(&self, query: &str, want: &str) {
        until(&format!("`{want}` from {query}"), || {
            (self.sql(query) == want).then_some(())
        })
        .await;
    }

    /// Waits for other processes' access changes to reach the gateway (it looks every two seconds).
    pub async fn settle(&self) {
        tokio::time::sleep(Duration::from_millis(2600)).await;
    }
}

/// A tool call whose alias starts with `prefix`.
pub fn call(prefix: &str, args: Value) -> Turn {
    Turn::CallTool {
        prefix: prefix.into(),
        args,
    }
}

pub fn say(words: &str) -> Turn {
    Turn::Reply(words.into())
}

/// An instant a month ahead: schedules further than five years out are refused.
pub fn next_month() -> String {
    (chrono::Utc::now() + chrono::Duration::days(30))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// The line about the requester's access, as the model reads it.
pub fn access_line(request: &RecordedRequest) -> String {
    request
        .system
        .lines()
        .find(|line| line.starts_with("- access: "))
        .unwrap_or_default()
        .to_owned()
}

pub fn has_tool(request: &RecordedRequest, prefix: &str) -> bool {
    request.tool_names.iter().any(|n| n.starts_with(prefix))
}
