//! Currency token matching, Korean compound KRW parsing, and percentage-rate extraction for fact grounding.

use regex::Regex;
use std::{collections::BTreeSet, sync::OnceLock};

/// Maximum integer currency amount accepted by the parser (1,000조원 = 1e15).
const MAX_CURRENCY_VALUE: i64 = 1_000_000_000_000_000;
const MAX_ARITH_OPERANDS: usize = 128;

/// Matches symbol-prefixed currencies, ISO-suffixed currencies, and simple or compound Korean KRW
/// amounts (`조`/`억`/`만`/`천`/`백` + `원`). Uses horizontal whitespace between separate compound
/// segments (so `"목표 3만\n5,000원"` never merges across lines), while allowing any whitespace
/// inside a single segment or before `원` (so `"50,000\n원"` and `"5만\n원"` cannot evade matching).
pub(crate) fn currency_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"(?:",
            r"[$₩€£]\s*\d[\d,]*(?:\.\d+)?",
            r"|",
            r"\d[\d,]*(?:\.\d+)?\s*(?:조|천\s*억|백\s*억|억|천\s*만|백\s*만|만|천|백)(?:[ \t]*\d[\d,]*(?:\.\d+)?[ \t]*(?:조|천\s*억|백\s*억|억|천\s*만|백\s*만|만|천|백))*(?:[ \t]*\d[\d,]*(?:\.\d+)?)?\s*원",
            r"|",
            r"\d[\d,]*(?:\.\d+)?\s*(?:원|(?:USD|KRW|EUR|JPY)\b)",
            r")",
        ))
        .expect("currency regex")
    })
}

fn korean_segment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(\d[\d,]*(?:\.\d+)?)\s*(조|천\s*억|백\s*억|억|천\s*만|백\s*만|만|천|백)?")
            .expect("korean currency segment regex")
    })
}

fn explicit_percent_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(\d+(?:\.\d+)?)[ \t]*(?:%|퍼센트|프로)").expect("explicit percent regex")
    })
}

/// Matches only JSON fields explicitly named as rates/percentages/ratios (never bare `fee`/`tax`/`discount` amounts),
/// including escaped quotes inside nested JSON envelopes (e.g. MCP `content[].text` payloads).
fn json_rate_field_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)\\*"[a-z0-9_]*(?:rate|percent|pct|ratio)[a-z0-9_]*\\*"[ \t]*:[ \t]*(\d+(?:\.\d+)?)"#,
        )
        .expect("json rate field regex")
    })
}

/// Returns true when `raw` contains a Korean KRW magnitude unit (`조`/`억`/`만`/`천`/`백`).
pub(crate) fn has_korean_scale(raw: &str) -> bool {
    raw.contains('조')
        || raw.contains('억')
        || raw.contains('만')
        || raw.contains('천')
        || raw.contains('백')
}

/// Returns true when a bare `원` match is immediately followed by Korean compound-noun suffixes
/// that turn `<N>원` into a non-currency word (e.g., `1원칙`, `1원룸`, `3원색`, `2원화`) without
/// exempting real currency copulas (`10,000원입니다`, `5,000원대`, `10,000원화`).
pub(crate) fn is_non_currency_korean_noun(clean: &str, raw: &str, end: usize) -> bool {
    const ALWAYS_NON_CURRENCY: &[&str] = &[
        "칙", "룸", "소", "색", "형", "본", "고", "자", "생", "판", "문", "산지", "단", "료", "통",
        "점", "반", "주", "기", "시", "격", "거리", "서", "천", "초", "활", "정", "조", "피스",
        "데이", "터치", "클릭", "스톱", "웨이",
    ];
    if !raw.ends_with('원') || has_korean_scale(raw) {
        return false;
    }
    let after = &clean[end..];
    if ALWAYS_NON_CURRENCY.iter().any(|s| after.starts_with(s)) {
        return true;
    }
    // `2원화`, `3원화` (dualization/tripartition) when bare small integer without comma or scale.
    if after.starts_with('화')
        && !raw.contains(',')
        && let Some(val) = parse_currency_int(raw)
        && (1..=10).contains(&val)
    {
        return true;
    }
    false
}

/// Parses a matched currency token into an integer value, supporting compound Korean KRW units
/// (`조`, `억`, `만`, `천`, `백` and combinations like `32만 7천원`, `32만 7,000원`, `1억 2천만원`).
pub(crate) fn parse_currency_int(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.ends_with('원') {
        return parse_korean_krw(trimmed);
    }
    let num = extract_digits(trimmed)?;
    if num.contains('.') {
        return None;
    }
    let v = num.parse::<i64>().ok()?;
    (0..=MAX_CURRENCY_VALUE).contains(&v).then_some(v)
}

