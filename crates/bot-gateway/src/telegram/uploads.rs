//! Files of a Telegram message, the copies a picture comes in, and albums, which arrive as separate messages.
use crate::{
    chat::{Shown, file_label},
    image::MAX_IMAGE_PX,
};
use bot_core::media::MAX_IMAGE_BYTES;
use serde_json::{Value, json};

const MAX_FILE_ID_LEN: usize = 200;

fn valid_file_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_FILE_ID_LEN
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// An uploaded picture the model can be shown.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Picture {
    /// Largest first, never empty.
    pub copies: Vec<PictureCopy>,
    pub original: Option<(u32, u32)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PictureCopy {
    pub file_id: String,
    pub bytes: Option<u64>,
    pub reduced: bool,
}

impl Picture {
    /// The largest copy that fits `room` bytes in base64, or else the smallest one.
    pub(crate) fn fitting(&self, room: usize) -> &PictureCopy {
        let fits = |copy: &&PictureCopy| copy.bytes.is_none_or(|b| b * 4 / 3 <= room as u64);
        let found = self.copies.iter().find(fits);
        found.unwrap_or(&self.copies[self.copies.len() - 1])
    }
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
    let mut shown: Vec<&Value> = sizes().filter(|size| showable(size)).collect();
    shown.sort_by_key(|size| std::cmp::Reverse(area(size)));
    let id = |size: &Value| size["file_id"].as_str().unwrap_or_default().to_owned();
    Some(Upload {
        file_id: id(largest),
        kind: "photo",
        name: None,
        size: largest["file_size"].as_u64(),
        picture: (!shown.is_empty()).then(|| Picture {
            copies: shown
                .iter()
                .map(|size| PictureCopy {
                    file_id: id(size),
                    bytes: size["file_size"].as_u64(),
                    reduced: size["file_id"] != largest["file_id"],
                })
                .collect(),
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
                copies: vec![PictureCopy {
                    file_id: file_id.to_owned(),
                    bytes: file["file_size"].as_u64(),
                    reduced: false,
                }],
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

/// Set on a joined album: the update ID of its first part.
const FIRST_PART: &str = "first_part";

pub(crate) fn first_update_id(update: &Value) -> Option<i64> {
    let first = update.get(FIRST_PART).unwrap_or(&update["update_id"]);
    first.as_i64()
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
        whole[FIRST_PART] = json!(first_update_id(&whole));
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
                let picture = u.picture.as_ref().map(|p| &p.copies[0]);
                let picture = picture.map(|p| (p.file_id.as_str(), p.reduced));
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
        let photo = found[0].picture.as_ref().unwrap();
        for (room, copy) in [(200_000, "large"), (90_000, "small"), (10, "small")] {
            assert_eq!(photo.fitting(room).file_id, copy);
        }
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
        let begun: Vec<_> = joined.iter().filter_map(first_update_id).collect();
        assert_eq!(begun, [2, 4, 1]);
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
