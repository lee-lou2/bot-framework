//! Words a memory query and a stored note are compared by: identifiers, content words with their Korean variants, and character trigrams.

use std::collections::HashSet;

const MAX_CODE_TOKENS: usize = 8;
/// Enough for every content word of a query at the length cap.
const MAX_NORMAL_TOKENS: usize = 64;

const KO_PARTICLES: &[&str] = &[
    "에서는",
    "으로는",
    "에게는",
    "한테서",
    "에서",
    "으로",
    "에게",
    "한테",
    "까지",
    "부터",
    "이랑",
    "이나",
    "이라",
    "께서",
    "처럼",
    "보다",
    "마다",
    "은",
    "는",
    "이",
    "가",
    "을",
    "를",
    "의",
    "에",
    "로",
    "와",
    "과",
    "도",
    "만",
    "랑",
    "께",
];

/// Verb and copula endings, longest first, so a word as asked finds the note's plain form.
const KO_ENDINGS: &[&str] = &[
    "이었더라",
    "였더라",
    "었더라",
    "이었지",
    "이었어",
    "이에요",
    "하려면",
    "었지",
    "였지",
    "였어",
    "했지",
    "했어",
    "했던",
    "하는",
    "하게",
    "하기",
    "더라",
    "해서",
    "해야",
    "할까",
    "이야",
    "예요",
    "네요",
    "인가",
    "인지",
    "야",
];

/// Question words, request verbs, and talk that says nothing about which note is wanted.
const KO_STOPWORDS: &[&str] = &[
    "감사",
    "감사합니다",
    "거기",
    "거야",
    "건데",
    "계속",
    "고마워",
    "고마워요",
    "관련",
    "그거",
    "그게",
    "그냥",
    "그래서",
    "그런데",
    "그럼",
    "그리고",
    "근데",
    "내가",
    "내용",
    "내일",
    "누구",
    "누가",
    "다른",
    "다시",
    "다음",
    "대한",
    "대해",
    "며칠",
    "말고",
    "말이야",
    "말인데",
    "말한",
    "말해",
    "무슨",
    "무엇",
    "방금",
    "보여",
    "부탁",
    "설명",
    "설명해",
    "수고",
    "수고했어요",
    "아까",
    "아침이에요",
    "안녕",
    "안녕하세요",
    "알려",
    "어느",
    "어디",
    "어때",
    "어떤",
    "어떻게",
    "어떻게든",
    "어제",
    "언제",
    "가장",
    "날이",
    "날짜",
    "요일",
    "제일",
    "얼마",
    "여기",
    "오늘",
    "왜",
    "요약",
    "요약해",
    "요즘",
    "우리",
    "이거",
    "이게",
    "이번",
    "이제",
    "있나",
    "있어",
    "있잖아",
    "있지",
    "저기",
    "저거",
    "정말",
    "제가",
    "좋은",
    "지금",
    "지난",
    "진짜",
    "뭐",
    "뭐야",
    "뭐지",
    "뭔지",
    "몇",
    "혹시",
    "확인",
    "없나",
    "없어",
    "앞으로",
    "어디지",
    "언제지",
    "누구지",
    "있",
    "없",
    "했",
    "였지",
    "하는",
    "해야",
    "했던",
];

const STOPWORDS: &[&str] = &[
    "about", "after", "all", "also", "am", "an", "and", "any", "are", "as", "at", "be", "been",
    "before", "being", "but", "by", "can", "could", "did", "do", "does", "for", "from", "give",
    "had", "has", "have", "he", "her", "his", "how", "if", "in", "into", "is", "it", "its", "just",
    "may", "me", "might", "my", "no", "not", "of", "on", "or", "our", "over", "please", "she",
    "should", "show", "so", "some", "tell", "that", "the", "their", "them", "these", "they",
    "this", "those", "to", "us", "very", "was", "we", "were", "what", "when", "where", "which",
    "who", "why", "will", "with", "would", "yes", "you", "your",
];

fn is_hangul(c: char) -> bool {
    ('\u{ac00}'..='\u{d7a3}').contains(&c)
}

fn is_code_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/' | '.' | '#')
}

fn is_stopword(tok: &str) -> bool {
    STOPWORDS.binary_search(&tok).is_ok()
}

/// A request such as "send it" rather than a subject.
fn is_command(tok: &str) -> bool {
    ["줘", "줘요", "주세요", "줄래", "주라", "해라"]
        .iter()
        .any(|end| tok.ends_with(end))
}

/// Korean words that never select a note, whether bare or with a particle or ending attached.
fn is_korean_filler(tok: &str) -> bool {
    let stripped = [KO_PARTICLES, KO_ENDINGS]
        .into_iter()
        .filter_map(|suffixes| suffixes.iter().find_map(|suf| tok.strip_suffix(suf)));
    is_command(tok)
        || std::iter::once(tok)
            .chain(stripped)
            .any(|form| KO_STOPWORDS.contains(&form))
}

