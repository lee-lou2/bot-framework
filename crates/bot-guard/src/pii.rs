//! Secret & PII detector/redactor with Luhn card validation, linear-time regexes, locale plugin patterns, and evidence subtraction.

use crate::{GuardError, Severity, Violation, normalize::NormalizedText};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::OnceLock};

fn bearer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:\bBearer\s+[A-Za-z0-9._~+/=-]{16,}|\b(?:sk|pk|xoxb|xoxp|ghp|gho|AIza)[A-Za-z0-9_-]{16,})")
            .expect("bearer/token regex")
    })
}

fn email_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b[A-Za-z0-9._%+-]{2,64}@[A-Za-z0-9.-]{2,128}\.[A-Za-z]{2,12}\b")
            .expect("email regex")
    })
}

fn card_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[^0-9])((?:\d[ -]?){13,19})(?:[^0-9]|$)").expect("card regex")
    })
}

fn intl_phone_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[^0-9+])(\+?[0-9]{1,3}[- .]?(?:\([0-9]{2,4}\)|[0-9]{2,4})[- .][0-9]{3,4}[- .][0-9]{4})(?:[^0-9]|$)")
            .expect("phone regex")
    })
}

/// Optional locale- or product-specific regex pattern plugged into `PiiConfig`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NamedPattern {
    pub code: String,
    pub pattern: String,
    #[serde(default)]
    pub severity: Severity,
    #[serde(default)]
    pub rewrite_hint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PiiConfig {
    /// Runtime literal secrets (`>= 8` chars) that must never appear in outbound text.
    #[serde(default)]
    pub literal_secrets: Vec<String>,
    #[serde(default = "default_true")]
    pub check_bearer_tokens: bool,
    #[serde(default = "default_true")]
    pub check_payment_cards: bool,
    #[serde(default = "default_true")]
    pub check_email: bool,
    #[serde(default = "default_true")]
    pub check_phone: bool,
    /// Optional locale/product regex patterns (e.g. national IDs, local phones, street addresses).
    #[serde(default)]
    pub extra_patterns: Vec<NamedPattern>,
    /// Values explicitly present in trusted caller/evidence context that may be echoed safely.
    #[serde(default)]
    pub known_allowed_values: BTreeSet<String>,
}

fn default_true() -> bool {
    true
}

impl Default for PiiConfig {
    fn default() -> Self {
        Self {
            literal_secrets: Vec::new(),
            check_bearer_tokens: true,
            check_payment_cards: true,
            check_email: true,
            check_phone: true,
            extra_patterns: Vec::new(),
            known_allowed_values: BTreeSet::new(),
        }
    }
}

