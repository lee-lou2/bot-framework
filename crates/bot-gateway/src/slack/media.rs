//! Bounded Slack inbound image fetcher validating host pinning, byte size, pixel dimensions, and magic bytes.
use super::{
    SlackGateway,
    api::{Body, Raw},
    frame::{FileRef, parse_file_ref},
};
use crate::chat::Shown;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use bot_core::media::{ImagePart, MAX_IMAGE_BYTES, MAX_IMAGES_PER_TURN};
use std::{collections::HashMap, time::Duration};

/// Maximum width or height accepted before falling back to Slack-generated thumbnails.
pub(super) const MAX_IMAGE_PX: u32 = 4000;
const PER_FILE_TIMEOUT: Duration = Duration::from_millis(1800);
/// JSON framing overhead reserved per serialized `ImagePart` entry in `body.images`.
const IMAGE_JSON_OVERHEAD: usize = 64;

fn is_direct_mime(mime: &str) -> bool {
    matches!(
        mime.trim().to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/gif" | "image/webp"
    )
}

fn is_direct_filetype(ft: &str) -> bool {
    matches!(
        ft.trim().to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp"
    )
}

fn is_thumb_convertible(file: &FileRef) -> bool {
    file.mimetype.as_deref().is_some_and(|m| {
        matches!(
            m.trim().to_ascii_lowercase().as_str(),
            "image/heic" | "image/heif"
        )
    }) || file
        .filetype
        .as_deref()
        .is_some_and(|ft| matches!(ft.trim().to_ascii_lowercase().as_str(), "heic" | "heif"))
}

pub(super) fn is_image_candidate(file: &FileRef) -> bool {
    if file.is_external || file.mode.as_deref() == Some("external") {
        return false;
    }
    if file.mimetype.as_deref().is_some_and(is_direct_mime) || is_thumb_convertible(file) {
        return true;
    }
    let generic_mime = file
        .mimetype
        .as_deref()
        .is_none_or(|m| m.is_empty() || m.eq_ignore_ascii_case("application/octet-stream"));
    generic_mime && file.filetype.as_deref().is_some_and(is_direct_filetype)
}

/// The original, when its format, size, and dimensions qualify.
fn original_url(file: &FileRef) -> Option<&str> {
    let allowed = !is_thumb_convertible(file)
        && file.size.is_none_or(|s| s <= MAX_IMAGE_BYTES as u64)
        && file.original_w.is_none_or(|w| w <= MAX_IMAGE_PX)
        && file.original_h.is_none_or(|h| h <= MAX_IMAGE_PX);
    file.url_private_download
        .as_deref()
        .or(file.url_private.as_deref())
        .filter(|_| allowed)
}

/// Download URLs in preference order: the original, then thumbnails from large to small.
pub(super) fn candidate_urls(file: &FileRef) -> Vec<&str> {
    let mut urls: Vec<&str> = original_url(file).into_iter().collect();
    for thumb in &file.thumbs {
        let s = thumb.as_str();
        if !urls.contains(&s) {
            urls.push(s);
        }
    }
    urls
}

pub(super) fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[0..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Parses `(width, height)` from PNG, GIF, WebP, or JPEG headers without external decoding libraries.
pub(super) fn image_dimensions(mime: &str, bytes: &[u8]) -> Option<(u32, u32)> {
    match mime {
        "image/png" => {
            if bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
                return None;
            }
            let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            Some((w, h))
        }
        "image/gif" => {
            if bytes.len() < 10 {
                return None;
            }
            let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
            let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
            Some((w, h))
        }
        "image/webp" => webp_dimensions(bytes),
        "image/jpeg" => jpeg_dimensions(bytes),
        _ => None,
    }
}

fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 30 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    match &bytes[12..16] {
        b"VP8X" => {
            let w = 1
                + (u32::from(bytes[24])
                    | (u32::from(bytes[25]) << 8)
                    | (u32::from(bytes[26]) << 16));
            let h = 1
                + (u32::from(bytes[27])
                    | (u32::from(bytes[28]) << 8)
                    | (u32::from(bytes[29]) << 16));
            Some((w, h))
        }
        b"VP8L" => {
            if bytes[20] != 0x2F {
                return None;
            }
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            Some((w, h))
        }
        b"VP8 " => {
            if bytes[23..26] != [0x9D, 0x01, 0x2A] {
                return None;
            }
            let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
            let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
            Some((w, h))
        }
        _ => None,
    }
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 3 < bytes.len() {
        while i < bytes.len() && bytes[i] != 0xFF {
            i += 1;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let len = usize::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
        if len < 2 || i + len > bytes.len() {
            break;
        }
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && len >= 7 {
            let h = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
            let w = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
            return Some((w, h));
        }
        i += len;
    }
    None
}

/// Images ready for the model and how each file was shown, by file ID.
#[derive(Default)]
pub(super) struct Images {
    pub parts: Vec<ImagePart>,
    pub shown: HashMap<String, Shown>,
}

impl SlackGateway {
    /// Files that may be images, completed through `files.info` when the event left out their details.
    async fn image_files(&self, token: &str, files: &[FileRef]) -> Vec<FileRef> {
        let asked = files.iter().map(|file| async move {
            if is_image_candidate(file) && !candidate_urls(file).is_empty() {
                return Some(file.clone());
            }
            let undescribed = file.mimetype.is_none() && file.filetype.is_none();
            if file.is_external
                || file.mode.as_deref() == Some("external")
                || !(undescribed || is_image_candidate(file))
            {
                return None;
            }
            let form = vec![("file", file.id.clone())];
            let reply = self
                .creds
                .call_passive("files.info", token, Body::Form(form))
                .await;
            let Raw::Ok(reply) = reply else {
                return None;
            };
            parse_file_ref(&reply["file"])
                .filter(|file| is_image_candidate(file) && !candidate_urls(file).is_empty())
        });
        futures_util::future::join_all(asked)
            .await
            .into_iter()
            .flatten()
            .take(MAX_IMAGES_PER_TURN)
            .collect()
    }

    /// Downloads up to `MAX_IMAGES_PER_TURN` images side by side and keeps those that fit `room` bytes of JSON.
    pub(super) async fn load_images(&self, token: &str, files: &[FileRef], room: usize) -> Images {
        let files = self.image_files(token, files).await;
        let loaded =
            futures_util::future::join_all(files.iter().map(|f| self.download_image(token, f)))
                .await;
        let (mut images, mut used) = (Images::default(), 0usize);
        for (file, loaded) in files.iter().zip(loaded) {
            let Some((part, reduced)) = loaded else {
                continue;
            };
            let bytes = part.data.len() + part.media_type.len() + IMAGE_JSON_OVERHEAD;
            if used + bytes > room {
                tracing::warn!(
                    room,
                    "leaving out a Slack image that would exceed gateway.limits.body_bytes"
                );
                continue;
            }
            used += bytes;
            images.parts.push(part);
            let shown = Shown {
                number: images.parts.len(),
                reduced,
                original: file.original_w.zip(file.original_h),
            };
            images.shown.insert(file.id.clone(), shown);
        }
        images
    }

    /// The best copy that passes every check, and whether it is smaller than the original.
    async fn download_image(&self, token: &str, file: &FileRef) -> Option<(ImagePart, bool)> {
        for url in candidate_urls(file) {
            let Some(bytes) = self
                .api
                .get_file_bytes(url, token, MAX_IMAGE_BYTES, PER_FILE_TIMEOUT)
                .await
            else {
                continue;
            };
            let Some(mime) = sniff_mime(&bytes) else {
                continue;
            };
            let Some((w, h)) = image_dimensions(mime, &bytes) else {
                continue;
            };
            if w == 0 || h == 0 || w > MAX_IMAGE_PX || h > MAX_IMAGE_PX {
                continue;
            }
            if let Ok(part) = ImagePart::validated(mime, &B64.encode(&bytes)) {
                return Some((part, original_url(file) != Some(url)));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