/// Splits a query into high-specificity identifier/code tokens and content word tokens.
pub(crate) fn extract_tokens(query: &str) -> (Vec<String>, Vec<String>) {
    let mut code_ids = Vec::new();
    let mut raw_normal = Vec::new();
    let mut chars = query.char_indices().peekable();
    while let Some(&(start, ch)) = chars.peek() {
        if is_code_char(ch) {
            let mut end = start;
            while let Some(&(idx, c)) = chars.peek() {
                if !is_code_char(c) {
                    break;
                }
                end = idx + c.len_utf8();
                chars.next();
            }
            let raw = query[start..end].trim_matches('.');
            if raw.chars().count() < 2 {
                continue;
            }
            let lower = raw.to_ascii_lowercase();
            let has_punct = raw.bytes().any(|b| matches!(b, b'_' | b'-' | b'/' | b'#'));
            let has_alnum = raw.bytes().any(|b| b.is_ascii_alphanumeric());
            let all_digits = raw.bytes().all(|b| b.is_ascii_digit());
            let mixed_upper_digit = raw.bytes().any(|b| b.is_ascii_uppercase())
                && raw.bytes().any(|b| b.is_ascii_digit());
            let is_code = (raw.len() >= 4 && has_punct && has_alnum)
                || (raw.len() >= 4 && all_digits)
                || (raw.len() >= 4 && mixed_upper_digit);
            if is_code {
                if code_ids.len() < MAX_CODE_TOKENS && !code_ids.contains(&lower) {
                    code_ids.push(lower);
                }
            } else if raw_normal.len() < MAX_NORMAL_TOKENS && !raw_normal.contains(&lower) {
                raw_normal.push(lower);
            }
        } else if ch.is_alphanumeric() {
            let mut end = start;
            while let Some(&(idx, c)) = chars.peek() {
                if !c.is_alphanumeric() || is_code_char(c) {
                    break;
                }
                end = idx + c.len_utf8();
                chars.next();
            }
            let lower = query[start..end].to_lowercase();
            if lower.chars().count() >= 2
                && raw_normal.len() < MAX_NORMAL_TOKENS
                && !raw_normal.contains(&lower)
            {
                raw_normal.push(lower);
            }
        } else {
            chars.next();
        }
    }
    raw_normal.retain(|t| !is_korean_filler(t));
    let filtered: Vec<String> = raw_normal
        .iter()
        .filter(|t| !is_stopword(t))
        .cloned()
        .collect();
    // A query of English stopwords alone still searches for them.
    let normal = if filtered.is_empty() && code_ids.is_empty() {
        raw_normal
    } else {
        filtered
    };
    (code_ids, normal)
}

/// The word, plus its form without one trailing particle and without one verb ending; pure Hangul of 3+ syllables only.
/// The shortest form comes last, and no stem shrinks to a single syllable, which would match almost anything.
pub(crate) fn token_variants(tok: &str) -> Vec<String> {
    let mut out = vec![tok.to_owned()];
    if tok.chars().all(is_hangul) && tok.chars().count() >= 3 {
        for suffixes in [KO_PARTICLES, KO_ENDINGS] {
            let stem = suffixes
                .iter()
                .find_map(|suf| tok.strip_suffix(suf))
                .filter(|stem| stem.chars().count() >= 2);
            if let Some(stem) = stem
                && !out.iter().any(|seen| seen == stem)
            {
                out.push(stem.to_owned());
            }
        }
    }
    out
}

