//! Structural, markdown, target-script ratio, and trigram-Jaccard repetition guards.

use crate::{
    Severity, Violation,
    normalize::{NormalizedText, has_question_mark, split_sentences, url_spans},
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{cell::OnceCell, collections::BTreeSet, sync::OnceLock};

fn bold_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\*\*([^*\n]+)\*\*|__([^_\n]+)__").expect("bold regex"))
}

fn code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"`([^`\n]+)`").expect("inline code regex"))
}

fn md_link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\[([^\]]+)\]\((https?://[^)\s]+)\)").expect("md link regex"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetScript {
    Hangul,
    Latin,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StructureConfig {
    pub max_bubbles: Option<usize>,
    pub max_chars: Option<usize>,
    pub max_sentences: Option<usize>,
    #[serde(default)]
    pub forbid_markdown_tables_fences: bool,
    pub max_list_items: Option<usize>,
    #[serde(default)]
    pub target_script: Option<TargetScript>,
    #[serde(default = "default_script_ratio")]
    pub min_target_script_ratio: f64,
    /// When true and `target_script` is set, rejects stray foreign-script characters
    /// (e.g., Hiragana/Katakana/Han/Cyrillic/Arabic in Hangul output) while keeping Latin brand names.
    #[serde(default)]
    pub forbid_foreign_scripts: bool,
    /// When false, skips near-duplicate scrubbing, `repeat_sentence`, and `near_duplicate_reply`
    /// checks without enabling JSON-only `structured_output` mode.
    #[serde(default = "default_true")]
    pub check_duplicates: bool,
    #[serde(default = "default_jaccard")]
    pub near_dup_jaccard: f64,
    #[serde(default)]
    pub recent_bot_turns: Vec<String>,
    /// Regexes representing slots already answered by the user; re-asking triggers `repeat_question`.
    #[serde(default)]
    pub answered_slot_patterns: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn default_script_ratio() -> f64 {
    0.55
}

fn default_jaccard() -> f64 {
    0.78
}

impl Default for StructureConfig {
    fn default() -> Self {
        Self {
            max_bubbles: None,
            max_chars: None,
            max_sentences: None,
            forbid_markdown_tables_fences: false,
            max_list_items: None,
            target_script: None,
            min_target_script_ratio: 0.55,
            forbid_foreign_scripts: false,
            check_duplicates: true,
            near_dup_jaccard: 0.78,
            recent_bot_turns: Vec::new(),
            answered_slot_patterns: Vec::new(),
        }
    }
}

/// Deterministically strips mild inline markdown (`**bold**`, `__bold__`, `` `code` ``, `# ` headers)
/// while leaving fenced code blocks, tables, and multi-item lists intact for `scan_structure` to catch.
pub fn strip_mild_markdown(text: &str) -> String {
    let mut lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let cleaned = if trimmed.starts_with("```") || trimmed.starts_with('|') {
            line.to_owned()
        } else {
            let no_heading = trimmed
                .trim_start_matches('#')
                .strip_prefix(' ')
                .map_or(line, |rest| rest);
            let s1 = strip_outside_urls(bold_re(), no_heading);
            let s2 = code_re().replace_all(&s1, "$1");
            md_link_re().replace_all(&s2, "$1 ($2)").into_owned()
        };
        lines.push(cleaned);
    }
    lines.join("\n")
}

/// Replaces each match with its captured text unless a delimiter belongs to a URL (`…/a__b__c`).
fn strip_outside_urls(re: &Regex, line: &str) -> String {
    let urls = url_spans(line);
    let in_url = |at: usize| urls.iter().any(|url| url.contains(&at));
    let mut out = String::with_capacity(line.len());
    let (mut copied, mut from) = (0usize, 0usize);
    while let Some(caps) = re.captures_at(line, from) {
        let (Some(whole), Some(inner)) = (caps.get(0), caps.iter().skip(1).flatten().next()) else {
            break;
        };
        if in_url(whole.start()) || in_url(whole.end() - 1) {
            from = whole.start() + 1;
            continue;
        }
        out.push_str(&line[copied..whole.start()]);
        out.push_str(inner.as_str());
        (copied, from) = (whole.end(), whole.end());
    }
    out.push_str(&line[copied..]);
    out
}

/// Computes character-trigram Jaccard similarity on compact normalized strings.
pub fn trigram_jaccard(a: &str, b: &str) -> f64 {
    Wording::new(a).similarity(&Wording::new(b))
}

/// One text prepared for comparison with many others.
pub(crate) struct Wording {
    /// Sorted distinct character trigrams, 21 bits per character.
    grams: Vec<u64>,
    clean: String,
    facts: OnceCell<Vec<String>>,
}

impl Wording {
    pub(crate) fn new(text: &str) -> Self {
        let norm = NormalizedText::from_raw(text);
        Self {
            grams: trigrams(&norm.compact),
            clean: norm.clean,
            facts: OnceCell::new(),
        }
    }

    pub(crate) fn similarity(&self, other: &Self) -> f64 {
        if self.grams.is_empty() || other.grams.is_empty() {
            return 0.0;
        }
        let (mut i, mut j, mut inter) = (0, 0, 0usize);
        while let (Some(a), Some(b)) = (self.grams.get(i), other.grams.get(j)) {
            inter += usize::from(a == b);
            (i, j) = (i + usize::from(a <= b), j + usize::from(b <= a));
        }
        inter as f64 / (self.grams.len() + other.grams.len() - inter) as f64
    }

    /// Similar wording that also states the same facts; similar texts naming different ones are never duplicates.
    pub(crate) fn near_duplicate(&self, other: &Self, threshold: f64) -> bool {
        let (short, long) = if self.grams.len() <= other.grams.len() {
            (self.grams.len(), other.grams.len())
        } else {
            (other.grams.len(), self.grams.len())
        };
        // The similarity is at most `short / long`, so texts of very different length need no comparison.
        let reachable = short == 0 || short as f64 / long as f64 >= threshold;
        reachable && self.similarity(other) >= threshold && self.facts() == other.facts()
    }

    fn facts(&self) -> &[String] {
        self.facts.get_or_init(|| facts_in(&self.clean))
    }
}

fn token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[\p{N}A-Za-z_]+(?:[-./:@#][\p{N}A-Za-z_]+)*").expect("fact token regex")
    })
}

/// URLs, numbers, and identifiers (`SKU-9X`, `api.example.com`, `KRW`) in order of appearance.
fn facts_in(clean: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut from = 0usize;
    for url in url_spans(clean) {
        tokens.extend(identifiers(&clean[from..url.start]));
        tokens.push(clean[url.clone()].to_owned());
        from = url.end;
    }
    tokens.extend(identifiers(&clean[from..]));
    tokens
}

/// Skips plain words (`order`, `Order`); a digit, joiner, or other capital marks something specific.
fn identifiers(prose: &str) -> impl Iterator<Item = String> + '_ {
    token_re()
        .find_iter(prose)
        .map(|token| token.as_str())
        .filter(|token| {
            let capital = token.starts_with(|c: char| c.is_ascii_uppercase());
            let word = token.starts_with(|c: char| c.is_ascii_alphabetic())
                && token.chars().skip(1).all(|c| c.is_ascii_lowercase());
            !word || (capital && token.len() == 1)
        })
        .map(str::to_owned)
}

