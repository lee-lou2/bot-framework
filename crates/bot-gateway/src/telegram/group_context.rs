//! In-memory buffer of recent messages and pictures, so a call such as "what do you think?" brings its surroundings along.
//!
//! Group messages are kept only for bots with `group_context` set. They are untrusted text from anyone in the chat and
//! reach the database solely inside the payload of a request that called the bot.
use super::uploads::Upload;
use crate::chat::newest_within;
use bot_core::media::MAX_IMAGES_PER_TURN;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_AGE_SECS: u64 = 24 * 60 * 60;
const MAX_ROOMS: usize = 256;
const PICTURE_SECS: u64 = 30 * 60;

/// `(bot_id, chat_id, forum topic)`; topics never see each other's messages.
pub(crate) type Room = (u64, i64, Option<u64>);

pub(crate) struct Heard {
    pub message_id: u64,
    pub name: String,
    /// Telegram's send time in Unix seconds.
    pub at: u64,
    pub text: String,
}

#[derive(Default)]
pub(crate) struct GroupContext {
    rooms: Mutex<HashMap<Room, VecDeque<Heard>>>,
    /// When and what was last seen; a follow-up without a picture is usually about the one before it.
    pictures: Mutex<HashMap<Room, VecDeque<(u64, Upload)>>>,
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

impl GroupContext {
    fn rooms(&self) -> MutexGuard<'_, HashMap<Room, VecDeque<Heard>>> {
        self.rooms.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Remembers a message once, keeping the newest `limit` besides the one being handled, and drops expired ones.
    pub(crate) fn hear(&self, room: Room, limit: usize, heard: Heard) {
        let oldest = unix_now().saturating_sub(MAX_AGE_SECS);
        let mut rooms = self.rooms();
        rooms.retain(|_, messages| {
            while messages.front().is_some_and(|m| m.at < oldest) {
                messages.pop_front();
            }
            !messages.is_empty()
        });
        if rooms.len() >= MAX_ROOMS && !rooms.contains_key(&room) {
            let quietest = rooms
                .iter()
                .min_by_key(|(_, messages)| messages.back().map(|m| m.at))
                .map(|(room, _)| *room);
            if let Some(quietest) = quietest {
                rooms.remove(&quietest);
            }
        }
        let messages = rooms.entry(room).or_default();
        // A redelivered update must rebuild the same payload, so it is neither repeated nor reordered.
        if messages.iter().any(|m| m.message_id == heard.message_id) {
            return;
        }
        messages.push_back(heard);
        while messages.len() > limit + 1 {
            messages.pop_front();
        }
    }

    /// Messages around `message_id`, oldest first, within `budget` bytes of JSON.
    pub(crate) fn around(&self, room: Room, message_id: u64, budget: usize) -> Vec<Value> {
        let oldest = unix_now().saturating_sub(MAX_AGE_SECS);
        let messages = self
            .rooms()
            .get(&room)
            .into_iter()
            .flatten()
            .filter(|m| m.message_id != message_id && m.at >= oldest)
            .map(|m| json!({"name": m.name, "at": m.at, "text": m.text}))
            .collect();
        newest_within(messages, budget)
    }

    pub(crate) fn saw(&self, room: Room, at: u64, uploads: &[Upload]) {
        let oldest = unix_now().saturating_sub(PICTURE_SECS);
        let mut pictures = self.pictures.lock().unwrap_or_else(|e| e.into_inner());
        pictures.retain(|_, seen| {
            seen.retain(|(at, _)| *at >= oldest);
            !seen.is_empty()
        });
        let shown = uploads.iter().filter(|upload| upload.picture.is_some());
        for upload in shown {
            let seen = pictures.entry(room).or_default();
            if !seen
                .iter()
                .any(|(_, known)| known.file_id == upload.file_id)
            {
                seen.push_back((at, upload.clone()));
            }
            while seen.len() > MAX_IMAGES_PER_TURN {
                seen.pop_front();
            }
        }
    }

    /// Pictures posted in the last half hour, oldest first.
    pub(crate) fn recent_pictures(&self, room: Room) -> Vec<Upload> {
        let oldest = unix_now().saturating_sub(PICTURE_SECS);
        let pictures = self.pictures.lock().unwrap_or_else(|e| e.into_inner());
        let seen = pictures.get(&room).into_iter().flatten();
        seen.filter(|(at, _)| *at >= oldest)
            .map(|(_, upload)| upload.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heard(message_id: u64, age: u64) -> Heard {
        Heard {
            message_id,
            name: "Sam".into(),
            at: unix_now() - age,
            text: format!("m{message_id}"),
        }
    }

    fn texts(context: &GroupContext, room: Room, message_id: u64) -> Vec<String> {
        let items = context.around(room, message_id, usize::MAX);
        items
            .iter()
            .map(|item| item["text"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn bots_chats_and_topics_are_separate_rooms_and_old_messages_leave_memory() {
        let context = GroupContext::default();
        let room: Room = (1, -10, None);
        let others = [(2, -10, None), (1, -11, None), (1, -10, Some(7))];
        context.hear(room, 5, heard(1, MAX_AGE_SECS + 5));
        context.hear(room, 5, heard(2, 60));
        for other in others {
            context.hear(other, 5, heard(3, 50));
        }
        assert_eq!(texts(&context, room, 9), ["m2"]);
        assert_eq!(context.rooms()[&room].len(), 1, "expired text is dropped");
        for other in others {
            assert_eq!(texts(&context, other, 9), ["m3"]);
        }
    }

    #[test]
    fn the_room_count_stays_bounded_by_dropping_the_quietest() {
        let context = GroupContext::default();
        for chat in 0..=MAX_ROOMS as i64 {
            let age = 1_000 - chat as u64;
            context.hear((1, -1 - chat, None), 5, heard(1, age));
        }
        assert_eq!(context.rooms().len(), MAX_ROOMS);
        assert!(texts(&context, (1, -1, None), 9).is_empty());
        assert_eq!(texts(&context, (1, -2, None), 9), ["m1"]);
    }
}
