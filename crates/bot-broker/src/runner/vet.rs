//! Checks a server's answer before the model or the person sees it: shape, size, credentials, and pictures.

use super::*;
use crate::{
    guard::{CompiledNeedle, blocks_output_compiled, compile_credentials},
    mcp::UserImage,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bot_core::pictures::{Dropped, MAX_BYTES, MAX_PER_CALL, Picture, PictureKind, dropped_line};

/// Scans decoded keys, string values, and numeric tokens so JSON escapes cannot conceal credentials.
fn structured_blocked(value: &Value, needles: &[CompiledNeedle]) -> bool {
    match value {
        Value::String(text) => blocks_output_compiled(text, needles),
        Value::Number(number) => blocks_output_compiled(&number.to_string(), needles),
        Value::Array(items) => items.iter().any(|item| structured_blocked(item, needles)),
        Value::Object(map) => map.iter().any(|(name, item)| {
            blocks_output_compiled(name, needles) || structured_blocked(item, needles)
        }),
        _ => false,
    }
}

impl McpRunner {
    /// `pictures` is false for a remote server, whose results stay text only.
    pub(super) fn vet(&self, value: &Value, credentials: &[Vec<u8>], pictures: bool) -> Ran {
        let output = match mcp::parse_result(value) {
            Ok(output) if pictures || output.images.is_empty() => output,
            Ok(_) => return Ran::Blocked("result_shape"),
            Err(code) => return Ran::Blocked(code),
        };
        let needles = compile_credentials(credentials);
        let mut size = 0usize;
        for text in &output.texts {
            size += text.len();
            if blocks_output_compiled(text, &needles) {
                return Ran::Blocked("result_credential");
            }
        }
        if let Some(structured) = &output.structured {
            let Some(text) = canonicalize(structured) else {
                return Ran::Blocked("result_shape");
            };
            size += text.len();
            if structured_blocked(structured, &needles) {
                return Ran::Blocked("result_credential");
            }
        }
        // Wake and pass markers can carry model-visible text, so vet them identically.
        for marker in [&output.wake, &output.pass].into_iter().flatten() {
            let Some(text) = canonicalize(marker) else {
                return Ran::Blocked("result_shape");
            };
            size += text.len();
            if structured_blocked(marker, &needles) {
                return Ran::Blocked("result_credential");
            }
        }
        if size > self.cfg.max_result_bytes {
            return Ran::Blocked("result_size");
        }
        // A failed call hands nothing over.
        let images = if output.is_error {
            &[]
        } else {
            output.images.as_slice()
        };
        let admitted = match admit(images, &needles) {
            Ok(admitted) => admitted,
            Err(code) => return Ran::Blocked(code),
        };
        let payload = match mcp::payload(&output) {
            Some(payload) if payload.len() <= self.cfg.max_result_bytes => JsonPayload(payload),
            Some(_) => return Ran::Blocked("result_size"),
            None => return Ran::Blocked("result_shape"),
        };
        // The tool's text keeps its own budget; these short lines are the host's.
        let payload = match admitted.notes.as_slice() {
            [] => Some(payload),
            notes => mcp::append_text(&payload, &notes.join("\n")),
        };
        match payload {
            Some(payload) if admitted.pictures.is_empty() => Ran::Done(payload),
            Some(payload) => Ran::Pictured(payload, admitted.pictures),
            None => Ran::Blocked("result_shape"),
        }
    }
}

const MAX_ENCODED: usize = MAX_BYTES.div_ceil(3) * 4;

#[derive(Default)]
struct Admitted {
    pictures: Vec<Picture>,
    /// One line per reason pictures were left out, for the model.
    notes: Vec<String>,
}

fn decode(image: &UserImage) -> Result<Picture, Dropped> {
    if image.data.len() > MAX_ENCODED {
        return Err(Dropped::TooLarge);
    }
    let data = STANDARD
        .decode(&image.data)
        .map_err(|_| Dropped::NotPicture)?;
    if data.len() > MAX_BYTES {
        return Err(Dropped::TooLarge);
    }
    let claimed = PictureKind::from_mime(&image.mime.to_ascii_lowercase());
    let kind = PictureKind::sniff(&data)
        .filter(|kind| claimed == Some(*kind))
        .ok_or(Dropped::NotPicture)?;
    Ok(Picture { kind, data })
}

/// `Err` means a picture carried a declared credential, so the whole result is blocked.
fn admit(images: &[UserImage], needles: &[CompiledNeedle]) -> Result<Admitted, &'static str> {
    let mut admitted = Admitted::default();
    let mut dropped = BTreeMap::<Dropped, usize>::new();
    for image in images {
        match decode(image) {
            Ok(picture) if admitted.pictures.len() < MAX_PER_CALL => {
                if needles.iter().any(|needle| needle.in_bytes(&picture.data)) {
                    return Err("result_credential");
                }
                admitted.pictures.push(picture);
            }
            Ok(_) => *dropped.entry(Dropped::CallLimit).or_default() += 1,
            Err(why) => *dropped.entry(why).or_default() += 1,
        }
    }
    admitted.notes = dropped
        .into_iter()
        .map(|(why, count)| dropped_line(why, count))
        .collect();
    Ok(admitted)
}
