//! Shared Telegram test harness: fake Bot API server with injectable failures, group/DM profile, and a fast-polling gateway rig.
use super::ux::{FakeAdmin, UxStore};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bot_core::profile::{Adapter, Snapshot};
use bot_gateway::{
    host::HostConfig,
    ingress::Ingress,
    telegram::{Installation, TelegramGateway, api::TelegramApi},
    testing::{
        MemoryPrivate, MemorySecrets, TestCatalog,
        ports::{MemoryBroker, MemoryLedger},
        profile,
    },
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

pub const BOT_ID: u64 = 200_300_400;
pub const BOT_TOKEN: &str = "200300400:SYNTHETIC_GROUP_TOKEN_SECRET";
pub const USER_ID: u64 = 77_000_001;
/// A member without the owner role.
pub const COLLEAGUE_ID: u64 = 77_000_002;
pub const GROUP_ID: i64 = -100_555_666;

#[derive(Clone, Debug)]
pub struct RecordedCall {
    pub method: String,
    pub body_text: String,
    pub body_json: Option<Value>,
}

struct FakeState {
    calls: Mutex<Vec<RecordedCall>>,
    updates: Mutex<VecDeque<Value>>,
    failures: Mutex<VecDeque<(String, Failure)>>,
    files: Mutex<HashMap<String, Vec<u8>>>,
    next_msg_id: Mutex<u64>,
}

enum Failure {
    Answer(StatusCode, Value),
    /// A body that is not JSON, as a proxy answers.
    Text(StatusCode, &'static str),
    /// The connection closes before the answer is complete.
    Drop,
    Stall(Duration),
}

pub struct FakeTelegram {
    pub base: String,
    state: Arc<FakeState>,
}

impl FakeTelegram {
    pub async fn start() -> Self {
        let state = Arc::new(FakeState {
            calls: Mutex::new(Vec::new()),
            updates: Mutex::new(VecDeque::new()),
            failures: Mutex::new(VecDeque::new()),
            files: Mutex::default(),
            next_msg_id: Mutex::new(100),
        });
        let app = Router::new()
            .route("/{bot}/{method}", post(handle))
            .route("/file/{bot}/files/{id}", get(download))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base: format!("http://{addr}/"),
            state,
        }
    }

    pub fn serve_file(&self, file_id: &str, bytes: Vec<u8>) {
        self.state
            .files
            .lock()
            .unwrap()
            .insert(file_id.to_owned(), bytes);
    }

    pub fn push_updates(&self, body: Value) {
        self.state.updates.lock().unwrap().push_back(body);
    }

    /// Answers the next call to `method` with this status and body instead of succeeding.
    pub fn fail_next(&self, method: &str, status: StatusCode, body: Value) {
        self.queue(method, Failure::Answer(status, body));
    }

    /// Like `fail_next`, with a body that is not JSON.
    pub fn garble_next(&self, method: &str, status: StatusCode, body: &'static str) {
        self.queue(method, Failure::Text(status, body));
    }

    pub fn drop_next(&self, method: &str) {
        self.queue(method, Failure::Drop);
    }

    pub fn stall_next(&self, method: &str, delay: Duration) {
        self.queue(method, Failure::Stall(delay));
    }

    fn queue(&self, method: &str, failure: Failure) {
        self.state
            .failures
            .lock()
            .unwrap()
            .push_back((method.to_owned(), failure));
    }

    pub fn calls(&self, method: &str) -> Vec<RecordedCall> {
        self.state
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.method == method)
            .cloned()
            .collect()
    }

    pub fn bodies(&self, method: &str) -> Vec<Value> {
        self.calls(method)
            .into_iter()
            .filter_map(|c| c.body_json)
            .collect()
    }

    pub async fn until(&self, pred: impl Fn(&FakeTelegram) -> bool) -> bool {
        for _ in 0..80 {
            if pred(self) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        pred(self)
    }
}

fn multipart_field<'a>(body: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("name=\"{name}\"\r\n\r\n");
    let start = body.find(&needle)? + needle.len();
    let end = body[start..].find("\r\n")?;
    Some(&body[start..start + end])
}

