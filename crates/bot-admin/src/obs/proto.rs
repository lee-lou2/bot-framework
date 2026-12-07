//! Dependency-free protobuf wire encoder shared by OTLP trace and log exporters.

use bot_core::trace::Val;

pub(crate) fn varint(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

pub(crate) fn tag(buf: &mut Vec<u8>, field: u32, wire: u8) {
    varint(buf, (u64::from(field) << 3) | u64::from(wire));
}

pub(crate) fn bytes(buf: &mut Vec<u8>, field: u32, data: &[u8]) {
    tag(buf, field, 2);
    varint(buf, data.len() as u64);
    buf.extend_from_slice(data);
}

pub(crate) fn text(buf: &mut Vec<u8>, field: u32, s: &str) {
    if !s.is_empty() {
        bytes(buf, field, s.as_bytes());
    }
}

pub(crate) fn fixed64(buf: &mut Vec<u8>, field: u32, v: u64) {
    tag(buf, field, 1);
    buf.extend_from_slice(&v.to_le_bytes());
}

pub(crate) fn number(buf: &mut Vec<u8>, field: u32, v: u64) {
    if v != 0 {
        tag(buf, field, 0);
        varint(buf, v);
    }
}

pub(crate) fn message(buf: &mut Vec<u8>, field: u32, fill: impl FnOnce(&mut Vec<u8>)) {
    let mut inner = Vec::new();
    fill(&mut inner);
    bytes(buf, field, &inner);
}

/// `AnyValue` is a protobuf `oneof`, so empty strings, `false`, and `0` must still be emitted.
pub(crate) fn any(buf: &mut Vec<u8>, v: &Val) {
    match v {
        Val::Str(s) => bytes(buf, 1, s.as_bytes()),
        Val::Bool(b) => {
            tag(buf, 2, 0);
            varint(buf, u64::from(*b));
        }
        Val::Int(n) => {
            tag(buf, 3, 0);
            varint(buf, *n as u64);
        }
    }
}

pub(crate) fn key_value(buf: &mut Vec<u8>, field: u32, k: &str, v: &Val) {
    message(buf, field, |kv| {
        text(kv, 1, k);
        message(kv, 2, |a| any(a, v));
    });
}

fn read_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let (mut val, mut shift) = (0u64, 0u32);
    for _ in 0..10 {
        let byte = *data.get(*pos)?;
        *pos += 1;
        val |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

fn skip_field(data: &[u8], pos: &mut usize, wire: u8) -> Option<()> {
    match wire {
        0 => {
            read_varint(data, pos)?;
        }
        1 => {
            *pos = pos.checked_add(8)?;
            if *pos > data.len() {
                return None;
            }
        }
        2 => {
            let len = usize::try_from(read_varint(data, pos)?).ok()?;
            *pos = pos.checked_add(len)?;
            if *pos > data.len() {
                return None;
            }
        }
        5 => {
            *pos = pos.checked_add(4)?;
            if *pos > data.len() {
                return None;
            }
        }
        _ => return None,
    }
    Some(())
}

fn decode_partial_proto(body: &[u8]) -> Option<u64> {
    let mut pos = 0;
    let mut rejected = 0u64;
    while pos < body.len() {
        let key = read_varint(body, &mut pos)?;
        let (field, wire) = ((key >> 3) as u32, (key & 0x7) as u8);
        if field == 1 && wire == 2 {
            let len = usize::try_from(read_varint(body, &mut pos)?).ok()?;
            let end = pos.checked_add(len)?;
            let sub = body.get(pos..end)?;
            pos = end;
            let mut sub_pos = 0;
            while sub_pos < sub.len() {
                let skey = read_varint(sub, &mut sub_pos)?;
                let (sfield, swire) = ((skey >> 3) as u32, (skey & 0x7) as u8);
                if sfield == 1 && swire == 0 {
                    let count = read_varint(sub, &mut sub_pos)?;
                    rejected = rejected.saturating_add(if (count as i64) < 0 { 0 } else { count });
                } else {
                    skip_field(sub, &mut sub_pos, swire)?;
                }
            }
        } else {
            skip_field(body, &mut pos, wire)?;
        }
    }
    Some(rejected)
}

fn json_u64(v: &serde_json::Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
}

/// Decodes OTLP `partial_success` rejected item count from protobuf or JSON without retaining `error_message`.
pub(crate) fn rejected_count(
    body: &[u8],
    content_type: Option<&str>,
    camel_key: &str,
    snake_key: &str,
) -> Result<u64, &'static str> {
    if body.is_empty() {
        return Ok(0);
    }
    let trimmed = body
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |i| &body[i..]);
    if trimmed.is_empty() {
        return Ok(0);
    }
    let is_json = content_type.is_some_and(|ct| ct.to_ascii_lowercase().contains("json"))
        || trimmed.starts_with(b"{");
    if is_json {
        let parsed: serde_json::Value =
            serde_json::from_slice(trimmed).map_err(|_| "invalid_response")?;
        let Some(partial) = parsed
            .get("partialSuccess")
            .or_else(|| parsed.get("partial_success"))
        else {
            return Ok(0);
        };
        let Some(raw) = partial.get(camel_key).or_else(|| partial.get(snake_key)) else {
            return Ok(0);
        };
        return json_u64(raw).ok_or("invalid_response");
    }
    decode_partial_proto(body).ok_or("invalid_response")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varint_bytes(v: u64) -> Vec<u8> {
        let mut b = Vec::new();
        varint(&mut b, v);
        b
    }

    #[test]
    fn varints_follow_the_protobuf_spec() {
        assert_eq!(varint_bytes(0), [0x00]);
        assert_eq!(varint_bytes(1), [0x01]);
        assert_eq!(varint_bytes(127), [0x7f]);
        assert_eq!(varint_bytes(128), [0x80, 0x01]);
        assert_eq!(varint_bytes(300), [0xac, 0x02]);
        assert_eq!(varint_bytes(u64::MAX).len(), 10);
        let mut b = Vec::new();
        any(&mut b, &Val::Int(-1));
        assert_eq!(
            b,
            [
                0x18, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01
            ],
            "negative int64 encodes as 10-byte varint"
        );
    }

    #[test]
    fn any_values_keep_empty_and_zero_because_oneof_members_are_always_sent() {
        let enc = |v: &Val| {
            let mut b = Vec::new();
            any(&mut b, v);
            b
        };
        assert_eq!(enc(&Val::Str(String::new())), [0x0a, 0x00]);
        assert_eq!(enc(&Val::Bool(false)), [0x10, 0x00]);
        assert_eq!(enc(&Val::Bool(true)), [0x10, 0x01]);
        assert_eq!(enc(&Val::Int(0)), [0x18, 0x00]);
        assert_eq!(enc(&Val::Str("ab".into())), [0x0a, 0x02, b'a', b'b']);
    }

    #[test]
    fn fixed64_is_little_endian_and_messages_are_length_prefixed() {
        let mut b = Vec::new();
        fixed64(&mut b, 7, 0x0102_0304_0506_0708);
        assert_eq!(b, [0x39, 8, 7, 6, 5, 4, 3, 2, 1]);
        let mut m = Vec::new();
        message(&mut m, 2, |x| text(x, 1, "hi"));
        assert_eq!(m, [0x12, 0x04, 0x0a, 0x02, b'h', b'i']);
        let mut e = Vec::new();
        message(&mut e, 2, |_| {});
        assert_eq!(e, [0x12, 0x00], "empty submessage still emits length-0 tag");
    }

    #[test]
    fn rejected_count_decodes_protobuf_json_and_ignores_error_message() {
        assert_eq!(
            rejected_count(b"", None, "rejectedSpans", "rejected_spans"),
            Ok(0)
        );
        let mut pb = Vec::new();
        message(&mut pb, 1, |p| {
            number(p, 1, 3);
            text(p, 2, "secret-token-echo");
        });
        assert_eq!(
            rejected_count(
                &pb,
                Some("application/x-protobuf"),
                "rejectedSpans",
                "rejected_spans"
            ),
            Ok(3)
        );
        let js = br#"{"partialSuccess":{"rejectedLogRecords":"2","errorMessage":"nope"}}"#;
        assert_eq!(
            rejected_count(
                js,
                Some("application/json"),
                "rejectedLogRecords",
                "rejected_log_records"
            ),
            Ok(2)
        );
        assert_eq!(
            rejected_count(
                b"{}",
                Some("application/json"),
                "rejectedSpans",
                "rejected_spans"
            ),
            Ok(0)
        );
        assert_eq!(
            rejected_count(
                b"\xff\xff\xff",
                Some("application/x-protobuf"),
                "rejectedSpans",
                "rejected_spans"
            ),
            Err("invalid_response")
        );
    }
}