/// Distinct trigrams in ascending order; a text of one or two characters counts as a single gram.
fn trigrams(s: &str) -> Vec<u64> {
    /// Above every `char`, so a padded short text never equals a real trigram.
    const PAD: u64 = 0x1f_ffff;
    let mut chars: Vec<u64> = s.chars().map(|c| u64::from(u32::from(c))).collect();
    if chars.is_empty() {
        return Vec::new();
    }
    while chars.len() < 3 {
        chars.push(PAD);
    }
    let mut grams: Vec<u64> = chars
        .windows(3)
        .map(|w| w[0] << 42 | w[1] << 21 | w[2])
        .collect();
    grams.sort_unstable();
    grams.dedup();
    grams
}

/// Scans structural limits, heavy markdown, target script ratio, near-duplicate turns, and answered-slot loops.
pub fn scan_structure(bubbles: &[&str], cfg: &StructureConfig) -> Vec<Violation> {
    scan_structure_for_output(bubbles, cfg, false)
}

/// Scans structural limits; when `structured_output` is true, skips prose repetition checks that corrupt JSON/YAML.
pub(crate) fn scan_structure_for_output(
    bubbles: &[&str],
    cfg: &StructureConfig,
    structured_output: bool,
) -> Vec<Violation> {
    let mut out = Vec::new();
    let joined = bubbles
        .iter()
        .map(|b| b.trim())
        .filter(|b| !b.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    if joined.is_empty() {
        out.push(Violation {
            code: "empty_output".to_owned(),
            severity: Severity::Hard,
            detail: "empty_reply".to_owned(),
            rewrite_hint: "Provide a non-empty response.".to_owned(),
        });
        return out;
    }

    if let Some(max_b) = cfg.max_bubbles
        && bubbles.len() > max_b
    {
        out.push(Violation {
            code: "too_many_bubbles".to_owned(),
            severity: Severity::Salvageable,
            detail: format!("bubbles={}>max={max_b}", bubbles.len()),
            rewrite_hint: format!("Combine the reply into at most {max_b} messages."),
        });
    }

    let char_count = joined.chars().count();
    if let Some(max_c) = cfg.max_chars
        && char_count > max_c
    {
        out.push(Violation {
            code: "too_long".to_owned(),
            severity: Severity::Salvageable,
            detail: format!("chars={char_count}>max={max_c}"),
            rewrite_hint: format!("Shorten the reply to at most {max_c} characters."),
        });
    }

    let sentences = split_sentences(&joined);
    if let Some(max_s) = cfg.max_sentences
        && sentences.len() > max_s
    {
        out.push(Violation {
            code: "too_many_sentences".to_owned(),
            severity: Severity::Salvageable,
            detail: format!("sentences={}>max={max_s}", sentences.len()),
            rewrite_hint: format!("Keep the reply within {max_s} concise sentences."),
        });
    }

    if cfg.forbid_markdown_tables_fences {
        let has_fence = joined.contains("```");
        let has_table = joined
            .lines()
            .filter(|l| l.trim().starts_with('|') && l.trim().ends_with('|'))
            .count()
            >= 2;
        let list_items = joined
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                t.starts_with("- ") || t.starts_with("* ")
            })
            .count();
        let list_exceeded = cfg.max_list_items.is_some_and(|cap| list_items > cap);
        if has_fence || has_table || list_exceeded {
            out.push(Violation {
                code: "markdown_violation".to_owned(),
                severity: Severity::Salvageable,
                detail: "disallowed_markdown_structure".to_owned(),
                rewrite_hint:
                    "Write natural plain prose without code fences, tables, or long bullet lists."
                        .to_owned(),
            });
        }
    }

    if !structured_output && cfg.check_duplicates {
        // Intra-reply exact sentence repetition.
        let mut seen_sents: BTreeSet<(String, Vec<String>)> = BTreeSet::new();
        for s in &sentences {
            let norm = NormalizedText::from_raw(s);
            if norm.compact.chars().count() >= 10
                && !seen_sents.insert((norm.compact, facts_in(&norm.clean)))
            {
                out.push(Violation {
                    code: "repeat_sentence".to_owned(),
                    severity: Severity::Salvageable,
                    detail: s.chars().take(60).collect(),
                    rewrite_hint: "Remove duplicated sentences.".to_owned(),
                });
                break;
            }
        }

        // Near-duplicate check against recent assistant turns.
        if !cfg.recent_bot_turns.is_empty() {
            let reply = Wording::new(&joined);
            let mut recent = cfg.recent_bot_turns.iter().map(|prev| Wording::new(prev));
            if let Some(prev) = recent.find(|prev| reply.near_duplicate(prev, cfg.near_dup_jaccard))
            {
                out.push(Violation {
                    code: "near_duplicate_reply".to_owned(),
                    severity: Severity::Salvageable,
                    detail: format!("jaccard={:.2}", reply.similarity(&prev)),
                    rewrite_hint:
                        "Avoid repeating the previous reply; answer the new detail directly."
                            .to_owned(),
                });
            }
        }
    }

    // Answered-slot repeat-question guard.
    if !cfg.answered_slot_patterns.is_empty() {
        let question_sents: Vec<&String> = sentences
            .iter()
            .filter(|s| has_question_mark(s) || s.ends_with("가요") || s.ends_with("나요"))
            .collect();
        for pat in &cfg.answered_slot_patterns {
            if let Ok(re) = Regex::new(pat)
                && question_sents.iter().any(|q| re.is_match(q))
            {
                out.push(Violation {
                    code: "repeat_question_loop".to_owned(),
                    severity: Severity::Salvageable,
                    detail: "reasked_answered_slot".to_owned(),
                    rewrite_hint: "Do not re-ask information the user already provided.".to_owned(),
                });
                break;
            }
        }
    }

    // Target script ratio check (ignoring URLs, digits, and punctuation).
    if let Some(script) = cfg.target_script {
        let mut letters = 0usize;
        let mut target = 0usize;
        for c in joined.chars() {
            if c.is_alphabetic() {
                letters += 1;
                let matched = match script {
                    TargetScript::Hangul => ('가'..='힣').contains(&c),
                    TargetScript::Latin => c.is_ascii_alphabetic(),
                };
                if matched {
                    target += 1;
                }
            }
        }
        if letters >= 12 && (target as f64 / letters as f64) < cfg.min_target_script_ratio {
            out.push(Violation {
                code: "target_script_mismatch".to_owned(),
                severity: Severity::Hard,
                detail: format!("ratio={:.2}", target as f64 / letters as f64),
                rewrite_hint: "Respond in the expected customer language.".to_owned(),
            });
        }
        if cfg.forbid_foreign_scripts && has_foreign_script(&joined, script) {
            out.push(Violation {
                code: "foreign_script_leak".to_owned(),
                severity: Severity::Hard,
                detail: "unexpected_foreign_script".to_owned(),
                rewrite_hint:
                    "Remove stray foreign-script characters and write strictly in the target language."
                        .to_owned(),
            });
        }
    }

    out
}

fn is_latin_letter(c: char) -> bool {
    c.is_ascii_alphabetic()
        || matches!(
            c,
            '\u{00C0}'..='\u{00D6}'
                | '\u{00D8}'..='\u{00F6}'
                | '\u{00F8}'..='\u{024F}'
                | '\u{1E00}'..='\u{1EFF}'
        )
}

fn is_hangul_letter(c: char) -> bool {
    matches!(
        c,
        '\u{AC00}'..='\u{D7A3}' | '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}'
    )
}

/// Allowlist-based foreign-script check: any alphabetic character outside the allowed script family
/// (including CJK/Han supplemental planes like U+20BB7, Hiragana, Katakana, Lao, Thai, Cyrillic,
/// Arabic, Greek, Hebrew, Devanagari, etc.) is rejected.
fn has_foreign_script(text: &str, target: TargetScript) -> bool {
    text.chars().any(|c| {
        if !c.is_alphabetic() {
            return false;
        }
        match target {
            TargetScript::Hangul => !(is_hangul_letter(c) || is_latin_letter(c)),
            TargetScript::Latin => !is_latin_letter(c),
        }
    })
}
