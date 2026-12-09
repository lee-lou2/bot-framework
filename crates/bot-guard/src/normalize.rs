//! Anti-evasion text canonicalization (NFKC, zero-width/bidi strip, homoglyph fold) and structure-preserving sentence/unit splitting.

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

/// Splits text into logical sentences while keeping decimal numbers and URLs intact.
pub fn split_sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let chars: Vec<char> = trimmed.chars().collect();
        let mut start = 0usize;
        let mut i = 0usize;
        while i < chars.len() {
            let c = chars[i];
            let is_end =
                matches!(c, '!' | '?' | '。') || (c == '.' && !is_decimal_or_url(&chars, i));
            if is_end {
                let mut end = i + 1;
                while end < chars.len() && matches!(chars[end], '.' | '!' | '?' | '"' | '\'' | ')')
                {
                    end += 1;
                }
                let seg: String = chars[start..end].iter().collect();
                let seg = seg.trim();
                if !seg.is_empty() {
                    out.push(seg.to_owned());
                }
                start = end;
                i = end;
                continue;
            }
            i += 1;
        }
        if start < chars.len() {
            let seg: String = chars[start..].iter().collect();
            let seg = seg.trim();
            if !seg.is_empty() {
                out.push(seg.to_owned());
            }
        }
    }
    out
}

fn is_decimal_or_url(chars: &[char], idx: usize) -> bool {
    let prev = idx.checked_sub(1).and_then(|i| chars.get(i)).copied();
    let next = chars.get(idx + 1).copied();
    // Decimal / version / numbered-list marker (`1. `, `3.5`, `v1.2`) or domain (`a.com`).
    if prev.is_some_and(|p| p.is_ascii_digit())
        && next.is_some_and(|n| n.is_ascii_digit() || n.is_whitespace())
    {
        return true;
    }
    if prev.is_some_and(|p| p.is_ascii_alphanumeric())
        && next.is_some_and(|n| n.is_ascii_alphabetic())
    {
        return true;
    }
    false
}

/// Structure-preserving unit for `scrub` and `salvage`: numbered/bulleted lists stay grouped.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextUnit {
    pub text: String,
    pub is_list_block: bool,
}

/// Splits text into paragraph/sentence units while keeping contiguous numbered/bulleted lists atomic.
pub fn split_units(text: &str) -> Vec<TextUnit> {
    let mut units = Vec::new();
    let mut list_buf: Vec<&str> = Vec::new();
    let flush_list = |buf: &mut Vec<&str>, out: &mut Vec<TextUnit>| {
        if !buf.is_empty() {
            out.push(TextUnit {
                text: buf.join("\n"),
                is_list_block: true,
            });
            buf.clear();
        }
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush_list(&mut list_buf, &mut units);
            continue;
        }
        if is_list_line(trimmed) {
            list_buf.push(trimmed);
        } else {
            flush_list(&mut list_buf, &mut units);
            for sent in split_sentences(trimmed) {
                units.push(TextUnit {
                    text: sent,
                    is_list_block: false,
                });
            }
        }
    }
    flush_list(&mut list_buf, &mut units);
    units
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