fn extract_digits(raw: &str) -> Option<String> {
    static NUM: OnceLock<Regex> = OnceLock::new();
    let re = NUM.get_or_init(|| Regex::new(r"\d[\d,]*(?:\.\d+)?").expect("number regex"));
    re.find(raw).map(|m| m.as_str().replace(',', ""))
}

fn parse_korean_krw(raw: &str) -> Option<i64> {
    let body = raw.strip_suffix('원')?.trim();
    if body.is_empty() {
        return None;
    }
    let mut segs: Vec<(String, Option<String>)> = Vec::new();
    for cap in korean_segment_re().captures_iter(body) {
        let num = cap.get(1)?.as_str().replace(',', "");
        let unit = cap
            .get(2)
            .map(|m| m.as_str().chars().filter(|c| !c.is_whitespace()).collect());
        segs.push((num, unit));
    }
    if segs.is_empty() {
        return None;
    }

    // Single fractional scaled token (e.g., `1.5만원`, `3.5천원`, `1.2억원`).
    if segs.len() == 1 && segs[0].0.contains('.') {
        let unit = segs[0].1.as_deref()?;
        let mult: f64 = match unit {
            "조" => 1e12,
            "천억" => 1e11,
            "백억" => 1e10,
            "억" => 1e8,
            "천만" => 1e7,
            "백만" => 1e6,
            "만" => 1e4,
            "천" => 1e3,
            "백" => 1e2,
            _ => return None,
        };
        let f: f64 = segs[0].0.parse().ok()?;
        let scaled = (f * mult).round();
        if scaled.is_finite() && (0.0..=(MAX_CURRENCY_VALUE as f64)).contains(&scaled) {
            return Some(scaled as i64);
        }
        return None;
    }

    // Compound or integer KRW with strictly descending myriad (`조 > 억 > 만 > base`)
    // and sub-unit (`천 > 백 > bare`) hierarchy.
    let mut total: i64 = 0;
    let mut group: i64 = 0;
    let mut last_myriad: u8 = u8::MAX;
    let mut last_sub: u8 = u8::MAX;

    for (num_str, unit) in segs {
        if num_str.contains('.') {
            return None;
        }
        let n: i64 = num_str.parse().ok()?;
        if n < 0 {
            return None;
        }
        match unit.as_deref() {
            None => {
                if last_sub <= 1 {
                    return None;
                }
                group = group.checked_add(n)?;
                last_sub = 1;
            }
            Some("백") => {
                if last_sub <= 2 {
                    return None;
                }
                group = group.checked_add(n.checked_mul(100)?)?;
                last_sub = 2;
            }
            Some("천") => {
                if last_sub <= 3 {
                    return None;
                }
                group = group.checked_add(n.checked_mul(1_000)?)?;
                last_sub = 3;
            }
            Some("만") => {
                if last_myriad <= 2 {
                    return None;
                }
                if last_sub <= 1 {
                    return None;
                }
                let coeff = group.checked_add(n)?;
                total = total.checked_add(coeff.checked_mul(10_000)?)?;
                group = 0;
                last_myriad = 2;
                last_sub = u8::MAX;
            }
            Some("백만") => {
                if last_myriad <= 2 || last_sub <= 2 {
                    return None;
                }
                let coeff = group.checked_add(n.checked_mul(100)?)?;
                total = total.checked_add(coeff.checked_mul(10_000)?)?;
                group = 0;
                last_myriad = 2;
                last_sub = u8::MAX;
            }
            Some("천만") => {
                if last_myriad <= 2 || last_sub <= 3 {
                    return None;
                }
                let coeff = group.checked_add(n.checked_mul(1_000)?)?;
                total = total.checked_add(coeff.checked_mul(10_000)?)?;
                group = 0;
                last_myriad = 2;
                last_sub = u8::MAX;
            }
            Some("억") => {
                if last_myriad <= 3 || last_sub <= 1 {
                    return None;
                }
                let coeff = group.checked_add(n)?;
                total = total.checked_add(coeff.checked_mul(100_000_000)?)?;
                group = 0;
                last_myriad = 3;
                last_sub = u8::MAX;
            }
            Some("백억") => {
                if last_myriad <= 3 || last_sub <= 2 {
                    return None;
                }
                let coeff = group.checked_add(n.checked_mul(100)?)?;
                total = total.checked_add(coeff.checked_mul(100_000_000)?)?;
                group = 0;
                last_myriad = 3;
                last_sub = u8::MAX;
            }
            Some("천억") => {
                if last_myriad <= 3 || last_sub <= 3 {
                    return None;
                }
                let coeff = group.checked_add(n.checked_mul(1_000)?)?;
                total = total.checked_add(coeff.checked_mul(100_000_000)?)?;
                group = 0;
                last_myriad = 3;
                last_sub = u8::MAX;
            }
            Some("조") => {
                if last_myriad <= 4 || last_sub <= 1 {
                    return None;
                }
                let coeff = group.checked_add(n)?;
                total = total.checked_add(coeff.checked_mul(1_000_000_000_000)?)?;
                group = 0;
                last_myriad = 4;
                last_sub = u8::MAX;
            }
            _ => return None,
        }
    }

    let final_val = total.checked_add(group)?;
    (0..=MAX_CURRENCY_VALUE)
        .contains(&final_val)
        .then_some(final_val)
}

