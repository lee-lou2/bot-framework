//! What a Slack request brings along: the messages around it, readable names and links, forwarded text, files, and images.
use super::{
    SlackGateway,
    api::{Body, Raw},
    frame::{FileRef, Forwarded, parse_file_refs},
    media::{Images, is_image_candidate},
    socket::Installation,
    text::{self, Names},
};
use crate::chat::{MAX_MESSAGE_CHARS, MAX_SURROUNDINGS_BYTES, Shown, newest_within};
use bot_core::media::ImagePart;
use serde_json::{Value, json};
use std::{collections::HashMap, time::Duration};
use tokio::time::{Instant, timeout_at};

/// Stays inside Slack Socket Mode's 3-second ack deadline; a late ack only causes a harmless redelivery.
const BUDGET: Duration = Duration::from_millis(2_400);
/// The end of `BUDGET` that slow messages and names cannot eat into.
const FOR_IMAGES: Duration = Duration::from_millis(1_200);
/// Keys, IDs, and names of the request body besides text, surroundings, and images.
const BODY_OVERHEAD: usize = 1_024;
const NO_TEXT: &str = "[Called you without writing anything]";
const PAGE: &str = "200";
/// `conversations.replies` pages read to reach the end of a long thread.
const MAX_PAGES: usize = 5;
/// A channel moves on; a 1:1 conversation is picked up again days later.
const CHANNEL_SECS: u64 = 24 * 60 * 60;
const DIRECT_SECS: u64 = 7 * 24 * 60 * 60;
/// Earlier messages searched for images when the request has none, and how old they may be outside a thread.
const IMAGE_LOOKBACK: usize = 10;
const IMAGE_SECS: u64 = 30 * 60;

/// The message being admitted, already without the bot's own mention.
#[derive(Clone, Copy)]
pub(super) struct Said<'a> {
    pub channel: &'a str,
    pub user: &'a str,
    pub ts: &'a str,
    pub thread: Option<&'a str>,
    pub direct: bool,
    pub text: &'a str,
    pub files: &'a [FileRef],
    pub forwarded: &'a [Forwarded],
}

#[derive(Default)]
pub(super) struct Seen {
    pub text: String,
    pub sender_name: Option<String>,
    pub channel_name: Option<String>,
    /// `None` when not configured; the flag beside it says that reading them failed.
    pub surroundings: Option<Vec<Value>>,
    pub missing: bool,
    pub images: Vec<ImagePart>,
    pub file_ids: Vec<String>,
}

fn seconds(ts: &str) -> Option<u64> {
    ts.split_once('.')?.0.parse().ok()
}

fn order(ts: &str) -> (u64, u64) {
    let (secs, micros) = ts.split_once('.').unwrap_or((ts, "0"));
    (secs.parse().unwrap_or(0), micros.parse().unwrap_or(0))
}

fn ts_of(message: &Value) -> &str {
    message["ts"].as_str().unwrap_or_default()
}

/// Joins, topic changes, and other notices are not something anybody said.
fn is_said(message: &Value) -> bool {
    matches!(
        message["subtype"].as_str(),
        None | Some("file_share" | "thread_broadcast" | "bot_message" | "me_message")
    )
}

/// Images of the most recent messages before `ts`, oldest first.
fn recent_images(before: &[&Value], ts: &str, threaded: bool) -> Vec<FileRef> {
    let now = seconds(ts).unwrap_or(0);
    let mut files: Vec<FileRef> = Vec::new();
    for message in before.iter().rev().take(IMAGE_LOOKBACK) {
        let sent = seconds(ts_of(message)).unwrap_or(0);
        if !threaded && now.saturating_sub(sent) > IMAGE_SECS {
            break;
        }
        let mut images = parse_file_refs(message);
        images.retain(is_image_candidate);
        images.reverse();
        files.extend(images);
    }
    files.truncate(bot_core::media::MAX_IMAGES_PER_TURN);
    files.reverse();
    files
}

/// One surrounding message as the runtime renders it; `None` when there is nothing to read.
fn item(
    message: &Value,
    install: &Installation,
    names: &Names,
    shown: &HashMap<String, Shown>,
    in_thread: bool,
) -> Option<Value> {
    let mut parts = vec![text::clip(
        text::readable(&text::body(message), names).trim(),
        MAX_MESSAGE_CHARS,
    )];
    for forwarded in &text::forwarded(message) {
        parts.push(text::clip(
            &text::quote(forwarded, names),
            MAX_MESSAGE_CHARS,
        ));
    }
    for file in &parse_file_refs(message) {
        parts.push(text::label(file, &install.alias, shown.get(&file.id)));
    }
    let replies = message["reply_count"].as_u64().unwrap_or(0);
    if !in_thread && replies > 0 {
        parts.push(format!("[{replies} replies in its thread]"));
    }
    parts.retain(|part| !part.is_empty());
    if parts.is_empty() {
        return None;
    }
    let mut item = json!({"at": seconds(ts_of(message)), "text": parts.join("\n")});
    let user = message["user"].as_str().unwrap_or_default();
    if user == install.bot_user {
        item["you"] = json!(true);
    } else if let Some(name) = names.get(user) {
        item["name"] = json!(name);
    } else {
        let app = message["bot_profile"]["name"]
            .as_str()
            .or_else(|| message["username"].as_str());
        item["name"] = json!(app.map_or_else(|| user.to_owned(), |app| format!("{app} (app)")));
    }
    Some(item)
}

