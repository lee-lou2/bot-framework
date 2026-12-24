//! Pictures a tool hands to the person: accepted kinds, limits, and the fixed lines that stand in for them in text.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::fmt;

/// Largest picture, decoded.
pub const MAX_BYTES: usize = 700 * 1024;
/// Pictures one call may hand over.
pub const MAX_PER_CALL: usize = 4;
/// Pictures one root run may hand over, its delegated children's included.
pub const MAX_PER_RUN: usize = 8;
/// Longest text, in UTF-16 units, that a chat shows as a picture's caption (Telegram's limit is 1,024, with room to
/// spare); longer text goes in its own reply so each part is sent, and retried, on its own.
pub const MAX_CAPTION_UTF16: usize = 950;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PictureKind {
    Jpeg,
    Png,
    Webp,
    Gif,
}

impl PictureKind {
    pub fn mime(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
            Self::Webp => "image/webp",
            Self::Gif => "image/gif",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Webp => "webp",
            Self::Gif => "gif",
        }
    }

    pub fn from_mime(mime: &str) -> Option<Self> {
        match mime {
            "image/jpeg" => Some(Self::Jpeg),
            "image/png" => Some(Self::Png),
            "image/webp" => Some(Self::Webp),
            "image/gif" => Some(Self::Gif),
            _ => None,
        }
    }

    /// Told apart by the leading bytes, never by what the sender claims.
    pub fn sniff(data: &[u8]) -> Option<Self> {
        if data.starts_with(&[0xff, 0xd8, 0xff]) {
            Some(Self::Jpeg)
        } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
            Some(Self::Webp)
        } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
            Some(Self::Gif)
        } else {
            None
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct Picture {
    pub kind: PictureKind,
    pub data: Vec<u8>,
}

/// Bytes stay out of logs and test failures.
impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Picture({:?}, {} bytes)", self.kind, self.data.len())
    }
}

/// The attachment entry a reply carries for picture `number`; the file name is the host's, never the tool's.
pub fn attachment(number: usize, picture: &Picture) -> Value {
    json!({
        "name": format!("picture-{number}.{}", picture.kind.extension()),
        "type": picture.kind.mime(),
        "data": STANDARD.encode(&picture.data),
    })
}

/// Where the store put a call's pictures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Held {
    /// Number of the first picture kept, counting across the root run.
    pub first: u32,
    /// How many were kept, in order; the rest are over the run's limit.
    pub kept: u32,
    /// Whether the root run's answer can carry pictures (a chat reply, not CLI, HTTP, or another destination).
    pub shown: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Dropped {
    TooLarge,
    NotPicture,
    CallLimit,
    RunLimit,
}

impl Dropped {
    fn why(self) -> &'static str {
        match self {
            Self::TooLarge => "larger than 700 KiB",
            Self::NotPicture => "not a JPEG, PNG, WebP or GIF image",
            Self::CallLimit => "a call can send at most 4",
            Self::RunLimit => "a reply can carry at most 8",
        }
    }
}

/// The line the model reads in place of a picture it was handed.
pub fn kept_line(number: u32, shown: bool) -> String {
    if shown {
        format!("[picture {number} goes to the person with your reply]")
    } else {
        format!("[picture {number} stays behind: only chat replies carry pictures]")
    }
}

/// The line the model reads when `count` pictures were left out.
pub fn dropped_line(why: Dropped, count: usize) -> String {
    match count {
        1 => format!("[a picture was left out: {}]", why.why()),
        _ => format!("[{count} pictures were left out: {}]", why.why()),
    }
}

/// Appended to a CLI or HTTP answer, which cannot carry its pictures.
pub fn answer_note(count: usize) -> String {
    match count {
        1 => "[1 picture was made; pictures are only sent with chat replies]".to_owned(),
        _ => format!("[{count} pictures were made; pictures are only sent with chat replies]"),
    }
}

/// Appended to a reply bound for another destination, whose approval card cannot show pictures.
pub fn unsent_note(count: usize) -> String {
    match count {
        1 => "[1 picture was not sent: pictures cannot go to another destination]".to_owned(),
        _ => format!("[{count} pictures were not sent: pictures cannot go to another destination]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_is_told_by_its_leading_bytes_and_nothing_else_passes() {
        for (bytes, kind) in [
            (&b"\xff\xd8\xff\xe0rest"[..], PictureKind::Jpeg),
            (b"\x89PNG\r\n\x1a\nrest", PictureKind::Png),
            (b"RIFF\0\0\0\0WEBPrest", PictureKind::Webp),
            (b"GIF87arest", PictureKind::Gif),
            (b"GIF89arest", PictureKind::Gif),
        ] {
            assert_eq!(PictureKind::sniff(bytes), Some(kind), "{kind:?}");
            assert_eq!(PictureKind::from_mime(kind.mime()), Some(kind));
        }
        for bytes in [
            &b""[..],
            b"\xff\xd8",
            b"\x89PNG",
            b"RIFF\0\0\0\0WAVE",
            b"RIFF\0\0\0\0WEB",
            b"GIF88a",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
            b"%PDF-1.7",
        ] {
            assert_eq!(PictureKind::sniff(bytes), None, "{bytes:?}");
        }
        assert_eq!(PictureKind::from_mime("image/svg+xml"), None);
    }

    #[test]
    fn lines_name_the_picture_or_say_why_it_was_left_out() {
        assert_eq!(
            kept_line(1, true),
            "[picture 1 goes to the person with your reply]"
        );
        assert_eq!(
            kept_line(2, false),
            "[picture 2 stays behind: only chat replies carry pictures]"
        );
        assert_eq!(
            dropped_line(Dropped::TooLarge, 1),
            "[a picture was left out: larger than 700 KiB]"
        );
        assert_eq!(
            dropped_line(Dropped::RunLimit, 3),
            "[3 pictures were left out: a reply can carry at most 8]"
        );
        assert!(answer_note(1).starts_with("[1 picture was made"));
        assert!(answer_note(2).starts_with("[2 pictures were made"));
        assert!(unsent_note(1).starts_with("[1 picture was not sent"));
        assert!(unsent_note(3).starts_with("[3 pictures were not sent"));
    }

    #[test]
    fn a_reply_attachment_is_named_by_the_host() {
        let picture = Picture {
            kind: PictureKind::Jpeg,
            data: b"\xff\xd8\xff".to_vec(),
        };
        assert_eq!(
            attachment(2, &picture),
            json!({"name": "picture-2.jpg", "type": "image/jpeg", "data": "/9j/"})
        );
    }

    #[test]
    fn debug_output_never_carries_the_bytes() {
        let shown = format!(
            "{:?}",
            Picture {
                kind: PictureKind::Png,
                data: vec![7; 9]
            }
        );
        assert_eq!(shown, "Picture(Png, 9 bytes)");
    }
}