/// Deduplicates and caps extracted percentage rates so repeated percentages in long docs never
/// crowd out rates returned by later tool results.
const MAX_RATIO_RATES: usize = 64;

/// Extracts unique percentage values in `(0, 100]` from explicit `%`/`퍼센트`/`프로` tokens and
/// rate-named JSON fields so opt-in ratio arithmetic never multiplies arbitrary IDs or dates.
pub(crate) fn extract_rate_percents(text: &str) -> Vec<f64> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for cap in explicit_percent_re()
        .captures_iter(text)
        .chain(json_rate_field_re().captures_iter(text))
    {
        if let Some(m) = cap.get(1)
            && let Ok(pct) = m.as_str().parse::<f64>()
            && pct.is_finite()
            && pct > 0.0
            && pct <= 100.0
        {
            let key = (pct * 10_000.0).round() as u64;
            if seen.insert(key) {
                out.push(pct);
            }
        }
    }
    out
}

/// Prioritizes explicit currency values first, then balances lower (`>= 100` ascending) and
/// upper (descending) bare integers so neither 150 small row indices nor 150 huge record IDs
/// can crowd out real monetary amounts (e.g., `3,000` shipping fees or `2,180,000` sales totals).
pub(crate) fn select_operands(explicit: &BTreeSet<i64>, all: &BTreeSet<i64>) -> Vec<i64> {
    let mut out = Vec::with_capacity(MAX_ARITH_OPERANDS);
    let mut seen = BTreeSet::new();
    for &v in explicit.iter().rev() {
        if v > 0 && seen.insert(v) {
            out.push(v);
            if out.len() >= MAX_ARITH_OPERANDS {
                return out;
            }
        }
    }
    let remaining = MAX_ARITH_OPERANDS - out.len();
    let lower_cap = remaining / 2;
    for &v in all.range(100..) {
        if out.len() >= MAX_ARITH_OPERANDS - (remaining - lower_cap) {
            break;
        }
        if seen.insert(v) {
            out.push(v);
        }
    }
    for &v in all.iter().rev() {
        if out.len() >= MAX_ARITH_OPERANDS {
            break;
        }
        if v > 0 && seen.insert(v) {
            out.push(v);
        }
    }
    for &v in all.range(1..100) {
        if out.len() >= MAX_ARITH_OPERANDS {
            break;
        }
        if seen.insert(v) {
            out.push(v);
        }
    }
    out
}

/// Computes bounded 1-step sums and absolute differences (`a + b`, `|a - b|`) for exact arithmetic grounding.
pub(crate) fn derive_one_step(lhs: &[i64], rhs: &[i64]) -> BTreeSet<i64> {
    let mut out = BTreeSet::new();
    for &a in lhs.iter().take(MAX_ARITH_OPERANDS) {
        if a <= 0 {
            continue;
        }
        for &b in rhs.iter().take(MAX_ARITH_OPERANDS) {
            if b <= 0 {
                continue;
            }
            if let Some(sum) = a.checked_add(b) {
                out.insert(sum);
            }
            let diff = a.abs_diff(b);
            if diff > 0 && diff <= i64::MAX as u64 {
                out.insert(diff as i64);
            }
        }
    }
    out
}

/// Computes opt-in 1-step percentage calculations (`amount * pct / 100` and discounted remainders).
pub(crate) fn derive_ratio_step(operands: &[i64], rates: &[f64]) -> BTreeSet<i64> {
    let mut out = BTreeSet::new();
    for &amount in operands.iter().take(MAX_ARITH_OPERANDS) {
        if amount < 100 {
            continue;
        }
        for &pct in rates.iter().take(MAX_RATIO_RATES) {
            let exact = (amount as f64) * pct / 100.0;
            if !exact.is_finite() || exact < 0.0 || exact > (i64::MAX as f64) {
                continue;
            }
            let rounded = exact.round() as i64;
            let floored = exact.floor() as i64;
            if rounded > 0 {
                out.insert(rounded);
                if let Some(rem) = amount.checked_sub(rounded)
                    && rem > 0
                {
                    out.insert(rem);
                }
            }
            if floored > 0 {
                out.insert(floored);
            }
        }
    }
    out
}
