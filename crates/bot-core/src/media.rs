//! Validated inline vision image attachments shared across HTTP gateways, chat turns, and model API codecs.

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Maximum decoded size per inline image (2 MiB).
pub const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum inline images accepted in a single user turn.
pub const MAX_IMAGES_PER_TURN: usize = 4;

/// Validated base64-encoded image attachment.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ImagePart {
    pub media_type: String,
    pub data: String,
}

impl ImagePart {
    /// Validates MIME type, base64 encoding, decoded byte size, and magic header bytes.
    pub fn validated(media_type: &str, raw_b64: &str) -> Result<Self, &'static str> {
        let mime = normalize_mime(media_type).ok_or("unsupported_image_type")?;
        let cleaned: String = raw_b64
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if cleaned.is_empty() {
            return Err("empty_image");
        }
        // Quick upper bound before allocating decoded bytes (~4/3 expansion plus padding).
        if cleaned.len() > MAX_IMAGE_BYTES.saturating_mul(4) / 3 + 16 {
            return Err("image_too_large");
        }
        let decoded = B64.decode(&cleaned).map_err(|_| "invalid_image_base64")?;
        if decoded.is_empty() {
            return Err("empty_image");
        }
        if decoded.len() > MAX_IMAGE_BYTES {
            return Err("image_too_large");
        }
        if !matches_magic(mime, &decoded) {
            return Err("image_magic_mismatch");
        }
        Ok(Self {
            media_type: mime.to_owned(),
            data: cleaned,
        })
    }

    /// Parses a `data:image/<type>;base64,<data>` URL; rejects remote URLs to prevent SSRF.
    pub fn from_data_url(url: &str) -> Result<Self, &'static str> {
        let rest = url
            .trim()
            .strip_prefix("data:")
            .ok_or("unsupported_image_url")?;
        let (header, payload) = rest.split_once(',').ok_or("invalid_image_url")?;
        let mime = header
            .strip_suffix(";base64")
            .ok_or("unsupported_image_url")?;
        Self::validated(mime, payload)
    }

    pub fn to_data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data)
    }
}

fn normalize_mime(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/png" => Some("image/png"),
        "image/webp" => Some("image/webp"),
        "image/gif" => Some("image/gif"),
        _ => None,
    }
}

fn matches_magic(mime: &str, bytes: &[u8]) -> bool {
    match mime {
        "image/jpeg" => {
            bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF
        }
        "image/png" => {
            bytes.len() >= 8 && bytes[0..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        }
        "image/gif" => bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a"),
        "image/webp" => bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => false,
    }
}

/// Parses one webhook image entry (`{media_type, data}`, `{url}`, or a `data:` URL string).
fn parse_webhook_image(entry: &Value) -> Result<ImagePart, &'static str> {
    if let Some(url) = entry.as_str() {
        return ImagePart::from_data_url(url);
    }
    let obj = entry.as_object().ok_or("invalid_image_entry")?;
    if let Some(url) = obj.get("url").and_then(Value::as_str) {
        return ImagePart::from_data_url(url);
    }
    let mime = obj
        .get("media_type")
        .or_else(|| obj.get("mime_type"))
        .and_then(Value::as_str)
        .ok_or("missing_image_media_type")?;
    let data = obj
        .get("data")
        .and_then(Value::as_str)
        .ok_or("missing_image_data")?;
    ImagePart::validated(mime, data)
}

/// Extracts and validates optional top-level `images` from a webhook JSON object, returning a
/// sanitized JSON copy without raw base64 blobs so prompts and evidence stay clean.
pub fn extract_webhook_images(value: &Value) -> Result<(Value, Vec<ImagePart>), &'static str> {
    let Some(obj) = value.as_object() else {
        return Ok((value.clone(), Vec::new()));
    };
    let Some(raw_images) = obj.get("images") else {
        return Ok((value.clone(), Vec::new()));
    };
    if raw_images.is_null() {
        let mut clean = obj.clone();
        clean.remove("images");
        return Ok((Value::Object(clean), Vec::new()));
    }
    let arr = raw_images.as_array().ok_or("invalid_images_array")?;
    if arr.len() > MAX_IMAGES_PER_TURN {
        return Err("too_many_images");
    }
    let mut parts = Vec::with_capacity(arr.len());
    for entry in arr {
        parts.push(parse_webhook_image(entry)?);
    }
    let mut clean: Map<String, Value> = obj.clone();
    clean.remove("images");
    Ok((Value::Object(clean), parts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PNG_1X1_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    const JPEG_HDR_B64: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/";

    #[test]
    fn validates_png_jpeg_and_rejects_mismatch_or_remote_urls() {
        let png = ImagePart::validated("image/png", PNG_1X1_B64).expect("valid png");
        assert_eq!(png.media_type, "image/png");
        assert!(png.to_data_url().starts_with("data:image/png;base64,"));

        let via_url = ImagePart::from_data_url(&png.to_data_url()).expect("roundtrip data url");
        assert_eq!(via_url, png);

        let jpg = ImagePart::validated("image/jpg", JPEG_HDR_B64).expect("valid jpeg alias");
        assert_eq!(jpg.media_type, "image/jpeg");

        assert_eq!(
            ImagePart::validated("image/jpeg", PNG_1X1_B64),
            Err("image_magic_mismatch")
        );
        assert_eq!(
            ImagePart::from_data_url("https://example.com/a.png"),
            Err("unsupported_image_url")
        );
        assert_eq!(
            ImagePart::validated("image/svg+xml", PNG_1X1_B64),
            Err("unsupported_image_type")
        );
    }

    #[test]
    fn extracts_webhook_images_and_strips_base64_from_sanitized_body() {
        let payload = json!({
            "text": "check coupon",
            "images": [
                {"media_type": "image/png", "data": PNG_1X1_B64},
                format!("data:image/jpeg;base64,{JPEG_HDR_B64}")
            ]
        });
        let (clean, images) = extract_webhook_images(&payload).expect("extract ok");
        assert_eq!(images.len(), 2);
        assert_eq!(clean, json!({"text": "check coupon"}));
    }

    #[test]
    fn rejects_more_than_max_images() {
        let payload = json!({
            "text": "too many",
            "images": [
                {"media_type": "image/png", "data": PNG_1X1_B64},
                {"media_type": "image/png", "data": PNG_1X1_B64},
                {"media_type": "image/png", "data": PNG_1X1_B64},
                {"media_type": "image/png", "data": PNG_1X1_B64},
                {"media_type": "image/png", "data": PNG_1X1_B64}
            ]
        });
        assert_eq!(extract_webhook_images(&payload), Err("too_many_images"));
    }
}
