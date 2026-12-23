//! Telegram update parsing for group mentions, sender names, quoted replies, forum topics, and inbound attachments.
use crate::{
    chat::{Shown, file_label, one_line},
    image::MAX_IMAGE_PX,
};
use bot_core::{identity::display_name, media::MAX_IMAGE_BYTES};
use serde_json::Value;

/// A whole Telegram message, so an answer to a long card keeps the end of it.
const MAX_QUOTE_CHARS: usize = 4_096;
const MAX_FILE_ID_LEN: usize = 200;

/// Extracts a positive integer ID from a Telegram JSON field.
pub(crate) fn positive_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|n| u64::try_from(n).ok()))
        .filter(|id| *id > 0)
}

/// Cleaned `first_name last_name` (else `username`) of a Telegram user: display only, never an identity.
pub(crate) fn sender_name(from: &Value) -> Option<String> {
    let field = |key: &str| from[key].as_str().unwrap_or_default();
    display_name(&format!("{} {}", field("first_name"), field("last_name")))
        .or_else(|| display_name(field("username")))
}

/// Extracts a negative signed chat ID (Telegram group / supergroup ID).
pub(crate) fn negative_i64(value: &Value) -> Option<i64> {
    value.as_i64().filter(|id| *id < 0)
}

/// Returns the forum topic ID only when Telegram marks the message as a topic message.
/// Passing `message_thread_id` in non-forum supergroups fails with HTTP 400.
pub(crate) fn forum_topic_id(message: &Value) -> Option<u64> {
    if message["is_topic_message"].as_bool() != Some(true) {
        return None;
    }
    positive_u64(&message["message_thread_id"])
}

/// Slices a UTF-8 string by Telegram's UTF-16 code-unit `offset` and `length`.
pub(crate) fn utf16_slice(text: &str, offset: usize, length: usize) -> Option<(usize, usize)> {
    let target_end = offset.checked_add(length)?;
    let mut unit = 0usize;
    let mut start_byte = (offset == 0).then_some(0usize);
    let mut end_byte = (target_end == 0).then_some(0usize);
    for (byte_idx, ch) in text.char_indices() {
        if unit == offset && start_byte.is_none() {
            start_byte = Some(byte_idx);
        }
        unit += ch.len_utf16();
        let next_byte = byte_idx + ch.len_utf8();
        if unit == target_end && end_byte.is_none() {
            end_byte = Some(next_byte);
        }
        if start_byte.is_some() && end_byte.is_some() {
            break;
        }
    }
    let (start, end) = (start_byte?, end_byte?);
    (start <= end && end <= text.len()).then_some((start, end))
}

fn is_mention_boundary(ch: Option<char>) -> bool {
    ch.is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
}

/// Returns whether a group message explicitly mentions `@username` (via entities or boundary-safe scan).
pub(crate) fn mentions_bot(text: &str, entities: Option<&Value>, username: &str) -> bool {
    if username.is_empty() {
        return false;
    }
    let target = format!("@{username}");
    if let Some(list) = entities.and_then(Value::as_array) {
        for entity in list {
            let kind = entity["type"].as_str().unwrap_or_default();
            let (Some(offset), Some(length)) = (
                entity["offset"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok()),
                entity["length"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok()),
            ) else {
                continue;
            };
            let Some((start, end)) = utf16_slice(text, offset, length) else {
                continue;
            };
            let slice = &text[start..end];
            if kind == "mention" && slice.eq_ignore_ascii_case(&target) {
                return true;
            }
            if kind == "bot_command"
                && let Some((_, bot)) = slice.split_once('@')
                && bot.eq_ignore_ascii_case(username)
            {
                return true;
            }
        }
    }
    let lower = text.to_ascii_lowercase();
    let needle = target.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find(&needle) {
        let idx = from + rel;
        let end = idx + needle.len();
        let before = text[..idx].chars().next_back();
        let after = text[end..].chars().next();
        if (before != Some('@') && is_mention_boundary(before) || before == Some('/'))
            && is_mention_boundary(after)
        {
            return true;
        }
        from = end;
    }
    false
}

