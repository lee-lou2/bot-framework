//! Anti-evasion text canonicalization (NFKC, zero-width/bidi strip, homoglyph fold) and structure-preserving, URL-safe sentence/unit splitting.

use regex::Regex;
use std::{ops::Range, sync::OnceLock};
use unicode_normalization::UnicodeNormalization;

/// Removes zero-width, BOM, and bidirectional override characters used to evade scanners.
pub fn strip_zero_width(text: &str) -> String {
    text.chars()
        .filter(|&c| {
            !matches!(
                c,
                '\u{00AD}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{2069}'
                    | '\u{FEFF}'
            )
        })
        .collect()
}

/// Folds common Cyrillic/Greek confusable homoglyphs into ASCII lookalikes for security scanning.
pub fn fold_homoglyphs(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'А' => 'A',
            'а' => 'a',
            'В' => 'B',
            'Е' => 'E',
            'е' => 'e',
            'К' => 'K',
            'к' => 'k',
            'М' => 'M',
            'Н' => 'H',
            'О' | 'Ο' => 'O',
            'о' | 'ο' => 'o',
            'Р' | 'Ρ' => 'P',
            'р' | 'ρ' => 'p',
            'С' => 'C',
            'с' => 'c',
            'Т' => 'T',
            'Х' => 'X',
            'х' => 'x',
            'У' => 'Y',
            'у' => 'y',
            'І' => 'I',
            'і' => 'i',
            other => other,
        })
        .collect()
}

/// Canonicalized scan views of a text without mutating the original user-visible copy.
#[derive(Clone, Debug)]
pub struct NormalizedText {
    /// NFKC + zero-width stripped + homoglyph folded (preserves line/word boundaries).
    pub clean: String,
    /// Lowercased `clean` for case-insensitive matching.
    pub lower: String,
    /// Whitespace-collapsed lowercase form for detecting spaced-out evasion.
    pub compact: String,
}

impl NormalizedText {
    pub fn from_raw(raw: &str) -> Self {
        let stripped = strip_zero_width(raw);
        let nfkc: String = stripped.nfkc().collect();
        let clean = fold_homoglyphs(&nfkc);
        let lower = clean.to_lowercase();
        let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
        Self {
            clean,
            lower,
            compact,
        }
    }
}

/// Scheme URLs, `www.` hosts, and bare `host.tld/…` references; CJK punctuation ends a token.
fn url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)(?:[a-z][a-z0-9+.-]*://|www\.",
            r"|(?:[a-z0-9](?:[a-z0-9-]*[a-z0-9])?\.)+[a-z]{2,}(?::[0-9]+)?[/?#])",
            r#"[^\s<>"`“”。、，！？）」』】》]*"#
        ))
        .expect("url token regex")
    })
}

/// Byte ranges of URL tokens, excluding punctuation that closes the surrounding sentence.
pub(crate) fn url_spans(text: &str) -> Vec<Range<usize>> {
    url_re()
        .find_iter(text)
        .map(|found| found.start()..found.start() + trim_url(found.as_str()).len())
        .collect()
}

fn trim_url(token: &str) -> &str {
    let count = |bracket: char| token.matches(bracket).count();
    let mut unopened = [
        (')', count(')').saturating_sub(count('('))),
        (']', count(']').saturating_sub(count('['))),
    ];
    let mut url = token;
    while let Some(last) = url.chars().next_back() {
        let closes_outer = unopened
            .iter_mut()
            .find(|(bracket, left)| *bracket == last && *left > 0)
            .map(|(_, left)| *left -= 1)
            .is_some();
        if !closes_outer && !matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' | '~') {
            break;
        }
        url = &url[..url.len() - last.len_utf8()];
    }
    url
}

/// True when `text` contains a question mark that is not part of a URL query string.
pub(crate) fn has_question_mark(text: &str) -> bool {
    let urls = url_spans(text);
    text.match_indices('?')
        .any(|(at, _)| !urls.iter().any(|url| url.contains(&at)))
}

/// Splits text into logical sentences while keeping decimal numbers and URLs intact.
pub fn split_sentences(text: &str) -> Vec<String> {
    text.lines()
        .flat_map(|line| {
            sentence_spans(line)
                .into_iter()
                .map(|span| line[span].to_owned())
        })
        .collect()
}

