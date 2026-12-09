//! Nonce-tagged output envelope parser and untrusted input escaper preventing prompt/tag spoofing.

use crate::normalize::strip_zero_width;
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Per-run nonce envelope contract (`<{ns}-internal-{nonce}>` and `<{ns}-customer-{nonce}>`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EnvelopeSpec {
    pub namespace: String,
    pub nonce: String,
}

impl EnvelopeSpec {
    pub fn new(namespace: impl Into<String>, nonce: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            nonce: nonce.into(),
        }
    }

    pub fn internal_open(&self) -> String {
        format!("<{}-internal-{}>", self.namespace, self.nonce)
    }

    pub fn internal_close(&self) -> String {
        format!("</{}-internal-{}>", self.namespace, self.nonce)
    }

    pub fn customer_open(&self) -> String {
        format!("<{}-customer-{}>", self.namespace, self.nonce)
    }

    pub fn customer_close(&self) -> String {
        format!("</{}-customer-{}>", self.namespace, self.nonce)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ParsedEnvelope {
    pub internal: String,
    pub customer: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum EnvelopeError {
    InvalidSpec,
    MissingOrDuplicateTag(&'static str),
    MalformedOrder(&'static str),
    OverlappingSections,
    ForeignTagLeak(String),
    EmptyCustomerMessage,
}

/// Strictly parses `<{ns}-internal-{nonce}>` and `<{ns}-customer-{nonce}>`, rejecting duplicates,
/// overlap, stale/foreign tags inside customer output, and discarding any text outside the tags.
pub fn parse_envelope(raw: &str, spec: &EnvelopeSpec) -> Result<ParsedEnvelope, EnvelopeError> {
    if spec.namespace.is_empty()
        || spec.nonce.len() < 4
        || !spec
            .namespace
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        || !spec.nonce.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(EnvelopeError::InvalidSpec);
    }
    let clean = strip_zero_width(raw);
    let (int_start, int_end, internal) = extract_exact(
        &clean,
        &spec.internal_open(),
        &spec.internal_close(),
        "internal",
    )?;
    let (cust_start, cust_end, customer) = extract_exact(
        &clean,
        &spec.customer_open(),
        &spec.customer_close(),
        "customer",
    )?;
    if int_start < cust_end && cust_start < int_end {
        return Err(EnvelopeError::OverlappingSections);
    }

    // Reject any stale, forged, or foreign namespace envelope tags inside customer text.
    let foreign_re = Regex::new(&format!(
        r"(?i)</?{}-(?:internal|customer)(?:-[a-z0-9]+)?\s*>",
        regex::escape(&spec.namespace)
    ))
    .map_err(|_| EnvelopeError::InvalidSpec)?;
    if let Some(m) = foreign_re.find(&customer) {
        return Err(EnvelopeError::ForeignTagLeak(m.as_str().to_owned()));
    }

    let trimmed = customer.trim().to_owned();
    if trimmed.is_empty() {
        return Err(EnvelopeError::EmptyCustomerMessage);
    }
    Ok(ParsedEnvelope {
        internal: internal.trim().to_owned(),
        customer: trimmed,
    })
}

fn extract_exact(
    text: &str,
    open: &str,
    close: &str,
    label: &'static str,
) -> Result<(usize, usize, String), EnvelopeError> {
    let opens: Vec<usize> = text.match_indices(open).map(|(i, _)| i).collect();
    let closes: Vec<usize> = text.match_indices(close).map(|(i, _)| i).collect();
    if opens.len() != 1 || closes.len() != 1 {
        return Err(EnvelopeError::MissingOrDuplicateTag(label));
    }
    let start = opens[0];
    let body_start = start + open.len();
    let close_start = closes[0];
    if close_start < body_start {
        return Err(EnvelopeError::MalformedOrder(label));
    }
    let end = close_start + close.len();
    Ok((start, end, text[body_start..close_start].to_owned()))
}

/// Neutralizes control tags and quotes untrusted text line-by-line so user input cannot forge
/// system headers or envelope boundaries.
pub fn escape_untrusted(text: &str, control_tags: &[&str], quote_lines: bool) -> String {
    let mut out = strip_zero_width(text);
    for tag in control_tags {
        if tag.is_empty() {
            continue;
        }
        let pattern = format!(r"(?i)</?{}(?:-[a-z0-9_-]+)?\s*>", regex::escape(tag));
        if let Ok(re) = Regex::new(&pattern) {
            out = re
                .replace_all(&out, |caps: &regex::Captures<'_>| {
                    let s = caps.get(0).map_or("", |m| m.as_str());
                    s.replace('<', "[").replace('>', "]")
                })
                .into_owned();
        }
    }
    if quote_lines {
        out.lines()
            .map(|l| format!("│ {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        out
    }
}