/// Strips `@username` mentions (including `/cmd@username` suffixes) while preserving other text.
pub(crate) fn strip_bot_mention(text: &str, username: &str) -> String {
    if username.is_empty() {
        return text.trim().to_owned();
    }
    let needle = format!("@{}", username.to_ascii_lowercase());
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find(&needle) {
        let idx = cursor + rel;
        let end = idx + needle.len();
        let before = text[..idx].chars().next_back();
        let after = text[end..].chars().next();
        let is_command_suffix = before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            && text[..idx]
                .rsplit(|c: char| c.is_whitespace())
                .next()
                .is_some_and(|tok| tok.starts_with('/'));
        let is_plain_mention = is_mention_boundary(before);
        if (is_plain_mention || is_command_suffix) && is_mention_boundary(after) {
            out.push_str(&text[cursor..idx]);
            cursor = end;
        } else {
            out.push_str(&text[cursor..end]);
            cursor = end;
        }
    }
    out.push_str(&text[cursor..]);
    let mut collapsed = String::with_capacity(out.len());
    for (i, line) in out.lines().enumerate() {
        if i > 0 {
            collapsed.push('\n');
        }
        collapsed.push_str(line.trim());
    }
    collapsed.trim().to_owned()
}

/// Returns true when the message directly replies to a non-service message sent by `bot_id`.
pub(crate) fn replies_to_bot(message: &Value, bot_id: u64) -> bool {
    let Some(reply) = message.get("reply_to_message") else {
        return false;
    };
    if is_forum_service_reply(reply) {
        return false;
    }
    positive_u64(&reply["from"]["id"]) == Some(bot_id)
}

/// Returns the parent Telegram `message_id` when replying to a non-service message (`> 0`, excluding forum creation stubs).
pub(crate) fn reply_to_message_id(message: &Value) -> Option<i64> {
    let reply = message.get("reply_to_message")?;
    if is_forum_service_reply(reply) {
        return None;
    }
    reply["message_id"].as_i64().filter(|id| *id > 0)
}

fn is_forum_service_reply(reply: &Value) -> bool {
    reply.get("forum_topic_created").is_some()
        && reply["text"].as_str().is_none()
        && reply["caption"].as_str().is_none()
}

/// Formats untrusted quoted context when the user replied to an earlier message (ignoring forum creation stubs).
pub(crate) fn reply_context_prefix(message: &Value, bot_id: u64) -> Option<String> {
    let reply = message.get("reply_to_message")?;
    if is_forum_service_reply(reply) {
        return None;
    }
    let speaker = match positive_u64(&reply["from"]["id"]) {
        Some(id) if id == bot_id => "bot".to_owned(),
        Some(id) => match sender_name(&reply["from"]) {
            Some(name) => format!("{name} (telegram:{id})"),
            None => format!("telegram:{id}"),
        },
        None => "message".to_owned(),
    };
    let quoted = message
        .get("quote")
        .and_then(|q| q["text"].as_str())
        .or_else(|| reply["text"].as_str())
        .or_else(|| reply["caption"].as_str())
        .map(|s| one_line(s, MAX_QUOTE_CHARS))
        .filter(|s| !s.is_empty());
    let content = match quoted {
        Some(text) => text,
        None if !uploads(reply).is_empty() => "a file".to_owned(),
        None => return None,
    };
    Some(format!("[Replying to {speaker}: \"{content}\"]"))
}

fn valid_file_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_FILE_ID_LEN
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// A copy of an uploaded picture that is small enough to show to the model.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Picture {
    pub file_id: String,
    pub reduced: bool,
    pub original: Option<(u32, u32)>,
}

/// One file attached to a Telegram message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Upload {
    pub file_id: String,
    pub kind: &'static str,
    pub name: Option<String>,
    pub size: Option<u64>,
    pub picture: Option<Picture>,
}

