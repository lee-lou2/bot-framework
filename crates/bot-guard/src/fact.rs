//! Trusted-only numeric, currency, period, and injection-taint grounding verifier.

use crate::{Severity, Violation, normalize::NormalizedText};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::OnceLock};

fn currency_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?:[$₩€£]\s*\d[\d,]*(?:\.\d+)?|\d[\d,]*(?:\.\d+)?\s*(?:원|만\s*원|USD|KRW|EUR|JPY))",
        )
        .expect("currency regex")
    })
}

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
                        hay[..abs]
                            .chars()
                            .next_back()
                            .is_none_or(|c| !c.is_ascii_digit() && !matches!(c, '~' | '-'))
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
    let trusted_nums = corpus.normalized_numbers();
    let trusted_dates = corpus.normalized_dates();
    let mut violations = Vec::new();
    let mut figures_blocked = Vec::new();

    if cfg.check_currency {
        for m in currency_re().find_iter(&norm.clean) {
            let raw = m.as_str().trim();
            let digits = extract_primary_number(raw);
            if !digits.is_empty()
                && !cfg.exempt_numbers.contains(&digits)
                && !trusted_nums.contains(&digits)
                && !corpus.contains_phrase(raw)
            {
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

fn compact_phrase(s: &str) -> String {
    NormalizedText::from_raw(s).compact
}

fn extract_urls_into(text: &str, out: &mut BTreeSet<String>) {
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    let re = URL_RE.get_or_init(|| Regex::new(r#"https?://[^\s<>'"()\[\]]+"#).expect("url regex"));
    for m in re.find_iter(text) {
        let trimmed = m
            .as_str()
            .trim_end_matches(['.', ',', ';', ':', '!', '?', ')']);
        out.insert(trimmed.to_owned());
    }
}