async fn download(
    State(state): State<Arc<FakeState>>,
    Path((_bot, id)): Path<(String, String)>,
) -> Result<Vec<u8>, StatusCode> {
    let files = state.files.lock().unwrap();
    files.get(&id).cloned().ok_or(StatusCode::NOT_FOUND)
}

async fn handle(
    State(state): State<Arc<FakeState>>,
    Path((_bot, method)): Path<(String, String)>,
    bytes: axum::body::Bytes,
) -> Response {
    let body_text = String::from_utf8_lossy(&bytes).into_owned();
    let body_json = serde_json::from_slice::<Value>(&bytes).ok();
    state.calls.lock().unwrap().push(RecordedCall {
        method: method.clone(),
        body_text: body_text.clone(),
        body_json: body_json.clone(),
    });
    let injected = {
        let mut failures = state.failures.lock().unwrap();
        let at = failures.iter().position(|(name, _)| *name == method);
        at.and_then(|at| failures.remove(at))
    };
    match injected {
        Some((_, Failure::Answer(status, body))) => return (status, Json(body)).into_response(),
        Some((_, Failure::Text(status, body))) => return (status, body).into_response(),
        Some((_, Failure::Drop)) => {
            let broken = futures_util::stream::once(async {
                Err::<axum::body::Bytes, _>(std::io::Error::other("connection dropped"))
            });
            return axum::body::Body::from_stream(broken).into_response();
        }
        Some((_, Failure::Stall(delay))) => tokio::time::sleep(delay).await,
        None => {}
    }
    reply_to(&state, &method, &body_text, body_json.as_ref()).into_response()
}

fn reply_to(
    state: &FakeState,
    method: &str,
    body_text: &str,
    body_json: Option<&Value>,
) -> (StatusCode, Json<Value>) {
    match method {
        "getMe" => (
            StatusCode::OK,
            Json(
                json!({"ok": true, "result": {"id": BOT_ID, "is_bot": true, "username": "ops_bot"}}),
            ),
        ),
        "getFile" => {
            let id = body_json.and_then(|v| v["file_id"].as_str());
            let path = format!("files/{}", id.unwrap_or_default());
            (
                StatusCode::OK,
                Json(json!({"ok": true, "result": {"file_path": path}})),
            )
        }
        "getUpdates" => {
            let next = state.updates.lock().unwrap().pop_front();
            (
                StatusCode::OK,
                Json(next.unwrap_or_else(|| json!({"ok": true, "result": []}))),
            )
        }
        "sendMessage" | "sendDocument" | "sendPhoto" => {
            let mut next = state.next_msg_id.lock().unwrap();
            *next += 1;
            let chat_id = body_json
                .and_then(|v| v["chat_id"].as_i64())
                .or_else(|| {
                    multipart_field(body_text, "chat_id").and_then(|s| s.parse::<i64>().ok())
                })
                .unwrap_or(USER_ID as i64);
            let chat_type = if chat_id < 0 { "supergroup" } else { "private" };
            (
                StatusCode::OK,
                Json(
                    json!({"ok": true, "result": {"message_id": *next, "chat": {"id": chat_id, "type": chat_type}}}),
                ),
            )
        }
        "setMessageReaction" | "sendChatAction" | "answerCallbackQuery" | "editMessageText" => {
            (StatusCode::OK, Json(json!({"ok": true, "result": true})))
        }
        _ => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error_code": 404, "description": "unknown"})),
        ),
    }
}

/// Host section with the `ops` bot open to DMs and groups, plus extra per-bot keys.
pub fn host_with_groups(extra: Value) -> Arc<HostConfig> {
    host_with_limits(extra, json!({}))
}