impl Upload {
    pub(crate) fn reference(&self, alias: &str) -> String {
        format!("telegram:{alias}/{}", self.file_id)
    }

    pub(crate) fn label(&self, alias: &str, shown: Option<&Shown>) -> String {
        let (name, reference) = (self.name.as_deref(), self.reference(alias));
        file_label(name, Some(self.kind), self.size, &reference, shown)
    }
}

fn dimensions(file: &Value) -> Option<(u32, u32)> {
    let side = |key: &str| file[key].as_u64().and_then(|n| u32::try_from(n).ok());
    side("width").zip(side("height"))
}

fn showable(file: &Value) -> bool {
    file["file_size"]
        .as_u64()
        .is_none_or(|size| size <= MAX_IMAGE_BYTES as u64)
        && dimensions(file).is_none_or(|(w, h)| w <= MAX_IMAGE_PX && h <= MAX_IMAGE_PX)
}

/// Telegram lists a photo as copies of growing size, each with its own file ID.
fn photo(sizes: &[Value]) -> Option<Upload> {
    let area = |size: &&Value| {
        let (w, h) = dimensions(size).unwrap_or_default();
        (u64::from(w) * u64::from(h), size["file_size"].as_u64())
    };
    let sizes = || {
        let known = |size: &&Value| size["file_id"].as_str().is_some_and(valid_file_id);
        sizes.iter().filter(known)
    };
    let largest = sizes().max_by_key(area)?;
    let shown = sizes().filter(|size| showable(size)).max_by_key(area);
    let id = |size: &Value| size["file_id"].as_str().unwrap_or_default().to_owned();
    Some(Upload {
        file_id: id(largest),
        kind: "photo",
        name: None,
        size: largest["file_size"].as_u64(),
        picture: shown.map(|size| Picture {
            file_id: id(size),
            reduced: size["file_id"] != largest["file_id"],
            original: dimensions(largest),
        }),
    })
}

/// Files of a message and of the album parts joined to it.
pub(crate) fn uploads(message: &Value) -> Vec<Upload> {
    let mut found = Vec::new();
    if let Some(sizes) = message["photo"].as_array() {
        found.extend(photo(sizes));
    }
    for kind in [
        "document",
        "audio",
        "voice",
        "video",
        "animation",
        "video_note",
        "sticker",
    ] {
        let file = &message[kind];
        let Some(file_id) = file["file_id"].as_str().filter(|id| valid_file_id(id)) else {
            continue;
        };
        // Telegram repeats an animation as a document for old clients.
        if kind == "document" && message["animation"].is_object() {
            continue;
        }
        let image = matches!(
            file["mime_type"].as_str(),
            Some("image/png" | "image/jpeg" | "image/webp" | "image/gif")
        );
        found.push(Upload {
            file_id: file_id.to_owned(),
            kind,
            name: file["file_name"].as_str().map(str::to_owned),
            size: file["file_size"].as_u64(),
            picture: (image && showable(file)).then(|| Picture {
                file_id: file_id.to_owned(),
                reduced: false,
                original: None,
            }),
        });
    }
    for part in message["album"].as_array().into_iter().flatten() {
        found.extend(uploads(part));
    }
    found
}

fn album_of(update: &Value) -> Option<(&Value, &Value)> {
    let message = &update["message"];
    message["media_group_id"]
        .is_string()
        .then_some((&message["chat"]["id"], &message["media_group_id"]))
}

/// The rest of an album may still be on its way when a batch ends with a part of one.
pub(crate) fn ends_in_album(updates: &[Value]) -> bool {
    updates.last().is_some_and(|last| album_of(last).is_some())
}

