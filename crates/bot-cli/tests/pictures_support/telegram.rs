//! A small fake Telegram Bot API: queued updates in, recorded sends out, injectable failures.

use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

pub const BOT_ID: u64 = 200_300_400;
pub const USER: i64 = 77_000_001;

/// One request the bot made: the method and its body (JSON, or multipart text).
#[derive(Clone, Debug)]
pub struct Call {
    pub method: String,
    pub body: String,
}

impl Call {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    /// The `text` of a message, or the `caption` of an upload.
    pub fn text(&self) -> String {
        match self.json()["text"].as_str() {
            Some(text) => text.to_owned(),
            None => field(&self.body, "caption").unwrap_or_default(),
        }
    }

    /// The marker inside an uploaded picture (`shot-<tag>-<n>`).
    pub fn shot(&self) -> Option<String> {
        let at = self.body.find("shot-")?;
        Some(
            self.body[at..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect(),
        )
    }
}

fn field(body: &str, name: &str) -> Option<String> {
    let needle = format!("name=\"{name}\"\r\n\r\n");
    let start = body.find(&needle)? + needle.len();
    let end = body[start..].find("\r\n--")?;
    Some(body[start..start + end].to_owned())
}

#[derive(Default)]
struct State {
    calls: Mutex<Vec<Call>>,
    updates: Mutex<VecDeque<Value>>,
    failures: Mutex<VecDeque<(String, u16, Value)>>,
    next: Mutex<u64>,
}

pub struct FakeTelegram {
    pub base: String,
    state: Arc<State>,
    task: JoinHandle<()>,
}

impl Drop for FakeTelegram {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeTelegram {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let state = Arc::new(State::default());
        let shared = state.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = shared.clone();
                tokio::spawn(async move {
                    let _ = serve(stream, &shared).await;
                });
            }
        });
        Self { base, state, task }
    }

    pub fn say(&self, id: u64, text: &str) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        self.state.updates.lock().unwrap().push_back(json!({
            "update_id": id,
            "message": {"message_id": id, "date": now,
                        "from": {"id": USER, "is_bot": false, "first_name": "Alex"},
                        "chat": {"id": USER, "type": "private"}, "text": text}
        }));
    }

    pub fn fail_next(&self, method: &str, status: u16, body: Value) {
        self.state
            .failures
            .lock()
            .unwrap()
            .push_back((method.to_owned(), status, body));
    }

    /// Recorded calls to any of `methods`, oldest first.
    pub fn calls(&self, methods: &[&str]) -> Vec<Call> {
        self.state
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| methods.contains(&c.method.as_str()))
            .cloned()
            .collect()
    }

    /// Messages and uploads, the calls that put something in the chat.
    pub fn posts(&self) -> Vec<Call> {
        self.calls(&["sendMessage", "sendPhoto", "sendDocument"])
    }
}

async fn serve(mut stream: TcpStream, state: &State) -> std::io::Result<()> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = raw[head_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    let method = head
        .split_whitespace()
        .nth(1)
        .and_then(|path| path.rsplit('/').next())
        .unwrap_or_default()
        .to_owned();
    let (status, answer) = answer(state, &method, &String::from_utf8_lossy(&body)).await;
    let answer = answer.to_string();
    let reply = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
        answer.len()
    );
    stream.write_all(reply.as_bytes()).await?;
    stream.shutdown().await
}

async fn answer(state: &State, method: &str, body: &str) -> (u16, Value) {
    if method != "getUpdates" {
        state.calls.lock().unwrap().push(Call {
            method: method.to_owned(),
            body: body.to_owned(),
        });
    }
    let injected = {
        let mut failures = state.failures.lock().unwrap();
        let at = failures.iter().position(|(name, ..)| name == method);
        at.and_then(|at| failures.remove(at))
    };
    if let Some((_, status, body)) = injected {
        return (status, body);
    }
    let ok = |result: Value| (200, json!({"ok": true, "result": result}));
    match method {
        "getMe" => ok(json!({"id": BOT_ID, "is_bot": true, "username": "ops_bot"})),
        "getUpdates" => {
            let next = state.updates.lock().unwrap().pop_front();
            match next {
                Some(update) => ok(json!([update])),
                None => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    ok(json!([]))
                }
            }
        }
        "sendMessage" | "sendPhoto" | "sendDocument" => {
            let mut next = state.next.lock().unwrap();
            *next += 1;
            ok(json!({"message_id": *next + 100, "chat": {"id": USER, "type": "private"}}))
        }
        _ => ok(json!(true)),
    }
}