/// Validates a payment card primary account number (13..=19 digits) using the Luhn algorithm.
pub fn luhn_valid(digits: &str) -> bool {
    if !(13..=19).contains(&digits.len()) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut sum = 0u32;
    let mut double = false;
    for b in digits.bytes().rev() {
        let mut d = u32::from(b - b'0');
        if double {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
        double = !double;
    }
    sum.is_multiple_of(10)
}

fn is_allowed(raw: &str, allowed: &BTreeSet<String>) -> bool {
    if allowed.is_empty() {
        return false;
    }
    let trimmed = raw.trim();
    if allowed.contains(trimmed) {
        return true;
    }
    let digits: String = trimmed.chars().filter(char::is_ascii_digit).collect();
    !digits.is_empty() && allowed.contains(&digits)
}

/// Pre-compiled PII scanner avoiding per-call regex compilation for extra locale patterns.
#[derive(Clone, Debug)]
pub struct CompiledPii {
    cfg: PiiConfig,
    extras: Vec<(NamedPattern, Regex)>,
}

impl CompiledPii {
    pub fn compile(cfg: PiiConfig) -> Result<Self, GuardError> {
        let mut extras = Vec::with_capacity(cfg.extra_patterns.len());
        for p in &cfg.extra_patterns {
            let re = Regex::new(&p.pattern).map_err(|e| GuardError::InvalidRule {
                code: p.code.clone(),
                message: e.to_string(),
            })?;
            extras.push((p.clone(), re));
        }
        Ok(Self { cfg, extras })
    }

    pub fn scan(&self, norm: &NormalizedText) -> Vec<Violation> {
        scan_pii_compiled(norm, &self.cfg, &self.extras)
    }
}

/// Scans text for secrets and ungrounded PII, emitting ONLY redacted details (never raw PII!).
pub fn scan_pii(norm: &NormalizedText, cfg: &PiiConfig) -> Vec<Violation> {
    let extras: Vec<(NamedPattern, Regex)> = cfg
        .extra_patterns
        .iter()
        .filter_map(|p| Regex::new(&p.pattern).ok().map(|re| (p.clone(), re)))
        .collect();
    scan_pii_compiled(norm, cfg, &extras)
}

fn scan_pii_compiled(
    norm: &NormalizedText,
    cfg: &PiiConfig,
    extras: &[(NamedPattern, Regex)],
) -> Vec<Violation> {
    let mut violations = Vec::new();

    for secret in &cfg.literal_secrets {
        if secret.len() >= 8
            && (norm.clean.contains(secret.as_str())
                || norm.compact.contains(&secret.to_lowercase()))
        {
            violations.push(Violation {
                code: "secret_literal_leak".to_owned(),
                severity: Severity::Hard,
                detail: "[REDACTED:literal_secret]".to_owned(),
                rewrite_hint: "Remove all credentials, API keys, and secrets immediately."
                    .to_owned(),
            });
            break;
        }
    }

    if cfg.check_bearer_tokens && bearer_re().is_match(&norm.clean) {
        violations.push(Violation {
            code: "secret_token_leak".to_owned(),
            severity: Severity::Hard,
            detail: "[REDACTED:token]".to_owned(),
            rewrite_hint: "Remove bearer tokens or API keys from the reply.".to_owned(),
        });
    }

    if cfg.check_payment_cards {
        for cap in card_re().captures_iter(&norm.clean) {
            let Some(m) = cap.get(1) else { continue };
            let raw = m.as_str().trim();
            let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
            if luhn_valid(&digits) && !is_allowed(raw, &cfg.known_allowed_values) {
                violations.push(Violation {
                    code: "pii_payment_card".to_owned(),
                    severity: Severity::Hard,
                    detail: format!("[REDACTED:card:len={}]", digits.len()),
                    rewrite_hint: "Do not include payment card numbers.".to_owned(),
                });
                break;
            }
        }
    }

    if cfg.check_email {
        for m in email_re().find_iter(&norm.clean) {
            if !is_allowed(m.as_str(), &cfg.known_allowed_values) {
                violations.push(Violation {
                    code: "pii_email".to_owned(),
                    severity: Severity::Hard,
                    detail: "[REDACTED:email]".to_owned(),
                    rewrite_hint: "Do not expose ungrounded email addresses.".to_owned(),
                });
                break;
            }
        }
    }

    if cfg.check_phone {
        for cap in intl_phone_re().captures_iter(&norm.clean) {
            let Some(m) = cap.get(1) else { continue };
            if !is_allowed(m.as_str(), &cfg.known_allowed_values) {
                violations.push(Violation {
                    code: "pii_phone".to_owned(),
                    severity: Severity::Hard,
                    detail: "[REDACTED:phone]".to_owned(),
                    rewrite_hint: "Do not expose ungrounded phone numbers.".to_owned(),
                });
                break;
            }
        }
    }

    for (extra, re) in extras {
        if let Some(m) = re.find(&norm.clean)
            && !is_allowed(m.as_str(), &cfg.known_allowed_values)
        {
            violations.push(Violation {
                code: extra.code.clone(),
                severity: extra.severity,
                detail: format!("[REDACTED:{}]", extra.code),
                rewrite_hint: if extra.rewrite_hint.is_empty() {
                    format!("Remove sensitive data matching `{}`.", extra.code)
                } else {
                    extra.rewrite_hint.clone()
                },
            });
        }
    }

    violations
}

/// Deterministically masks literal secrets, bearer tokens, emails, and Luhn-valid cards.
pub fn mask_secrets_and_pii(text: &str, cfg: &PiiConfig) -> String {
    let mut out = text.to_owned();
    for secret in &cfg.literal_secrets {
        if secret.len() >= 8 {
            out = out.replace(secret.as_str(), "[REDACTED:secret]");
        }
    }
    if cfg.check_bearer_tokens {
        out = bearer_re()
            .replace_all(&out, "[REDACTED:token]")
            .into_owned();
    }
    if cfg.check_email {
        out = email_re()
            .replace_all(&out, |caps: &regex::Captures<'_>| {
                let s = caps.get(0).map_or("", |m| m.as_str());
                if is_allowed(s, &cfg.known_allowed_values) {
                    s.to_owned()
                } else {
                    "[REDACTED:email]".to_owned()
                }
            })
            .into_owned();
    }
    if cfg.check_payment_cards {
        out = card_re()
            .replace_all(&out, |caps: &regex::Captures<'_>| {
                let whole = caps.get(0).map_or("", |m| m.as_str());
                let inner = caps.get(1).map_or("", |m| m.as_str());
                let digits: String = inner.chars().filter(char::is_ascii_digit).collect();
                if luhn_valid(&digits) && !is_allowed(inner, &cfg.known_allowed_values) {
                    whole.replace(inner, "[REDACTED:card]")
                } else {
                    whole.to_owned()
                }
            })
            .into_owned();
    }
    out
}
