//! Telegram DM and group intake: who is calling, what the message refers to, and the pictures and files that come along.
use super::{
    Installation, TelegramGateway,
    group_context::{Heard, unix_now},
    parse::{
        forum_topic_id, mentions_bot, negative_i64, positive_u64, replies_to_bot,
        reply_context_prefix, reply_to_message_id, sender_name, strip_bot_mention,
    },
    uploads::{Upload, uploads},
    ux::{Origin, StopWord, TrackedRun},
};
use crate::{
    chat::{MAX_MESSAGE_CHARS, NO_TEXT, Shown, hidden_images, one_line},
    entrance::Real,
    identity,
    image::checked,
    inbound::{Event, Inbound, valid_request_id},
    ingress::Admission,
    stop::is_stop_phrase,
};
use bot_core::{
    id::RequestId,
    intake::SURROUNDINGS,
    media::{ImagePart, MAX_IMAGE_BYTES, MAX_IMAGES_PER_TURN},
    state::{Conversation, ConversationKind},
};
use serde_json::{Value, json};
use std::{collections::HashMap, time::Duration};
use tokio_util::sync::CancellationToken;

/// JSON overhead of adding `"surroundings":[…]` and `"images":[…]` to a request body.
const KEY_BYTES: usize = 64;
/// JSON framing of one entry in `body.images`.
const IMAGE_BYTES: usize = 64;
/// One bot's updates are handled in order, so a slow download may not hold up everybody else for long.
const PICTURE_BUDGET: Duration = Duration::from_secs(12);

/// Images ready for the model and how each upload was shown, by file ID.
#[derive(Default)]
struct Pictures {
    parts: Vec<ImagePart>,
    shown: HashMap<String, Shown>,
}

impl TelegramGateway {
    /// Downloads the newest pictures side by side and keeps those that fit `room` bytes of JSON.
    async fn pictures(&self, install: &Installation, uploads: &[Upload], room: usize) -> Pictures {
        let mut wanted: Vec<_> = uploads
            .iter()
            .filter_map(|upload| Some((upload, upload.picture.as_ref()?)))
            .collect();
        wanted.drain(..wanted.len().saturating_sub(MAX_IMAGES_PER_TURN));
        if wanted.is_empty() {
            return Pictures::default();
        }
        let Some(token) = self.creds.bot_token(&install.profile, &install.alias).await else {
            return Pictures::default();
        };
        let api = self.creds.api();
        let share = (room / wanted.len()).saturating_sub(IMAGE_BYTES);
        let loads = wanted.iter().map(|(_, picture)| async {
            let copy = picture.fitting(share);
            let load = api.download(&token, &copy.file_id, MAX_IMAGE_BYTES);
            let bytes = tokio::time::timeout(PICTURE_BUDGET, load).await.ok()??;
            checked(&bytes)
        });
        let loaded = futures_util::future::join_all(loads).await;
        let (mut pictures, mut used) = (Pictures::default(), 0usize);
        for ((upload, picture), part) in wanted.into_iter().zip(loaded) {
            let Some(part) = part else {
                continue;
            };
            used += part.data.len() + part.media_type.len() + IMAGE_BYTES;
            if used > room {
                break;
            }
            pictures.parts.push(part);
            let shown = Shown {
                number: pictures.parts.len(),
                reduced: picture.fitting(share).reduced,
                original: picture.original,
            };
            pictures.shown.insert(upload.file_id.clone(), shown);
        }
        pictures
    }

