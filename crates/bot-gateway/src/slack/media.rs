//! Bounded Slack inbound image fetcher validating host pinning, byte size, pixel dimensions, and magic bytes.
use super::{
    SlackGateway,
    api::{Body, Raw},
    frame::{FileRef, parse_file_ref, parse_file_refs},
    socket::Installation,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use bot_core::media::{ImagePart, MAX_IMAGE_BYTES, MAX_IMAGES_PER_TURN};
use serde_json::Value;
use std::{
    cmp::Ordering,
    time::{Duration, Instant},
};

/// Maximum width or height accepted before falling back to Slack-generated thumbnails.
pub(super) const MAX_IMAGE_PX: u32 = 4000;
/// Overall budget staying inside Slack Socket Mode's 3-second ack deadline.
const FETCH_BUDGET: Duration = Duration::from_millis(2400);
const PER_FILE_TIMEOUT: Duration = Duration::from_millis(1800);
/// Maximum prior thread messages inspected before the bot's own previous reply.
const MAX_THREAD_LOOKBACK: usize = 10;
/// Maximum `conversations.replies` pages traversed for long threads within `FETCH_BUDGET`.
const MAX_REPLY_PAGES: usize = 5;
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

/// Returns candidate download URLs in preference order: original first when format/size/dimensions qualify, then thumbnails.
pub(super) fn candidate_urls(file: &FileRef) -> Vec<&str> {
    let mut urls = Vec::new();
    let allow_original = !is_thumb_convertible(file)
        && file.size.is_none_or(|s| s <= MAX_IMAGE_BYTES as u64)
        && file.original_w.is_none_or(|w| w <= MAX_IMAGE_PX)
        && file.original_h.is_none_or(|h| h <= MAX_IMAGE_PX);
    if allow_original
        && let Some(url) = file
            .url_private_download
            .as_deref()
            .or(file.url_private.as_deref())
    {
        urls.push(url);
    }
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

fn parse_ts(ts: &str) -> Option<(u64, u64)> {
    let (secs, micros) = ts.split_once('.')?;
    Some((secs.parse().ok()?, micros.parse().ok()?))
}

fn compare_ts(a: &str, b: &str) -> Ordering {
    match (parse_ts(a), parse_ts(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        _ => a.cmp(b),
    }
}

/// Picks up to `MAX_IMAGES_PER_TURN` recent image files from `current_ts` and preceding unmentioned thread messages
/// back to the bot's own previous reply (in chronological order).
pub(super) fn select_thread_images(
    messages: &[Value],
    current_ts: &str,
    bot_user: &str,
) -> Vec<FileRef> {
    let mut eligible: Vec<&Value> = messages
        .iter()
        .filter(|m| {
            m["ts"]
                .as_str()
                .is_some_and(|ts| compare_ts(ts, current_ts) != Ordering::Greater)
        })
        .collect();
    eligible.sort_by(|a, b| {
        compare_ts(
            a["ts"].as_str().unwrap_or_default(),
            b["ts"].as_str().unwrap_or_default(),
        )
    });
    let mut collected_rev: Vec<FileRef> = Vec::new();
    let mut prior_checked = 0usize;
    for msg in eligible.into_iter().rev() {
        let ts = msg["ts"].as_str().unwrap_or_default();
        if ts != current_ts {
            if msg["user"].as_str() == Some(bot_user) || prior_checked >= MAX_THREAD_LOOKBACK {
                break;
            }
            prior_checked += 1;
        }
        let mut refs: Vec<FileRef> = parse_file_refs(msg)
            .into_iter()
            .filter(is_image_candidate)
            .collect();
        refs.reverse();
        collected_rev.extend(refs);
        if collected_rev.len() >= MAX_IMAGES_PER_TURN {
            collected_rev.truncate(MAX_IMAGES_PER_TURN);
            break;
        }
    }
    collected_rev.reverse();
    collected_rev
}

impl SlackGateway {
    /// Best-effort bounded download of Slack image attachments for inline multimodal input.
    /// Never fails or delays admission past `FETCH_BUDGET`, and trims images to fit `max_body_bytes`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn resolve_inline_images(
        &self,
        install: &Installation,
        channel: &str,
        ts: &str,
        raw_thread_ts: Option<&str>,
        file_refs: &[FileRef],
        file_ids: &[String],
        max_body_bytes: usize,
        base_body_len: usize,
    ) -> Vec<ImagePart> {
        if max_body_bytes <= base_body_len.saturating_add(128) {
            return Vec::new();
        }
        let has_current_files = !file_refs.is_empty() || !file_ids.is_empty();
        if !has_current_files && raw_thread_ts.is_none() {
            return Vec::new();
        }
        let deadline = Instant::now() + FETCH_BUDGET;
        let fut = self.resolve_inline_images_inner(
            install,
            channel,
            ts,
            raw_thread_ts,
            file_refs,
            file_ids,
            max_body_bytes,
            base_body_len,
            deadline,
        );
        match tokio::time::timeout(FETCH_BUDGET, fut).await {
            Ok(images) => images,
            Err(_) => {
                tracing::warn!(
                    workspace = %install.alias,
                    "timed out fetching Slack inline images — admitting message text without images"
                );
                Vec::new()
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn resolve_inline_images_inner(
        &self,
        install: &Installation,
        channel: &str,
        ts: &str,
        raw_thread_ts: Option<&str>,
        file_refs: &[FileRef],
        file_ids: &[String],
        max_body_bytes: usize,
        base_body_len: usize,
        deadline: Instant,
    ) -> Vec<ImagePart> {
        let mut candidates: Vec<FileRef> = file_refs
            .iter()
            .filter(|f| is_image_candidate(f) && !candidate_urls(f).is_empty())
            .take(MAX_IMAGES_PER_TURN)
            .cloned()
            .collect();
        // Collect file IDs arriving without URLs/metadata (e.g. minimal event stubs) for `files.info` fallback.
        let mut metadata_missing_ids: Vec<&str> = file_refs
            .iter()
            .filter(|f| {
                !f.is_external
                    && f.mode.as_deref() != Some("external")
                    && candidate_urls(f).is_empty()
                    && (is_image_candidate(f) || (f.mimetype.is_none() && f.filetype.is_none()))
            })
            .map(|f| f.id.as_str())
            .collect();
        for id in file_ids {
            if !file_refs.iter().any(|f| f.id == *id)
                && !metadata_missing_ids.contains(&id.as_str())
            {
                metadata_missing_ids.push(id.as_str());
            }
        }
        let needs_token =
            !candidates.is_empty() || !metadata_missing_ids.is_empty() || raw_thread_ts.is_some();
        if !needs_token {
            return Vec::new();
        }
        let Some(token) = self.creds.bot_token(&install.profile, &install.alias).await else {
            return Vec::new();
        };
        if candidates.len() < MAX_IMAGES_PER_TURN && !metadata_missing_ids.is_empty() {
            for id in metadata_missing_ids
                .into_iter()
                .take(MAX_IMAGES_PER_TURN - candidates.len())
            {
                if deadline.checked_duration_since(Instant::now()).is_none() {
                    break;
                }
                if let Raw::Ok(reply) = self
                    .creds
                    .call_passive(
                        "files.info",
                        &token,
                        Body::Form(vec![("file", id.to_owned())]),
                    )
                    .await
                    && let Some(parsed) = parse_file_ref(&reply["file"])
                    && is_image_candidate(&parsed)
                    && !candidate_urls(&parsed).is_empty()
                {
                    candidates.push(parsed);
                }
            }
        }
        if candidates.is_empty()
            && let Some(root) = raw_thread_ts
        {
            // `conversations.replies` returns oldest-first; paginate to reach the tail right before `ts`.
            let mut all_messages: Vec<Value> = Vec::new();
            let mut cursor: Option<String> = None;
            for _ in 0..MAX_REPLY_PAGES {
                if deadline.checked_duration_since(Instant::now()).is_none() {
                    break;
                }
                let mut form = vec![
                    ("channel", channel.to_owned()),
                    ("ts", root.to_owned()),
                    ("latest", ts.to_owned()),
                    ("inclusive", "true".to_owned()),
                    ("limit", "100".to_owned()),
                ];
                if let Some(ref c) = cursor {
                    form.push(("cursor", c.clone()));
                }
                let Raw::Ok(reply) = self
                    .creds
                    .call_passive("conversations.replies", &token, Body::Form(form))
                    .await
                else {
                    break;
                };
                if let Some(page) = reply["messages"].as_array() {
                    all_messages.extend(page.iter().cloned());
                }
                let next = reply["response_metadata"]["next_cursor"]
                    .as_str()
                    .filter(|c| !c.is_empty())
                    .map(str::to_owned);
                match next {
                    Some(c) => cursor = Some(c),
                    None => break,
                }
            }
            if !all_messages.is_empty() {
                candidates = select_thread_images(&all_messages, ts, &install.bot_user);
            }
        }
        if candidates.is_empty() {
            return Vec::new();
        }
        let mut used_bytes = base_body_len.saturating_add(32);
        let mut images = Vec::new();
        for file in candidates.into_iter().take(MAX_IMAGES_PER_TURN) {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            let Some(part) = self
                .download_image(&token, &file, remaining.min(PER_FILE_TIMEOUT))
                .await
            else {
                continue;
            };
            let entry_bytes = part.data.len() + part.media_type.len() + IMAGE_JSON_OVERHEAD;
            if used_bytes.saturating_add(entry_bytes) > max_body_bytes {
                tracing::warn!(
                    workspace = %install.alias,
                    limit = max_body_bytes,
                    "omitting Slack inline image exceeding gateway.limits.body_bytes"
                );
                break;
            }
            used_bytes += entry_bytes;
            images.push(part);
        }
        images
    }

    async fn download_image(
        &self,
        token: &str,
        file: &FileRef,
        timeout: Duration,
    ) -> Option<ImagePart> {
        for url in candidate_urls(file) {
            let Some(bytes) = self
                .api
                .get_file_bytes(url, token, MAX_IMAGE_BYTES, timeout)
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
            let encoded = B64.encode(&bytes);
            if let Ok(part) = ImagePart::validated(mime, &encoded) {
                return Some(part);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
