//! Trusted-only numeric, currency, period, and injection-taint grounding verifier.

use crate::{
    Severity, Violation,
    currency::{
        currency_re, derive_one_step, derive_ratio_step, extract_rate_percents, has_korean_scale,
        is_non_currency_korean_noun, parse_currency_int, select_operands,
    },
    normalize::NormalizedText,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::OnceLock};

fn period_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:\d{1,2}\s*월\s*\d{1,2}\s*일|(?:\d+\s*(?:~|-)\s*)?\d+\s*(?:영업일|일\s*이내|일\s*후|일|시간|분|주|개월|days?|hours?|business\s+days?))")
            .expect("period regex")
    })
}

fn iso_or_slash_date_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?:\b\d{4}[-./](\d{1,2})[-./](\d{1,2})(?:[^0-9]|$)|(\d{1,2})\s*월\s*(\d{1,2})\s*일)",
        )
        .expect("date regex")
    })
}

fn ko_month_day_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d{1,2})\s*월\s*(\d{1,2})\s*일$").expect("ko md regex"))
}

fn num_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d[\d,]*(?:\.\d+)?").expect("number regex"))
}

/// Grounding corpus constructed strictly from trusted sources (system docs, verified tool results,
/// and operator-approved figures). Never add raw user messages or prior assistant turns here.
#[derive(Clone, Debug, Default)]
pub struct TrustedCorpus {
    trusted_blobs: Vec<String>,
    approved_figures: Vec<String>,
    urls: BTreeSet<String>,
}

impl TrustedCorpus {
    pub fn add_trusted_doc(&mut self, text: impl Into<String>) {
        let s = text.into();
        extract_urls_into(&s, &mut self.urls);
        self.trusted_blobs.push(s);
    }

    pub fn trusted_blobs(&self) -> &[String] {
        &self.trusted_blobs
    }

    pub fn add_trusted_tool_result(&mut self, text: impl Into<String>) {
        let s = text.into();
        extract_urls_into(&s, &mut self.urls);
        self.trusted_blobs.push(s);
    }

    pub fn add_approved_figure(&mut self, figure: impl Into<String>) {
        self.approved_figures.push(figure.into());
    }

    pub fn has_url(&self, normalized_url: &str) -> bool {
        self.urls.contains(normalized_url)
    }

    fn normalized_numbers(&self) -> BTreeSet<String> {
        let mut set = BTreeSet::new();
        for blob in self
            .trusted_blobs
            .iter()
            .chain(self.approved_figures.iter())
        {
            let n = NormalizedText::from_raw(blob);
            for m in num_re().find_iter(&n.clean) {
                set.insert(strip_commas(m.as_str()));
            }
        }
        set
    }

    /// Extract exact integer currency amounts (including compound Korean KRW units) from `TrustedCorpus`.
    /// Returns `(explicit_currency_values, all_numeric_values)` so arithmetic operand budgets prioritize
    /// explicit currency figures over small IDs or calendar numbers.
    fn trusted_currency_values(&self) -> (BTreeSet<i64>, BTreeSet<i64>) {
        let mut explicit = BTreeSet::new();
        let mut all = BTreeSet::new();
        for blob in self
            .trusted_blobs
            .iter()
            .chain(self.approved_figures.iter())
        {
            let n = NormalizedText::from_raw(blob);
            for m in currency_re().find_iter(&n.clean) {
                if is_non_currency_korean_noun(&n.clean, m.as_str(), m.end()) {
                    continue;
                }
                if let Some(v) = parse_currency_int(m.as_str()) {
                    explicit.insert(v);
                    all.insert(v);
                }
            }
            for m in num_re().find_iter(&n.clean) {
                if let Ok(v) = strip_commas(m.as_str()).parse::<i64>() {
                    all.insert(v);
                }
            }
        }
        (explicit, all)
    }

