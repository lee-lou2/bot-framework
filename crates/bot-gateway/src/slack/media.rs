//! Picks, downloads, and labels the images of a Slack request within host, size, and count limits.
use super::{
    SlackGateway,
    api::{Body, Raw},
    frame::{FileRef, parse_file_ref},
};
use crate::{
    chat::Shown,
    image::{MAX_IMAGE_PX, checked},
};
use bot_core::media::{ImagePart, MAX_IMAGE_BYTES, MAX_IMAGES_PER_TURN};
use std::{collections::HashMap, time::Duration};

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
            if let Some(part) = checked(&bytes) {
                return Some((part, original_url(file) != Some(url)));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
