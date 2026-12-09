//! Unicode NFKC normalization, Korean bigram tokenization, SKU/alias keys, and token estimation.

use regex::Regex;
use std::{collections::BTreeSet, sync::OnceLock};
use unicode_normalization::UnicodeNormalization;

fn run_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[가-힣]+|[a-z0-9]+(?:-[a-z0-9]+)*").expect("valid token regex"))
}

/// NFKC-normalizes and lowercases text.
pub fn normalize_text(text: &str) -> String {
    text.nfkc().flat_map(char::to_lowercase).collect()
}

/// Normalized exact-lookup alias key (NFKC, lowercased, all whitespace stripped).
pub fn alias_key(text: &str) -> String {
    normalize_text(text)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

/// Compact SKU key (alias key with hyphens removed).
pub fn compact_sku(text: &str) -> String {
    alias_key(text).replace('-', "")
}

/// Produces sorted deduplicated tokens combining Korean character bigrams and ASCII/SKU tokens.
///
/// Hangul runs emit overlapping 2-char windows (plus the full 1-2 char run for short stems);
/// hyphenated alphanumeric tokens emit the full token, split segments, and compact hyphen-free form.
pub fn ko_grams(text: &str) -> Vec<String> {
    let norm = normalize_text(text);
    let mut set = BTreeSet::new();
    for m in run_regex().find_iter(&norm) {
        let token = m.as_str();
        let first = token.chars().next();
        if first.is_some_and(|c| ('가'..='힣').contains(&c)) {
            let chars: Vec<char> = token.chars().collect();
            if chars.len() <= 2 {
                set.insert(token.to_owned());
            } else {
                for w in chars.windows(2) {
                    set.insert(w.iter().collect());
                }
            }
        } else {
            set.insert(token.to_owned());
            if token.contains('-') {
                for seg in token.split('-').filter(|s| !s.is_empty()) {
                    set.insert(seg.to_owned());
                }
                let compact = token.replace('-', "");
                if !compact.is_empty() {
                    set.insert(compact);
                }
            }
        }
    }
    set.into_iter().collect()
}

/// Extracts only Korean bigram tokens from a query (for adaptive Korean coverage filtering).
pub fn korean_only_grams(text: &str) -> Vec<String> {
    ko_grams(text)
        .into_iter()
        .filter(|g| g.chars().next().is_some_and(|c| ('가'..='힣').contains(&c)))
        .collect()
}

/// Estimates prompt tokens conservatively (`ceil(chars * 0.95)`, matching Korean+ASCII mixed corpora).
pub fn estimate_tokens(text: &str) -> usize {
    let chars = text.chars().count();
    ((chars as f64) * 0.95).ceil() as usize
}

/// Splits a markdown body into bounded chunks along `## ` headings and blank lines.
pub fn split_chunks(body: &str, max_chars: usize) -> Vec<(String, String)> {
    let cap = max_chars.max(200);
    let mut chunks = Vec::new();
    let mut current_heading = String::new();
    let mut buf = String::new();

    let flush = |heading: &str, buf: &mut String, out: &mut Vec<(String, String)>| {
        let text = buf.trim();
        if !text.is_empty() {
            out.push((heading.to_owned(), text.to_owned()));
        }
        buf.clear();
    };

    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(h) = trimmed.strip_prefix("## ") {
            flush(&current_heading, &mut buf, &mut chunks);
            current_heading = h.trim().to_owned();
            continue;
        }
        if trimmed.is_empty() && buf.chars().count() >= cap / 2 {
            flush(&current_heading, &mut buf, &mut chunks);
            continue;
        }
        if !buf.is_empty() && buf.chars().count() + line.chars().count() + 1 > cap {
            flush(&current_heading, &mut buf, &mut chunks);
        }
        if !buf.is_empty() {
            buf.push('\n');
        }
        buf.push_str(line);
    }
    flush(&current_heading, &mut buf, &mut chunks);
    if chunks.is_empty() {
        chunks.push((String::new(), body.trim().to_owned()));
    }
    chunks
}

/// Returns up to `max_chars` characters of `text`, appending a truncation marker when clipped
/// so callers never mistake a truncated policy/safety excerpt for the complete document.
pub fn excerpt_snippet(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}\n...[truncated; call knowledge.read for full text]")
    } else {
        head
    }
}

/// Computes SHA-256 hex digest of UTF-8 bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod snippet_tests {
    use super::excerpt_snippet;

    #[test]
    fn excerpt_snippet_keeps_short_text_intact_and_marks_clipped_text() {
        assert_eq!(excerpt_snippet("짧은 안전 정책", 1000), "짧은 안전 정책");
        let long = "가".repeat(1005);
        let cut = excerpt_snippet(&long, 1000);
        assert!(cut.starts_with(&"가".repeat(1000)));
        assert!(cut.contains("[truncated; call knowledge.read for full text]"));
    }
}