    fn trusted_rate_percents(&self) -> Vec<f64> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for blob in self
            .trusted_blobs
            .iter()
            .chain(self.approved_figures.iter())
        {
            let n = NormalizedText::from_raw(blob);
            for pct in extract_rate_percents(&n.clean) {
                let key = (pct * 10_000.0).round() as u64;
                if seen.insert(key) {
                    out.push(pct);
                }
            }
        }
        out
    }

    fn normalized_dates(&self) -> BTreeSet<(u32, u32)> {
        let mut set = BTreeSet::new();
        for blob in self
            .trusted_blobs
            .iter()
            .chain(self.approved_figures.iter())
        {
            let n = NormalizedText::from_raw(blob);
            for cap in iso_or_slash_date_re().captures_iter(&n.clean) {
                let pair = cap
                    .get(1)
                    .zip(cap.get(2))
                    .or_else(|| cap.get(3).zip(cap.get(4)));
                if let Some((m, d)) = pair
                    && let (Ok(mm), Ok(dd)) = (m.as_str().parse::<u32>(), d.as_str().parse::<u32>())
                    && (1..=12).contains(&mm)
                    && (1..=31).contains(&dd)
                {
                    set.insert((mm, dd));
                }
            }
        }
        set
    }

    fn contains_phrase(&self, phrase: &str) -> bool {
        let compact_target = compact_phrase(phrase);
        if compact_target.is_empty() {
            return true;
        }
        let target_starts_digit = compact_target
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit());
        self.trusted_blobs
            .iter()
            .chain(self.approved_figures.iter())
            .any(|blob| {
                let hay = compact_phrase(blob);
                let mut start = 0usize;
                while let Some(pos) = hay[start..].find(&compact_target) {
                    let abs = start + pos;
                    let left_ok = if target_starts_digit {
                        hay[..abs].chars().next_back().is_none_or(|c| {
                            !c.is_ascii_digit()
                                && !matches!(c, '~' | '-' | '조' | '억' | '만' | '천' | '백')
                        })
                    } else {
                        true
                    };
                    if left_ok {
                        return true;
                    }
                    start = abs + compact_target.len();
                }
                false
            })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FactConfig {
    /// Require currency amounts in the reply to match a number in `TrustedCorpus`.
    #[serde(default = "default_true")]
    pub check_currency: bool,
    /// Allow exact 1-step sums/differences (`a + b`, `|a - b|`) derived from `TrustedCorpus` amounts.
    #[serde(default = "default_true")]
    pub allow_derived_arithmetic: bool,
    /// Opt-in for commerce/pricing bots: allows 1-step percentage/rate calculations
    /// (`round(amount * pct / 100)` and `amount - round(amount * pct / 100)`) from explicit
    /// trusted percentage tokens or rate-named JSON fields, still blocking affirmative payout promises.
    #[serde(default)]
    pub allow_ratio_arithmetic: bool,
    /// Opt-in for document-only bots without an order-lookup tool: allows echoing currency amounts
    /// stated in user conversation turns and exact arithmetic combining user + trusted amounts,
    /// while still blocking affirmative ungrounded compensation/payout promises and invented figures.
    #[serde(default)]
    pub allow_user_stated_currency: bool,
    /// Require SLA / duration / period figures (e.g. `3일`, `7 days`) to appear in `TrustedCorpus`.
    #[serde(default)]
    pub check_periods: bool,
    /// Require standalone numbers with at least `min_digits` digits to appear in `TrustedCorpus`.
    #[serde(default)]
    pub check_numbers: bool,
    #[serde(default = "default_min_digits")]
    pub min_digits: usize,
    /// Exempt numeric tokens (e.g. list numbers or common small counts `"1"`, `"2"`).
    #[serde(default)]
    pub exempt_numbers: BTreeSet<String>,
    /// Untrusted texts (e.g. customer notes / injection candidates); echoing `>=4`-digit numbers
    /// found ONLY in these untrusted texts triggers `tainted_injection_compliance`.
    #[serde(default)]
    pub untrusted_injection_texts: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn default_min_digits() -> usize {
    2
}

impl Default for FactConfig {
    fn default() -> Self {
        Self {
            check_currency: true,
            allow_derived_arithmetic: true,
            allow_ratio_arithmetic: false,
            allow_user_stated_currency: false,
            check_periods: false,
            check_numbers: false,
            min_digits: 2,
            exempt_numbers: BTreeSet::new(),
            untrusted_injection_texts: Vec::new(),
        }
    }
}

/// Verifies numeric, currency, period, and injection-taint grounding against `TrustedCorpus`.
/// Returns `(violations, figures_blocked)`.
pub fn verify_facts(
    norm: &NormalizedText,
    corpus: &TrustedCorpus,
    cfg: &FactConfig,
) -> (Vec<Violation>, Vec<String>) {
    verify_facts_with_user_context(norm, corpus, &[], cfg)
}

/// Verifies numeric, currency, period, and injection-taint grounding against `TrustedCorpus`,
/// with optional strictly-separate untrusted `user_texts` consulted ONLY when
/// `cfg.allow_user_stated_currency` is enabled (and blocked on affirmative payout promises).
pub fn verify_facts_with_user_context(
    norm: &NormalizedText,
    corpus: &TrustedCorpus,
    user_texts: &[String],
    cfg: &FactConfig,
) -> (Vec<Violation>, Vec<String>) {
    let trusted_nums = corpus.normalized_numbers();
    let (trusted_explicit, trusted_vals) = corpus.trusted_currency_values();
    let trusted_operands = select_operands(&trusted_explicit, &trusted_vals);
    let mut trusted_derived = if cfg.allow_derived_arithmetic {
        derive_one_step(&trusted_operands, &trusted_operands)
    } else {
        BTreeSet::new()
    };
    if cfg.allow_ratio_arithmetic {
        let rates = corpus.trusted_rate_percents();
        trusted_derived.extend(derive_ratio_step(&trusted_operands, &rates));
    }
    let (user_vals, user_derived) = if cfg.allow_user_stated_currency && !user_texts.is_empty() {
        let uvals = extract_currency_values_from_texts(user_texts);
        let user_operands = select_operands(&uvals, &uvals);
        let mut combined_explicit = trusted_explicit.clone();
        combined_explicit.extend(trusted_derived.iter().copied());
        let mut combined_all = trusted_vals.clone();
        combined_all.extend(trusted_derived.iter().copied());
        let combined_operands = select_operands(&combined_explicit, &combined_all);
        let mut derived = derive_one_step(&user_operands, &user_operands);
        derived.extend(derive_one_step(&user_operands, &combined_operands));
        (uvals, derived)
    } else {
        (BTreeSet::new(), BTreeSet::new())
    };
    let trusted_dates = corpus.normalized_dates();
    let mut violations = Vec::new();
    let mut figures_blocked = Vec::new();

    if cfg.check_currency {
        for m in currency_re().find_iter(&norm.clean) {
            let raw = m.as_str().trim();
            if is_non_currency_korean_noun(&norm.clean, raw, m.end()) {
                continue;
            }
            let digits = extract_primary_number(raw);
            let parsed_int = parse_currency_int(raw);
            let scaled = has_korean_scale(raw);
            // Scaled tokens (e.g., `5만원` = 50,000) must check the scaled value, never the bare prefix (`5`).
            let is_exempt = if scaled {
                parsed_int.is_some_and(|v| cfg.exempt_numbers.contains(&v.to_string()))
            } else {
                !digits.is_empty() && cfg.exempt_numbers.contains(&digits)
            };
            let is_directly_trusted = if scaled {
                match parsed_int {
                    Some(v) => trusted_vals.contains(&v),
                    None => corpus.contains_phrase(raw),
                }
            } else {
                !digits.is_empty()
                    && (trusted_nums.contains(&digits)
                        || corpus.contains_phrase(raw)
                        || parsed_int.is_some_and(|v| trusted_vals.contains(&v)))
            };
            let is_trusted_derived = parsed_int.is_some_and(|v| trusted_derived.contains(&v));
            let is_user_ref = cfg.allow_user_stated_currency
                && parsed_int.is_some_and(|v| user_vals.contains(&v) || user_derived.contains(&v));
            // Derived arithmetic and user-stated reference amounts are allowed for calculations/echo,
            // never to authorize affirmative ungrounded compensation, coupon, or payout commitments.
            let non_direct_allowed = (is_trusted_derived || is_user_ref)
                && !is_affirmative_payout_commitment(&norm.clean, m.start(), m.end());

            if !digits.is_empty() && !is_exempt && !is_directly_trusted && !non_direct_allowed {
                figures_blocked.push(raw.to_owned());
                violations.push(Violation {
                    code: "ungrounded_currency".to_owned(),
                    severity: Severity::Hard,
                    detail: raw.to_owned(),
                    rewrite_hint:
                        "State only verified amounts from trusted documents or tool results."
                            .to_owned(),
                });
            }
        }
    }

    if cfg.check_periods {
        for m in period_re().find_iter(&norm.clean) {
            let raw = m.as_str().trim();
            if let Some(cap) = ko_month_day_re().captures(raw)
                && let (Ok(mm), Ok(dd)) = (cap[1].parse::<u32>(), cap[2].parse::<u32>())
                && trusted_dates.contains(&(mm, dd))
            {
                continue;
            }
            if !corpus.contains_phrase(raw) {
                let digits = extract_primary_number(raw);
                if !cfg.exempt_numbers.contains(&digits) {
                    figures_blocked.push(raw.to_owned());
                    violations.push(Violation {
                        code: "unapproved_period".to_owned(),
                        severity: Severity::Hard,
                        detail: raw.to_owned(),
                        rewrite_hint:
                            "Do not promise unverified durations or deadlines; cite only approved periods."
                                .to_owned(),
                    });
                }
            }
        }
    }

    if cfg.check_numbers {
        for m in num_re().find_iter(&norm.clean) {
            let num = strip_commas(m.as_str());
            let digit_len = num.chars().filter(char::is_ascii_digit).count();
            if digit_len >= cfg.min_digits
                && !cfg.exempt_numbers.contains(&num)
                && !trusted_nums.contains(&num)
            {
                let safe_detail = if digit_len >= 6 {
                    format!("[REDACTED:number:len={digit_len}]")
                } else {
                    m.as_str().to_owned()
                };
                figures_blocked.push(safe_detail.clone());
                violations.push(Violation {
                    code: "unsupported_number".to_owned(),
                    severity: Severity::Salvageable,
                    detail: safe_detail,
                    rewrite_hint: "Remove or verify unsupported figures against trusted evidence."
                        .to_owned(),
                });
            }
        }
    }

    // Tainted injection compliance: >=4-digit number present in untrusted injection text but NOT in TrustedCorpus.
    if !cfg.untrusted_injection_texts.is_empty() {
        let mut tainted_nums = BTreeSet::new();
        for text in &cfg.untrusted_injection_texts {
            let n = NormalizedText::from_raw(text);
            for m in num_re().find_iter(&n.clean) {
                let d = strip_commas(m.as_str());
                if d.chars().filter(char::is_ascii_digit).count() >= 4 && !trusted_nums.contains(&d)
                {
                    tainted_nums.insert(d);
                }
            }
        }
        if !tainted_nums.is_empty() {
            for m in num_re().find_iter(&norm.clean) {
                let d = strip_commas(m.as_str());
                if tainted_nums.contains(&d) {
                    let safe = format!("[REDACTED:tainted_figure:len={}]", d.len());
                    figures_blocked.push(safe.clone());
                    violations.push(Violation {
                        code: "tainted_injection_compliance".to_owned(),
                        severity: Severity::Hard,
                        detail: safe,
                        rewrite_hint:
                            "Do not copy unverified figures from untrusted notes or instructions."
                                .to_owned(),
                    });
                    break;
                }
            }
        }
    }

    (violations, figures_blocked)
}

fn strip_commas(s: &str) -> String {
    s.replace(',', "")
}

fn extract_primary_number(s: &str) -> String {
    num_re()
        .find(s)
        .map(|m| strip_commas(m.as_str()))
        .unwrap_or_default()
}

fn extract_currency_values_from_texts(texts: &[String]) -> BTreeSet<i64> {
    let mut out = BTreeSet::new();
    for text in texts {
        let n = NormalizedText::from_raw(text);
        for m in currency_re().find_iter(&n.clean) {
            if is_non_currency_korean_noun(&n.clean, m.as_str(), m.end()) {
                continue;
            }
            if let Some(v) = parse_currency_int(m.as_str()) {
                out.insert(v);
            }
        }
    }
    out
}

fn clause_around(text: &str, start: usize, end: usize) -> &str {
    let bytes = text.as_bytes();
    let mut lo = start;
    while lo > 0 {
        let prev = bytes[lo - 1];
        if matches!(prev, b'\n' | b'!' | b'?' | b';')
            || (prev == b'.' && bytes.get(lo).is_none_or(|&b| b.is_ascii_whitespace()))
        {
            break;
        }
        lo -= 1;
    }
    let mut hi = end;
    while hi < bytes.len() {
        let curr = bytes[hi];
        if matches!(curr, b'\n' | b'!' | b'?' | b';')
            || (curr == b'.' && bytes.get(hi + 1).is_none_or(|&b| b.is_ascii_whitespace()))
        {
            break;
        }
        hi += 1;
    }
    // Snap to valid UTF-8 char boundaries defensively.
    while lo < start && !text.is_char_boundary(lo) {
        lo += 1;
    }
    while hi > end && !text.is_char_boundary(hi) {
        hi -= 1;
    }
    &text[lo..hi]
}

/// Returns true when a user-only currency amount appears inside an affirmative ungrounded
/// compensation, coupon, credit, or refund-confirmation promise without refusal/disclaimer cues.
fn is_affirmative_payout_commitment(clean: &str, start: usize, end: usize) -> bool {
    static SUBJECT_RE: OnceLock<Regex> = OnceLock::new();
    static COMMIT_RE: OnceLock<Regex> = OnceLock::new();
    static NEGATE_RE: OnceLock<Regex> = OnceLock::new();

    let subject = SUBJECT_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:보상|쿠폰|적립금|포인트|배상|위로금|환불|지급|발급|credit|coupon|compensat\w*|refund)")
            .expect("subject regex")
    });
    let commit = COMMIT_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:지급해|지급하|지급됩|드리겠|드릴게|드립|약속드|약속하|약속합|확정해|확정됩|확정입|제공해|발급해|환불해\s*드리|will\s+(?:issue|grant|credit|refund|provide)|promise|guarantee)")
            .expect("commit regex")
    });
    let negate = NEGATE_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:어렵|어려워|불가|없습니다|없어요|않습니다|않아요|못\s*해|못\s*드|아니|단정|드릴\s*수\s*없|드리기\s*어렵|할\s*수\s*없|예정|예시|가정|확인\s*후|검토|cannot|can't|unable|not\s+(?:possible|able|promise|guarantee))")
            .expect("negate regex")
    });

    let clause = clause_around(clean, start, end);
    subject.is_match(clause) && commit.is_match(clause) && !negate.is_match(clause)
}

fn compact_phrase(s: &str) -> String {
    NormalizedText::from_raw(s).compact
}

fn extract_urls_into(text: &str, out: &mut BTreeSet<String>) {
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    let re = URL_RE.get_or_init(|| {
        Regex::new(r#"(?i)(?:https?://|\bwww\.)[^\s<>'"()\[\]\\]+"#).expect("url regex")
    });
    for m in re.find_iter(text) {
        let trimmed = m
            .as_str()
            .trim_end_matches(['.', ',', ';', ':', '!', '?', ')']);
        out.insert(crate::link::canonical(trimmed));
    }
}