impl SlackGateway {
    /// Messages up to and including this one, oldest first, or `None` when Slack would not give them.
    async fn messages_until(
        &self,
        install: &Installation,
        token: &str,
        said: &Said<'_>,
        limit: usize,
    ) -> Option<Vec<Value>> {
        let mut form = vec![
            ("channel", said.channel.to_owned()),
            ("latest", said.ts.to_owned()),
            ("inclusive", "true".to_owned()),
        ];
        let method = match said.thread {
            Some(root) => {
                form.push(("ts", root.to_owned()));
                form.push(("limit", PAGE.to_owned()));
                "conversations.replies"
            }
            None => {
                let age = if said.direct {
                    DIRECT_SECS
                } else {
                    CHANNEL_SECS
                };
                let oldest = seconds(said.ts).unwrap_or(0).saturating_sub(age);
                form.push(("oldest", format!("{oldest}.000000")));
                form.push(("limit", (limit + 1).to_string()));
                "conversations.history"
            }
        };
        let mut messages: Vec<Value> = Vec::new();
        for _ in 0..MAX_PAGES {
            let reply = match self
                .creds
                .call_passive(method, token, Body::Form(form.clone()))
                .await
            {
                Raw::Ok(reply) => reply,
                raw => {
                    if let Raw::Error(code) = &raw {
                        tracing::warn!(workspace = %install.alias, method, error = %code, "cannot read the messages around a Slack request");
                    }
                    return None;
                }
            };
            messages.extend(reply["messages"].as_array().into_iter().flatten().cloned());
            let next = reply["response_metadata"]["next_cursor"]
                .as_str()
                .filter(|cursor| !cursor.is_empty() && said.thread.is_some());
            let Some(next) = next.map(str::to_owned) else {
                break;
            };
            form.retain(|(key, _)| *key != "cursor");
            form.push(("cursor", next));
        }
        messages.retain(|m| order(ts_of(m)) <= order(said.ts) && !ts_of(m).is_empty());
        messages.sort_by_key(|m| order(ts_of(m)));
        messages.dedup_by(|a, b| ts_of(a) == ts_of(b));
        Some(messages)
    }

    /// Reads everything the request refers to. Never fails: what cannot be read in time is left out, and the result says so.
    /// `limit` is how many earlier messages to bring; `room` is the size budget of the whole request body.
    pub(super) async fn look_around(
        &self,
        install: &Installation,
        said: &Said<'_>,
        limit: usize,
        room: usize,
    ) -> Seen {
        let deadline = Instant::now() + BUDGET;
        let reading_ends = deadline - FOR_IMAGES;
        let token = timeout_at(
            reading_ends,
            self.creds.bot_token(&install.profile, &install.alias),
        );
        let Ok(Some(token)) = token.await else {
            return describe(
                install,
                said,
                None,
                &Names::new(),
                Images::default(),
                limit,
                room,
            );
        };
        // Threads are read even without `context_messages`, because a request there may be about an earlier picture.
        let reading = async {
            if limit > 0 || (said.thread.is_some() && said.files.is_empty()) {
                self.messages_until(install, &token, said, limit).await
            } else {
                Some(Vec::new())
            }
        };
        let naming = async {
            if said.direct {
                None
            } else {
                self.channel_label(install, &token, said.channel, limit > 0)
                    .await
            }
        };
        let (messages, channel_name) = tokio::join!(
            timeout_at(reading_ends, reading),
            timeout_at(reading_ends, naming)
        );
        let messages = messages.ok().flatten();
        let context = messages.as_deref().map(|all| Context::of(all, said, limit));
        let mut said = *said;
        let (stored_files, stored_forwarded) = context
            .as_ref()
            .and_then(|context| context.current)
            .map(|message| (parse_file_refs(message), text::forwarded(message)))
            .unwrap_or_default();
        // `app_mention` can arrive without the files that the stored message carries.
        if said.files.is_empty() && said.forwarded.is_empty() {
            (said.files, said.forwarded) = (&stored_files, &stored_forwarded);
        }
        let people = people_in(&said, context.as_ref());
        let names = timeout_at(
            reading_ends + FOR_IMAGES / 3,
            self.names(install, &token, &people),
        )
        .await
        .unwrap_or_default();
        let mut pictures: Vec<FileRef> = said.files.to_vec();
        pictures.extend(said.forwarded.iter().flat_map(|f| f.files.iter().cloned()));
        if pictures.is_empty()
            && let Some(context) = &context
        {
            pictures = recent_images(&context.recent, said.ts, said.thread.is_some());
        }
        let images = if pictures.is_empty() {
            Images::default()
        } else {
            let room = room.saturating_sub(MAX_SURROUNDINGS_BYTES.min(room / 2));
            timeout_at(deadline, self.load_images(&token, &pictures, room))
                .await
                .unwrap_or_default()
        };
        let mut seen = describe(
            install,
            &said,
            context.as_ref(),
            &names,
            images,
            limit,
            room,
        );
        seen.channel_name = channel_name.ok().flatten();
        seen
    }
}