    pub(super) async fn on_message(
        &self,
        install: &Installation,
        message: &Value,
        stop: &CancellationToken,
    ) -> bool {
        let Some(chat) = message.get("chat") else {
            return true;
        };
        let is_group = match chat["type"].as_str() {
            Some("private") => false,
            Some("group" | "supergroup") => true,
            _ => return true,
        };
        let Some(from) = message.get("from") else {
            return true;
        };
        if from["is_bot"].as_bool() == Some(true) {
            return true;
        }
        let (Some(user_id), Some(message_id)) = (
            positive_u64(&from["id"]),
            positive_u64(&message["message_id"]),
        ) else {
            return true;
        };
        let chat_id: i64 = if is_group {
            let Some(id) = negative_i64(&chat["id"]) else {
                return true;
            };
            id
        } else {
            let Some(id) = positive_u64(&chat["id"]).filter(|id| *id == user_id) else {
                return true;
            };
            let Ok(signed) = i64::try_from(id) else {
                return true;
            };
            signed
        };

        let (raw_text, entities) = if let Some(text) = message["text"].as_str() {
            (Some(text), message.get("entities"))
        } else if let Some(caption) = message["caption"].as_str() {
            (Some(caption), message.get("caption_entities"))
        } else {
            (None, None)
        };
        let mentioned = raw_text.is_some_and(|text| {
            install
                .username
                .as_deref()
                .is_some_and(|username| mentions_bot(text, entities, username))
        });
        let called = !is_group || mentioned || replies_to_bot(message, install.bot_id);
        let context_limit = self
            .ingress
            .host()
            .telegram
            .bots
            .get(&install.alias)
            .filter(|_| is_group)
            .map_or(0, |bot| bot.group_context);
        if !called && context_limit == 0 {
            return true;
        }

        let real = if is_group {
            Real::TelegramGroups {
                bot_id: install.bot_id,
            }
        } else {
            Real::TelegramDm {
                bot_id: install.bot_id,
            }
        };
        let Ok(routes) = self.ingress.routes() else {
            return !called;
        };
        let snapshot = match routes.find(&real) {
            Some(route) if route.snapshot.id == install.profile => route.snapshot.clone(),
            _ => return true,
        };
        let Some(principal) = identity::telegram(user_id) else {
            return true;
        };
        let is_member = snapshot.members.contains_key(&principal);

        let files = uploads(message);
        let alias = install.alias.as_str();
        let name = sender_name(from);
        let thread_id = is_group.then(|| forum_topic_id(message)).flatten();
        let room = (install.bot_id, chat_id, thread_id);
        let sent_at = message["date"].as_u64().unwrap_or_else(unix_now);
        let own_text = raw_text.map(|text| match install.username.as_deref() {
            Some(username) if is_group => strip_bot_mention(text, username),
            _ => text.trim().to_owned(),
        });
        let own_text = own_text.filter(|text| !text.is_empty());
        if context_limit > 0 {
            let labels = files.iter().map(|file| file.label(alias, None));
            let said: Vec<String> = own_text
                .as_deref()
                .map(|text| one_line(text, MAX_MESSAGE_CHARS))
                .into_iter()
                .chain(labels)
                .collect();
            if !said.is_empty() {
                self.group_context.hear(
                    room,
                    context_limit,
                    Heard {
                        message_id,
                        name: name.clone().unwrap_or_else(|| principal.0.clone()),
                        at: sent_at,
                        text: said.join("\n"),
                    },
                );
            }
        }
        let earlier = self.group_context.recent_pictures(room);
        self.group_context.saw(room, sent_at, &files);
        if !called {
            return true;
        }
        if own_text.is_none() && files.is_empty() && !mentioned {
            return true;
        }
        let conversation = Conversation {
            kind: if is_group {
                ConversationKind::Channel
            } else {
                ConversationKind::Direct
            },
            id: format!("{}/{chat_id}", install.bot_id),
            thread: thread_id.map(|id| id.to_string()),
        };
        let origin = Origin {
            profile: install.profile.clone(),
            alias: install.alias.clone(),
            chat_id,
            message_id,
            thread_id,
            principal: principal.clone(),
        };
        if let Some(ux) = &self.ux
            && is_member
            && files.is_empty()
            && own_text
                .as_deref()
                .is_some_and(|text| is_stop_phrase(text, &self.ingress.host().stop_words))
        {
            if self.ingress.verify_active().await.is_err() {
                return false;
            }
            match ux.stop_room(&origin, &conversation, &snapshot).await {
                StopWord::Pass => {}
                StopWord::Handled => return true,
                StopWord::Retry => return false,
            }
        }
        let request = format!("tg.{chat_id}.{message_id}");
        if !valid_request_id(&request) {
            return true;
        }

        let quote = reply_context_prefix(message, install.bot_id);
        let quoted = if quote.is_some() {
            uploads(&message["reply_to_message"])
        } else {
            Vec::new()
        };
        // A request without a picture of its own is usually about the one it answers, or the last one posted here.
        let mut candidates = [quoted.clone(), files.clone()].concat();
        let repeated = !candidates.iter().any(|file| file.picture.is_some());
        if repeated {
            candidates = earlier;
        }
        let limits = *self.ingress.limits();
        let taken = raw_text.map_or(0, str::len) + KEY_BYTES;
        let room_left = limits.body_bytes.saturating_sub(taken) / 4 * 3;
        let pictures = if is_member {
            self.pictures(install, &candidates, room_left).await
        } else {
            Pictures::default()
        };
        let label = |file: &Upload| file.label(alias, pictures.shown.get(&file.file_id));
        let mut parts: Vec<String> = quote.into_iter().collect();
        parts.extend(quoted.iter().map(label));
        parts.push(match own_text {
            Some(text) => text,
            None if files.is_empty() => NO_TEXT.to_owned(),
            None => String::new(),
        });
        parts.extend(files.iter().map(label));
        if repeated {
            let again = candidates
                .iter()
                .filter(|f| pictures.shown.contains_key(&f.file_id));
            parts.extend(again.map(|file| format!("Posted earlier in this chat: {}", label(file))));
        } else {
            let hidden = candidates
                .iter()
                .filter(|f| f.picture.is_some() && !pictures.shown.contains_key(&f.file_id));
            parts.extend(hidden_images(hidden.count()));
        }
        parts.retain(|part| !part.is_empty());

        let mut body = json!({
            "text": parts.join("\n"),
            "message_id": message_id.to_string(),
        });
        if let Some(reply_id) = reply_to_message_id(message) {
            body["reply_to_message_id"] = json!(reply_id.to_string());
        }
        if let Some(name) = name {
            body["sender_name"] = json!(name);
        }
        if !pictures.parts.is_empty() {
            body["images"] = json!(pictures.parts);
        }
        if context_limit > 0 {
            // Surroundings are optional: they must never push the call itself over the intake body limit.
            let used = body.to_string().len() + KEY_BYTES;
            let spare = limits.body_bytes.saturating_sub(used);
            let around = self.group_context.around(room, message_id, spare);
            if !around.is_empty() {
                body[SURROUNDINGS] = json!(around);
            }
        }
        let mut attachments: Vec<String> = files
            .iter()
            .chain(&quoted)
            .map(|file| file.reference(alias))
            .collect();
        attachments.truncate(limits.attachments);
        let inbound = Inbound {
            real,
            principal,
            request: RequestId(request),
            conversation,
            attachments,
            body,
            event: Event::Message,
        };
        let admission = self.ingress.admit_with(&routes, inbound).await;
        if let Admission::Accepted { run, .. } = &admission {
            if is_group {
                self.reply_targets.record(run.clone(), message_id);
            }
            if let Some(ux) = &self.ux {
                ux.track(
                    TrackedRun {
                        origin,
                        run: run.clone(),
                    },
                    stop.clone(),
                );
            }
        }
        admission.settled()
    }
}
