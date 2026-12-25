//! Unicode NFKC normalization, Korean bigram tokenization, SKU/alias keys, and token estimation.

use std::collections::{BTreeSet, HashMap};
use unicode_normalization::UnicodeNormalization;

fn is_syllable(c: char) -> bool {
    ('가'..='힣').contains(&c)
}

/// NFKC-normalizes and lowercases text.
pub fn normalize_text(text: &str) -> String {
    // ASCII and precomposed Hangul syllables are already in NFKC and never combine with each other.
    if text.chars().all(|c| c.is_ascii() || is_syllable(c)) {
        text.to_ascii_lowercase()
    } else {
        text.nfkc().flat_map(char::to_lowercase).collect()
    }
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

/// Bytes of one precomposed Hangul syllable in UTF-8.
const SYLLABLE: usize = 3;

/// End of the token `[a-z0-9]+(-[a-z0-9]+)*` that starts at `start`.
fn word_end(bytes: &[u8], start: usize) -> usize {
    let alnum = |at: usize| {
        bytes
            .get(at)
            .is_some_and(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9'))
    };
    let mut end = start;
    while alnum(end) || (end > start && bytes.get(end) == Some(&b'-') && alnum(end + 1)) {
        end += 1;
    }
    end
}

/// Calls `each` for every gram of normalized text, repeats included; `ko_grams` says what the grams are.
fn for_each_gram(norm: &str, mut each: impl FnMut(&str)) {
    let bytes = norm.as_bytes();
    let mut chars = norm.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        if is_syllable(c) {
            let mut end = start + SYLLABLE;
            while chars.next_if(|(_, c)| is_syllable(*c)).is_some() {
                each(&norm[end - SYLLABLE..end + SYLLABLE]);
                end += SYLLABLE;
            }
            if end == start + SYLLABLE {
                each(&norm[start..end]);
            }
            continue;
        }
        let end = word_end(bytes, start);
        if end == start {
            continue;
        }
        while chars.next_if(|(at, _)| *at < end).is_some() {}
        let token = &norm[start..end];
        each(token);
        if token.contains('-') {
            token.split('-').for_each(&mut each);
            each(&token.replace('-', ""));
        }
    }
}

/// Produces sorted deduplicated tokens combining Korean character bigrams and ASCII/SKU tokens.
///
/// Hangul runs emit overlapping 2-char windows (plus the full 1-2 char run for short stems);
/// hyphenated alphanumeric tokens emit the full token, split segments, and compact hyphen-free form.
pub fn ko_grams(text: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    for_each_gram(&normalize_text(text), |gram| {
        if !set.contains(gram) {
            set.insert(gram.to_owned());
        }
    });
    set.into_iter().collect()
}

/// Counts how many of a query's distinct grams a text contains, without collecting the text's own grams.
pub(crate) struct GramCoverage<'a> {
    index: HashMap<&'a str, usize>,
}

impl<'a> GramCoverage<'a> {
    pub(crate) fn new(grams: &'a [String]) -> Self {
        let index = grams.iter().enumerate();
        Self {
            index: index.map(|(at, gram)| (gram.as_str(), at)).collect(),
        }
    }

    pub(crate) fn matched(&self, text: &str) -> usize {
        let mut seen = vec![false; self.index.len()];
        for_each_gram(&normalize_text(text), |gram| {
            if let Some(&at) = self.index.get(gram) {
                seen[at] = true;
            }
        });
        seen.into_iter().filter(|seen| *seen).count()
    }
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
mod gram_tests {
    use super::{GramCoverage, ko_grams, normalize_text};
    use regex::Regex;
    use std::collections::BTreeSet;
    use unicode_normalization::UnicodeNormalization;

    /// The definition of the grams, spelled out with a regular expression and a set.
    fn grams_by_definition(text: &str) -> Vec<String> {
        let norm: String = text.nfkc().flat_map(char::to_lowercase).collect();
        assert_eq!(normalize_text(text), norm);
        let runs = Regex::new(r"[가-힣]+|[a-z0-9]+(?:-[a-z0-9]+)*").unwrap();
        let mut set = BTreeSet::new();
        for token in runs.find_iter(&norm).map(|found| found.as_str()) {
            let chars: Vec<char> = token.chars().collect();
            if !token.is_ascii() && chars.len() > 2 {
                set.extend(chars.windows(2).map(|w| w.iter().collect::<String>()));
                continue;
            }
            set.insert(token.to_owned());
            if token.contains('-') {
                set.extend(token.split('-').map(str::to_owned));
                set.insert(token.replace('-', ""));
            }
        }
        set.into_iter().collect()
    }

    #[test]
    fn grams_and_coverage_follow_the_definition() {
        let pieces = [
            "가",
            "각",
            "힣",
            "환불",
            "배송비",
            "a",
            "Z",
            "7",
            "-",
            "--",
            " ",
            "\n",
            ".",
            "_",
            "é",
            "e\u{301}",
            "ㄱ",
            "\u{1100}\u{1161}",
            "\u{11a8}",
            "ＳＫＵ",
            "１９",
            "…",
            "🙂",
            "SKU-19A",
            "漢",
        ];
        let mut seed = 11usize;
        let mut texts = vec![String::new()];
        for length in 0..600 {
            let mut text = String::new();
            for _ in 0..length % 12 + 1 {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345) % (1 << 31);
                text.push_str(pieces[seed / 65_536 % pieces.len()]);
            }
            texts.push(text);
        }
        for pair in texts.windows(2) {
            let (query, text) = (ko_grams(&pair[0]), grams_by_definition(&pair[1]));
            assert_eq!(ko_grams(&pair[1]), text, "{:?}", pair[1]);
            let shared = query.iter().filter(|gram| text.contains(gram)).count();
            assert_eq!(GramCoverage::new(&query).matched(&pair[1]), shared);
        }
    }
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