fn host_with_limits(extra: Value, limits: Value) -> Arc<HostConfig> {
    let mut bot =
        json!({"bot_id": BOT_ID, "bot_token": "telegram-bot-token", "dm": true, "groups": true});
    if let (Some(bot), Some(extra)) = (bot.as_object_mut(), extra.as_object()) {
        bot.extend(extra.clone());
    }
    Arc::new(
        HostConfig::from_value(json!({
            "telegram": {"bots": {"ops": bot}},
            "limits": limits,
            "stop_words": ["halt now"],
            "admin_url": "http://127.0.0.1:8787/ui"
        }))
        .unwrap(),
    )
}

pub fn group_and_dm_profile(include_dm: bool) -> Arc<Snapshot> {
    let mut b = profile("personal")
        .role("owner", &["run"])
        .policy_scopes(&["run"])
        .agent_scopes("main", &["run"])
        .role("member", &["run"])
        .member(&format!("telegram:{USER_ID}"), &["owner"])
        .member(&format!("telegram:{COLLEAGUE_ID}"), &["member"])
        .binding(
            "tg-groups",
            Adapter::TelegramGroups { bot: "ops".into() },
            "main",
        );
    if include_dm {
        b = b.binding("tg-dm", Adapter::TelegramDm { bot: "ops".into() }, "main");
    }
    b.build()
}

/// Gateway over `UxStore` with millisecond UX timing, driven by explicit update batches.
pub struct TelegramRig {
    pub tg: FakeTelegram,
    pub store: Arc<UxStore>,
    pub admin: Arc<FakeAdmin>,
    pub gateway: Arc<TelegramGateway>,
    pub install: Installation,
    pub stop: CancellationToken,
    offset: Option<i64>,
}

impl TelegramRig {
    pub async fn start(extra: Value) -> Self {
        Self::start_with_limits(extra, json!({})).await
    }

    pub async fn start_with_limits(extra: Value, limits: Value) -> Self {
        let tg = FakeTelegram::start().await;
        let store = UxStore::new();
        let admin = FakeAdmin::over(&store);
        let ingress = Arc::new(Ingress::new(
            TestCatalog::new(vec![group_and_dm_profile(true)]),
            host_with_limits(extra, limits),
            store.clone(),
            MemoryPrivate::new(),
        ));
        let gateway = Arc::new(
            TelegramGateway::new(
                ingress,
                MemoryBroker::new(),
                MemoryLedger::new(),
                MemorySecrets::new(&[("personal", "telegram-bot-token", BOT_TOKEN.as_bytes())]),
                TelegramApi::new(Some(&tg.base)),
            )
            .with_ux_timing(
                store.clone(),
                admin.clone(),
                Duration::from_millis(20),
                Duration::from_millis(20),
                Duration::from_secs(5),
            )
            .with_poll_timing(0, Duration::from_millis(5)),
        );
        let install = gateway.plan().await.unwrap().remove(0);
        Self {
            tg,
            store,
            admin,
            gateway,
            install,
            stop: CancellationToken::new(),
            offset: None,
        }
    }

    /// Delivers one `message` update per element and requires the batch to settle.
    pub async fn receive(&mut self, messages: Vec<Value>) {
        let first = self.offset.unwrap_or(1);
        let result: Vec<Value> = messages
            .into_iter()
            .zip(first..)
            .map(|(message, id)| json!({"update_id": id, "message": message}))
            .collect();
        let settled = first + result.len() as i64;
        self.tg.push_updates(json!({"ok": true, "result": result}));
        self.gateway
            .poll_once(&self.install, &mut self.offset, &self.stop)
            .await
            .unwrap();
        assert_eq!(self.offset, Some(settled), "every update must settle");
    }
}

impl Drop for TelegramRig {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

pub fn dm_message(message_id: u64, text: &str) -> Value {
    json!({
        "message_id": message_id,
        "from": {"id": USER_ID, "is_bot": false},
        "chat": {"id": USER_ID, "type": "private"},
        "text": text
    })
}

pub fn group_message(message_id: u64, user_id: u64, text: &str) -> Value {
    json!({
        "message_id": message_id,
        "from": {"id": user_id, "is_bot": false},
        "chat": {"id": GROUP_ID, "type": "supergroup"},
        "text": text
    })
}