/// Whole-word match for ASCII tokens (prevents `"in"` matching `"morning"` or `"scheduled"` matching `"schedule"`).
pub(crate) fn contains_token(body_lower: &str, token: &str) -> bool {
    if !token.is_ascii() {
        return body_lower.contains(token);
    }
    let bytes = body_lower.as_bytes();
    let len = token.len();
    let mut start = 0;
    while let Some(rel) = body_lower[start..].find(token) {
        let pos = start + rel;
        let end = pos + len;
        let left_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn push_word_trigrams(word: &str, char_buf: &mut Vec<char>, out: &mut HashSet<[char; 3]>) {
    char_buf.clear();
    char_buf.push(' ');
    char_buf.push(' ');
    char_buf.extend(word.chars());
    char_buf.push(' ');
    for win in char_buf.windows(3) {
        out.insert([win[0], win[1], win[2]]);
    }
}

pub(crate) fn query_trigrams(
    code_ids: &[String],
    variant_sets: &[Vec<String>],
) -> HashSet<[char; 3]> {
    let mut out = HashSet::new();
    let mut char_buf = Vec::new();
    for code in code_ids {
        push_word_trigrams(code, &mut char_buf, &mut out);
    }
    for vars in variant_sets {
        if let Some(stem) = vars.last() {
            push_word_trigrams(stem, &mut char_buf, &mut out);
        }
    }
    out
}

/// Locale-independent Unicode character-trigram containment similarity in `[0.0, 1.0]`.
pub(crate) fn trigram_word_sim_with(
    q_trigrams: &HashSet<[char; 3]>,
    body_lower: &str,
    char_buf: &mut Vec<char>,
    body_trigrams: &mut HashSet<[char; 3]>,
) -> f32 {
    if q_trigrams.is_empty() {
        return 0.0;
    }
    body_trigrams.clear();
    for word in body_lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        push_word_trigrams(word, char_buf, body_trigrams);
    }
    let hits = q_trigrams
        .iter()
        .filter(|g| body_trigrams.contains(*g))
        .count();
    hits as f32 / q_trigrams.len() as f32
}

#[cfg(test)]
fn trigram_word_sim(q_trigrams: &HashSet<[char; 3]>, body_lower: &str) -> f32 {
    let (mut char_buf, mut body_trigrams) = (Vec::new(), HashSet::new());
    trigram_word_sim_with(q_trigrams, body_lower, &mut char_buf, &mut body_trigrams)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_tokens_splits_code_identifiers_and_korean_words() {
        let (codes, words) =
            extract_tokens("지난주에 발생한 ERR_LEASE_4092 티켓 PAY-8841 포트 55432 해결");
        assert_eq!(codes, ["err_lease_4092", "pay-8841", "55432"]);
        assert!(words.contains(&"지난주에".to_owned()));
        assert!(words.contains(&"티켓".to_owned()));
        assert_eq!(token_variants("지난주에"), ["지난주에", "지난주"]);
        assert_eq!(token_variants("클라이밍은"), ["클라이밍은", "클라이밍"]);
        assert_eq!(token_variants("scheduled"), ["scheduled"]);
    }

    #[test]
    fn stopwords_ascii_boundaries_and_unicode_trigrams_behave_cleanly() {
        assert!(STOPWORDS.windows(2).all(|w| w[0] < w[1]));
        let (codes, words) =
            extract_tokens("USER-QUESTION-9034 Tell me today's agenda and coffee plans");
        assert_eq!(codes, ["user-question-9034"]);
        assert!(words.contains(&"coffee".to_owned()));
        assert!(!words.contains(&"tell".to_owned()));
        assert!(!words.contains(&"and".to_owned()));

        assert!(contains_token("drink coffee only", "coffee"));
        assert!(!contains_token(
            "today's schedule has a meeting",
            "scheduled"
        ));
        assert!(!contains_token("morning coffee", "in"));
        assert!(contains_token("매주 수요일 클라이밍 짐", "클라이밍"));

        let q = query_trigrams(&[], &[vec!["클라이밍".into()]]);
        assert!(trigram_word_sim(&q, "매주 수요일 클라이밍 짐에 간다") > 0.9);
        assert_eq!(trigram_word_sim(&q, "오늘 서울 날씨"), 0.0);
    }

    fn words(query: &str) -> Vec<String> {
        extract_tokens(query).1
    }

    #[test]
    fn question_words_small_talk_and_commands_are_not_searched_for() {
        for query in [
            "안녕하세요",
            "좋은 아침이에요",
            "이 글 발송해줘",
            "방금 말한 거 다시 설명해 줘",
            "그거 언제였지? 누구야, 어디였더라?",
            "이거 알려 주세요",
        ] {
            assert!(words(query).is_empty(), "{query}: {:?}", words(query));
        }
        assert_eq!(words("회의 언제였지?"), ["회의"]);
        assert_eq!(words("who is it for"), ["who", "is", "it", "for"]);
    }

    #[test]
    fn verb_endings_and_particles_leave_the_stem() {
        for (word, stem) in [
            ("촬영하는", "촬영"),
            ("주문하는", "주문"),
            ("회식이었지", "회식"),
            ("마감이야", "마감"),
            ("횟집보다", "횟집"),
            ("담당한테", "담당"),
        ] {
            assert!(
                token_variants(word).contains(&stem.to_owned()),
                "{word}: {:?}",
                token_variants(word)
            );
        }
        // A stem never shrinks to a single syllable, which would match almost anything.
        assert_eq!(token_variants("지하야"), ["지하야", "지하"]);
        assert_eq!(token_variants("차야"), ["차야"]);
    }

    #[test]
    fn a_long_message_keeps_the_words_at_its_end() {
        let filler: Vec<String> = (0..30).map(|n| format!("단어{n}번")).collect();
        let query = format!("{} 워크숍", filler.join(" "));
        assert!(words(&query).contains(&"워크숍".to_owned()));
    }
}