/// Byte ranges of the trimmed sentences in one line; only whitespace is left between them.
fn sentence_spans(line: &str) -> Vec<Range<usize>> {
    let mut urls = url_spans(line).into_iter().peekable();
    let mut spans = Vec::new();
    let mut push = |from: usize, to: usize| {
        let segment = &line[from..to];
        let trimmed = segment.trim();
        if !trimmed.is_empty() {
            let start = from + segment.len() - segment.trim_start().len();
            spans.push(start..start + trimmed.len());
        }
    };
    let mut start = 0usize;
    let mut chars = line.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        while urls.next_if(|url| url.end <= at).is_some() {}
        let is_end = matches!(c, '!' | '?' | '。') || (c == '.' && !is_decimal_or_domain(line, at));
        if !is_end || urls.peek().is_some_and(|url| url.contains(&at)) {
            continue;
        }
        let mut end = at + c.len_utf8();
        while let Some((next, closer)) =
            chars.next_if(|(_, c)| matches!(c, '.' | '!' | '?' | '"' | '\'' | ')'))
        {
            end = next + closer.len_utf8();
        }
        push(start, end);
        start = end;
    }
    push(start, line.len());
    spans
}

fn is_decimal_or_domain(line: &str, at: usize) -> bool {
    let prev = line[..at].chars().next_back();
    let next = line[at + 1..].chars().next();
    // Decimal / version / numbered-list marker (`1. `, `3.5`, `v1.2`) or domain (`a.com`).
    if prev.is_some_and(|p| p.is_ascii_digit())
        && next.is_some_and(|n| n.is_ascii_digit() || n.is_whitespace())
    {
        return true;
    }
    prev.is_some_and(|p| p.is_ascii_alphanumeric()) && next.is_some_and(|n| n.is_ascii_alphabetic())
}

/// Structure-preserving unit for `scrub` and `salvage`: numbered/bulleted lists stay grouped.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextUnit {
    pub text: String,
    pub is_list_block: bool,
    /// Byte range in the source text; only whitespace lies between consecutive units.
    pub range: Range<usize>,
}

/// Splits text into paragraph/sentence units while keeping contiguous numbered/bulleted lists atomic.
pub fn split_units(text: &str) -> Vec<TextUnit> {
    let mut units: Vec<TextUnit> = Vec::new();
    let mut in_list = false;
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        let start = offset + line.len() - line.trim_start().len();
        offset += line.len();
        let continues_list = in_list;
        in_list = is_list_line(trimmed);
        if in_list {
            if continues_list && let Some(list) = units.last_mut() {
                list.text.push('\n');
                list.text.push_str(trimmed);
                list.range.end = start + trimmed.len();
            } else {
                units.push(TextUnit {
                    text: trimmed.to_owned(),
                    is_list_block: true,
                    range: start..start + trimmed.len(),
                });
            }
            continue;
        }
        for span in sentence_spans(trimmed) {
            units.push(TextUnit {
                text: trimmed[span.clone()].to_owned(),
                is_list_block: false,
                range: start + span.start..start + span.end,
            });
        }
    }
    units
}

/// Rejoins the kept units of `text` with their original separators, so dropping one never rewrites the others.
pub(crate) fn join_kept(text: &str, units: &[TextUnit], keep: &[bool]) -> String {
    let newlines = |gap: &str| gap.matches('\n').count();
    let mut out = String::with_capacity(text.len());
    let mut gap = "";
    let mut previous_end = None;
    for (unit, keep) in units.iter().zip(keep) {
        if let Some(end) = previous_end {
            // Across dropped units, the widest break wins so paragraphs stay apart.
            let between = &text[end..unit.range.start];
            if newlines(between) >= newlines(gap) {
                gap = between;
            }
        }
        previous_end = Some(unit.range.end);
        if *keep {
            if !out.is_empty() {
                out.push_str(gap);
            }
            out.push_str(&text[unit.range.clone()]);
            gap = "";
        }
    }
    out
}

fn is_list_line(line: &str) -> bool {
    if line.starts_with("- ") || line.starts_with("* ") || line.starts_with("• ") {
        return true;
    }
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    i > 0 && i + 1 < bytes.len() && matches!(bytes[i], b'.' | b')') && bytes[i + 1] == b' '
}
