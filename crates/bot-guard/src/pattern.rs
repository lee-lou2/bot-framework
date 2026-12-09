//! Declarative clause-scoped regex policy engine with negation, conditional, and safe-context exclusion windows.

use crate::{GuardError, Severity, Violation, normalize::split_sentences};
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Declarative policy rule evaluated per sentence/clause with optional false-positive guards.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PatternRule {
    pub code: String,
    #[serde(default)]
    pub severity: Severity,
    pub pattern: String,
    /// If any regex matches within `window_chars` AFTER the hit, treat as a polite refusal and skip.
    #[serde(default)]
    pub after_neg: Vec<String>,
    /// If any regex matches within `window_chars` BEFORE the hit, treat as conditional and skip.
    #[serde(default)]
    pub before_cond: Vec<String>,
    /// If any regex matches anywhere in the same sentence/clause, skip (e.g. self-service UI guidance).
    #[serde(default)]
    pub safe_context: Vec<String>,
    #[serde(default = "default_window")]
    pub window_chars: usize,
    #[serde(default)]
    pub rewrite_hint: String,
}

fn default_window() -> usize {
    40
}

#[derive(Clone, Debug)]
pub struct CompiledPatternRule {
    pub code: String,
    pub severity: Severity,
    pattern: Regex,
    after_neg: Vec<Regex>,
    before_cond: Vec<Regex>,
    safe_context: Vec<Regex>,
    window_chars: usize,
    pub rewrite_hint: String,
}

impl CompiledPatternRule {
    pub fn compile(rule: &PatternRule) -> Result<Self, GuardError> {
        let compile_all = |items: &[String]| -> Result<Vec<Regex>, GuardError> {
            items
                .iter()
                .map(|p| {
                    Regex::new(p).map_err(|e| GuardError::InvalidRule {
                        code: rule.code.clone(),
                        message: e.to_string(),
                    })
                })
                .collect()
        };
        Ok(Self {
            code: rule.code.clone(),
            severity: rule.severity,
            pattern: Regex::new(&rule.pattern).map_err(|e| GuardError::InvalidRule {
                code: rule.code.clone(),
                message: e.to_string(),
            })?,
            after_neg: compile_all(&rule.after_neg)?,
            before_cond: compile_all(&rule.before_cond)?,
            safe_context: compile_all(&rule.safe_context)?,
            window_chars: rule.window_chars.clamp(8, 200),
            rewrite_hint: rule.rewrite_hint.clone(),
        })
    }

    pub fn matches_sentence(&self, sentence: &str) -> Option<String> {
        if self.safe_context.iter().any(|re| re.is_match(sentence)) {
            return None;
        }
        for m in self.pattern.find_iter(sentence) {
            let before = tail_chars(&sentence[..m.start()], self.window_chars);
            let after = head_chars(&sentence[m.end()..], self.window_chars);
            if self.before_cond.iter().any(|re| re.is_match(before)) {
                continue;
            }
            if self.after_neg.iter().any(|re| re.is_match(after)) {
                continue;
            }
            return Some(m.as_str().to_owned());
        }
        None
    }
}

/// Evaluates compiled declarative pattern rules clause-by-clause.
pub fn evaluate_patterns(text: &str, rules: &[CompiledPatternRule]) -> Vec<Violation> {
    if rules.is_empty() {
        return Vec::new();
    }
    let sentences = split_sentences(text);
    let mut violations = Vec::new();
    for rule in rules {
        for sentence in &sentences {
            if let Some(matched) = rule.matches_sentence(sentence) {
                violations.push(Violation {
                    code: rule.code.clone(),
                    severity: rule.severity,
                    detail: matched.chars().take(80).collect(),
                    rewrite_hint: if rule.rewrite_hint.is_empty() {
                        format!("Revise phrasing violating `{}`.", rule.code)
                    } else {
                        rule.rewrite_hint.clone()
                    },
                });
                break;
            }
        }
    }
    violations
}

fn head_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn tail_chars(s: &str, n: usize) -> &str {
    let total = s.chars().count();
    if total <= n {
        return s;
    }
    match s.char_indices().nth(total - n) {
        Some((idx, _)) => &s[idx..],
        None => s,
    }
}
