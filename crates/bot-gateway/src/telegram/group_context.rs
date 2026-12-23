//! In-memory buffer of recent group messages, so a call such as "what do you think?" brings its surroundings along.
//!
//! Filled only for bots with `group_context` set. Messages are untrusted text from anyone in the chat and reach the
//! database solely inside the payload of a request that called the bot.
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) const MAX_MESSAGE_CHARS: usize = 1_000;
const MAX_AGE_SECS: u64 = 24 * 60 * 60;
const MAX_ROOMS: usize = 256;
/// Total JSON size per request; the newest messages win.
const MAX_CONTEXT_BYTES: usize = 32 * 1024;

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

    /// Unanswered messages around `message_id`, oldest first, within `budget` bytes of JSON.
    pub(crate) fn around(&self, room: Room, message_id: u64, budget: usize) -> Vec<Value> {
        let oldest = unix_now().saturating_sub(MAX_AGE_SECS);
        let budget = budget.min(MAX_CONTEXT_BYTES);
        let mut used = 0usize;
        let mut items: Vec<Value> = self
            .rooms()
            .get(&room)
            .into_iter()
            .flatten()
            .rev()
            .filter(|m| m.message_id != message_id && m.at >= oldest)
            .map(|m| json!({"name": m.name, "at": m.at, "text": m.text}))
            .take_while(|item| {
                used += item.to_string().len() + 1;
                used <= budget
            })
            .collect();
        items.reverse();
        items
    }

    /// Forgets a call that was answered and everything before it; the conversation history now holds that exchange.
    pub(crate) fn answered(&self, room: Room, message_id: u64) {
        let mut rooms = self.rooms();
        if let Some(messages) = rooms.get_mut(&room)
            && let Some(call) = messages.iter().position(|m| m.message_id == message_id)
        {
            messages.drain(..=call);
        }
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
    fn answering_forgets_the_call_and_everything_before_it_only() {
        let context = GroupContext::default();
        let room: Room = (1, -10, None);
        for id in 1..=5 {
            context.hear(room, 10, heard(id, 60 - id));
        }
        context.answered(room, 99);
        assert_eq!(texts(&context, room, 5), ["m1", "m2", "m3", "m4"]);
        context.answered(room, 3);
        assert_eq!(texts(&context, room, 5), ["m4"]);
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