/// Messages read around the request.
struct Context<'a> {
    current: Option<&'a Value>,
    /// Everything said before it, oldest first.
    recent: Vec<&'a Value>,
    /// The part of `recent` the model is shown: the newest ones, and the message that opened the thread.
    shown: Vec<&'a Value>,
}

impl<'a> Context<'a> {
    fn of(messages: &'a [Value], said: &Said<'_>, limit: usize) -> Self {
        let recent: Vec<&Value> = messages
            .iter()
            .filter(|m| ts_of(m) != said.ts && is_said(m))
            .collect();
        let mut shown = recent[recent.len().saturating_sub(limit)..].to_vec();
        if let (Some(root), Some(first), Some(opening)) =
            (said.thread, shown.first(), recent.first())
            && ts_of(opening) == root
            && ts_of(first) != root
        {
            shown[0] = opening;
        }
        Self {
            current: messages.iter().find(|m| ts_of(m) == said.ts),
            recent,
            shown,
        }
    }
}

/// Everyone whose name the request needs, the sender first.
fn people_in(said: &Said<'_>, context: Option<&Context<'_>>) -> Vec<String> {
    let mut ids = vec![said.user.to_owned()];
    ids.extend(text::mentioned(said.text));
    for forwarded in said.forwarded {
        ids.extend(forwarded.author.clone());
        ids.extend(text::mentioned(&forwarded.text));
    }
    for message in context.iter().flat_map(|c| c.shown.iter().rev()) {
        ids.extend(message["user"].as_str().map(str::to_owned));
        ids.extend(text::mentioned(&text::body(message)));
    }
    let mut seen = std::collections::HashSet::new();
    ids.retain(|id| !id.is_empty() && seen.insert(id.clone()));
    ids
}

/// Shortens a message that alone would exceed the request body limit instead of losing it.
fn fit(text: String, room: usize) -> String {
    let allowed = room.saturating_sub(BODY_OVERHEAD.min(room / 4));
    let size = Value::from(text.as_str()).to_string().len();
    if size <= allowed {
        return text;
    }
    let keep = text.chars().count() * allowed / size * 9 / 10;
    format!(
        "{}\n[The rest of this message was too long to pass on.]",
        text::clip(&text, keep)
    )
}

fn describe(
    install: &Installation,
    said: &Said<'_>,
    context: Option<&Context<'_>>,
    names: &Names,
    images: Images,
    limit: usize,
    room: usize,
) -> Seen {
    let mut parts = vec![text::readable(said.text, names).trim().to_owned()];
    parts.extend(said.forwarded.iter().map(|f| text::quote(f, names)));
    let files: Vec<&FileRef> = said
        .files
        .iter()
        .chain(said.forwarded.iter().flat_map(|f| f.files.iter()))
        .collect();
    parts.extend(
        files
            .iter()
            .map(|file| text::label(file, &install.alias, images.shown.get(&file.id))),
    );
    let pictures = files.iter().filter(|file| is_image_candidate(file));
    let hidden = pictures
        .filter(|file| !images.shown.contains_key(&file.id))
        .count();
    if hidden > 0 {
        parts.push(format!(
            "[{hidden} of these images could not be shown to you; do not answer as if you had seen them]"
        ));
    }
    parts.retain(|part| !part.is_empty());
    if parts.is_empty() {
        parts.push(NO_TEXT.to_owned());
    }
    let text = fit(parts.join("\n"), room);
    let used = Value::from(text.as_str()).to_string().len()
        + images.parts.iter().map(|i| i.data.len()).sum::<usize>()
        + BODY_OVERHEAD;
    let surroundings = context.filter(|_| limit > 0).map(|context| {
        let items = context
            .shown
            .iter()
            .filter_map(|m| item(m, install, names, &images.shown, said.thread.is_some()))
            .collect();
        newest_within(items, room.saturating_sub(used))
    });
    Seen {
        text,
        sender_name: names.get(said.user).cloned(),
        channel_name: None,
        missing: limit > 0 && surroundings.is_none(),
        surroundings,
        images: images.parts,
        file_ids: files.iter().map(|file| file.id.clone()).collect(),
    }
}

#[cfg(test)]
mod tests;