/// Telegram delivers an album as separate messages. They become one, at the place and update ID of the last part,
/// so everything before it is handled first and the offset never passes an unhandled update.
pub(crate) fn join_albums(updates: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(updates.len());
    for update in updates {
        let begun = album_of(&update)
            .and_then(|album| out.iter().position(|seen| album_of(seen) == Some(album)));
        let Some(at) = begun else {
            out.push(update);
            continue;
        };
        let mut whole = out.remove(at);
        whole["update_id"] = update["update_id"].clone();
        let part = &update["message"];
        let message = &mut whole["message"];
        for key in ["caption", "caption_entities"] {
            if message.get(key).is_none() && part.get(key).is_some() {
                message[key] = part[key].clone();
            }
        }
        match message["album"].as_array_mut() {
            Some(parts) => parts.push(part.clone()),
            None => message["album"] = Value::Array(vec![part.clone()]),
        }
        out.push(whole);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn utf16_entities_detect_mentions_and_commands_even_after_emojis() {
        // "😀 " is 3 UTF-16 units (2 for surrogate pair + 1 space); "@example_bot" is 12 units.
        let text = "😀 @Example_Bot check status";
        let entities = json!([{"type": "mention", "offset": 3, "length": 12}]);
        assert!(mentions_bot(text, Some(&entities), "example_bot"));
        assert!(!mentions_bot(text, Some(&entities), "other_bot"));

        let cmd = "/status@example_bot now";
        let cmd_entities = json!([{"type": "bot_command", "offset": 0, "length": 19}]);
        assert!(mentions_bot(cmd, Some(&cmd_entities), "example_bot"));
        assert!(!mentions_bot("@example_bot_extra hi", None, "example_bot"));
    }

    #[test]
    fn strips_bot_mentions_and_command_targets_cleanly() {
        assert_eq!(
            strip_bot_mention("@example_bot 안녕하세요", "example_bot"),
            "안녕하세요"
        );
        assert_eq!(
            strip_bot_mention("@EXAMPLE_BOT  질문", "example_bot"),
            "질문"
        );
        assert_eq!(
            strip_bot_mention("/summary@example_bot 오늘 요약", "example_bot"),
            "/summary 오늘 요약"
        );
        assert_eq!(
            strip_bot_mention("@example_bot_2 keep me", "example_bot"),
            "@example_bot_2 keep me"
        );
        assert_eq!(strip_bot_mention("@example_bot", "example_bot"), "");
    }

    #[test]
    fn extracts_quoted_reply_context_and_ignores_forum_topic_stubs() {
        let normal_reply = json!({
            "reply_to_message": {
                "from": {"id": 999},
                "text": "Ticket #210 draft\nline 2"
            }
        });
        assert_eq!(
            reply_context_prefix(&normal_reply, 999).as_deref(),
            Some("[Replying to bot: \"Ticket #210 draft line 2\"]")
        );
        let partial_quote = json!({
            "quote": {"text": "only this part"},
            "reply_to_message": {"from": {"id": 555}, "text": "whole long message"}
        });
        assert_eq!(
            reply_context_prefix(&partial_quote, 999).as_deref(),
            Some("[Replying to telegram:555: \"only this part\"]")
        );
        let named = json!({
            "reply_to_message": {"from": {"id": 555, "first_name": "Sam", "last_name": "Lee]"}, "text": "ship it?"}
        });
        assert_eq!(
            reply_context_prefix(&named, 999).as_deref(),
            Some("[Replying to Sam Lee (telegram:555): \"ship it?\"]")
        );
        let forum_stub = json!({
            "is_topic_message": true,
            "message_thread_id": 77,
            "reply_to_message": {"message_id": 77, "from": {"id": 999}, "forum_topic_created": {"name": "General"}}
        });
        assert!(!replies_to_bot(&forum_stub, 999));
        assert_eq!(reply_context_prefix(&forum_stub, 999), None);
        assert_eq!(reply_to_message_id(&forum_stub), None);
        assert_eq!(forum_topic_id(&forum_stub), Some(77));
        assert_eq!(forum_topic_id(&json!({"message_thread_id": 77})), None);
    }

    #[test]
    fn reply_to_message_id_extracts_positive_non_forum_ids_only() {
        assert_eq!(reply_to_message_id(&json!({"message_id": 10})), None);
        assert_eq!(
            reply_to_message_id(&json!({
                "message_id": 11,
                "reply_to_message": {"message_id": 9, "from": {"id": 999}, "text": "draft"}
            })),
            Some(9)
        );
        assert_eq!(
            reply_to_message_id(&json!({
                "message_id": 12,
                "reply_to_message": {"message_id": 42, "from": {"id": 555}, "photo": [{"file_id": "p1"}]}
            })),
            Some(42)
        );
        for invalid in [
            json!({"reply_to_message": {"message_id": 0, "text": "zero"}}),
            json!({"reply_to_message": {"message_id": -5, "text": "neg"}}),
            json!({"reply_to_message": {"message_id": "9", "text": "str"}}),
            json!({"reply_to_message": {"text": "missing"}}),
            json!({"reply_to_message": {"message_id": 77, "forum_topic_created": {"name": "Topic"}}}),
        ] {
            assert_eq!(reply_to_message_id(&invalid), None, "{invalid}");
        }
    }

    #[test]
    fn uploads_carry_a_reference_and_the_largest_copy_that_can_be_shown() {
        let message = json!({
            "document": {"file_id": "DOC_1", "file_name": "report.pdf", "mime_type": "application/pdf", "file_size": 45_200},
            "photo": [
                {"file_id": "small", "width": 90, "height": 90, "file_size": 1_000},
                {"file_id": "large", "width": 1280, "height": 720, "file_size": 85_000},
                {"file_id": "huge", "width": 5_000, "height": 3_000, "file_size": 900_000}
            ],
            "voice": {"file_id": "bad/../id"},
            "album": [{"document": {"file_id": "PIC_2", "file_name": "scan.png", "mime_type": "image/png", "file_size": 9}}]
        });
        let found = uploads(&message);
        let shown: Vec<_> = found
            .iter()
            .map(|u| {
                let picture = u.picture.as_ref().map(|p| (p.file_id.as_str(), p.reduced));
                (u.reference("ops"), u.kind, picture)
            })
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "telegram:ops/huge".to_owned(),
                    "photo",
                    Some(("large", true))
                ),
                ("telegram:ops/DOC_1".to_owned(), "document", None),
                (
                    "telegram:ops/PIC_2".to_owned(),
                    "document",
                    Some(("PIC_2", false))
                ),
            ]
        );
        assert_eq!(
            found[1].label("ops", None),
            "[Attachment: report.pdf · document · 45 KB · ref telegram:ops/DOC_1]"
        );
        let gif = json!({"animation": {"file_id": "A1"}, "document": {"file_id": "A1"}});
        assert_eq!(uploads(&gif).len(), 1);
    }

    #[test]
    fn album_parts_become_one_message_where_the_last_part_arrived() {
        let part = |id: i64, chat: i64, album: &str| {
            json!({"update_id": id, "message": {"message_id": id, "chat": {"id": chat}, "media_group_id": album,
                "photo": [{"file_id": format!("P{id}"), "width": 1, "height": 1}]}})
        };
        let mut second = part(3, 7, "g1");
        second["message"]["caption"] = json!("sum these");
        let text =
            json!({"update_id": 2, "message": {"message_id": 2, "chat": {"id": 7}, "text": "hi"}});
        let batch = vec![
            part(1, 7, "g1"),
            text,
            second,
            part(4, 8, "g1"),
            part(5, 7, "g1"),
        ];
        assert!(ends_in_album(&batch));
        let joined = join_albums(batch);
        let ids: Vec<i64> = joined
            .iter()
            .map(|u| u["update_id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, [2, 4, 5]);
        let album = &joined[2]["message"];
        assert_eq!(
            (&album["message_id"], &album["caption"]),
            (&json!(1), &json!("sum these"))
        );
        let files: Vec<String> = uploads(album).into_iter().map(|u| u.file_id).collect();
        assert_eq!(files, ["P1", "P3", "P5"]);
        assert!(!ends_in_album(&joined[..1]));
    }
}
