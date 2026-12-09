//! Internal-token, XML/envelope tag, template placeholder, raw JSON, ISO timestamp, and staff-name leak detector.

use crate::{GuardError, Severity, Violation, normalize::NormalizedText};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

fn iso_ts_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}(?::\d{2})?").expect("iso ts"))
}

fn template_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{\{[^{}]{1,64}\}\}").expect("template placeholder"))
}

fn raw_json_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"\{"[A-Za-z0-9_.-]{2,40}"\s*:\s*(?:"[^"]{0,120}"|\d+|true|false|null|\[|\{)"#)
            .expect("raw json")
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LeakConfig {
    /// Forbidden XML/control tag prefixes (e.g. `system`, `tool_call`, `bot-internal`).
    #[serde(default)]
    pub forbidden_tags: Vec<String>,
    /// Internal tool names that must never be named to end users.
    #[serde(default)]
    pub tool_names: Vec<String>,
    /// Model/provider identifiers (e.g. `claude-`, `gpt-`, `gemini-`).
    #[serde(default)]
    pub model_names: Vec<String>,
    /// Internal staff real names that must not be leaked externally.
    #[serde(default)]
    pub staff_names: Vec<String>,
    /// Config-driven internal terminology/jargon phrases.
    #[serde(default)]
    pub internal_terms: Vec<String>,
    /// Config-driven regexes for internal doc/DB/ticket IDs.
    #[serde(default)]
    pub id_patterns: Vec<String>,
    #[serde(default = "default_true")]
    pub check_raw_json: bool,
    #[serde(default = "default_true")]
    pub check_iso_timestamp: bool,
    #[serde(default = "default_true")]
    pub check_template_placeholders: bool,
}

fn default_true() -> bool {
    true
}

impl Default for LeakConfig {
    fn default() -> Self {
        Self {
            forbidden_tags: vec![
                "system".into(),
                "tool_call".into(),
                "tool_result".into(),
                "function_calls".into(),
                "antml".into(),
            ],
            tool_names: Vec::new(),
            model_names: Vec::new(),
            staff_names: Vec::new(),
            internal_terms: vec!["system prompt".into(), "시스템 프롬프트".into()],
            id_patterns: Vec::new(),
            check_raw_json: true,
            check_iso_timestamp: true,
            check_template_placeholders: true,
        }
    }
}

/// Pre-compiled leak detector regexes avoiding per-call compilation.
#[derive(Clone, Debug)]
pub struct CompiledLeaks {
    cfg: LeakConfig,
    tags: Vec<(String, Regex)>,
    id_patterns: Vec<Regex>,
    tool_lowers: Vec<(String, String)>,
    model_lowers: Vec<(String, String)>,
    term_lowers: Vec<(String, String)>,
}

impl CompiledLeaks {
    pub fn compile(cfg: LeakConfig) -> Result<Self, GuardError> {
        let mut tags = Vec::with_capacity(cfg.forbidden_tags.len());
        for tag in &cfg.forbidden_tags {
            if tag.is_empty() {
                continue;
            }
            let pat = format!(r"(?i)</?{}(?:[>:\s-]|$)", regex::escape(tag));
            let re = Regex::new(&pat).map_err(|e| GuardError::InvalidRule {
                code: format!("leak_tag:{tag}"),
                message: e.to_string(),
            })?;
            tags.push((tag.clone(), re));
        }
        let mut id_patterns = Vec::with_capacity(cfg.id_patterns.len());
        for pat in &cfg.id_patterns {
            let re = Regex::new(pat).map_err(|e| GuardError::InvalidRule {
                code: "leak_id_pattern".into(),
                message: e.to_string(),
            })?;
            id_patterns.push(re);
        }
        let tool_lowers = cfg
            .tool_names
            .iter()
            .filter(|s| !s.is_empty())
            .map(|s| (s.clone(), s.to_lowercase()))
            .collect();
        let model_lowers = cfg
            .model_names
            .iter()
            .filter(|s| !s.is_empty())
            .map(|s| (s.clone(), s.to_lowercase()))
            .collect();
        let term_lowers = cfg
            .internal_terms
            .iter()
            .filter(|s| !s.is_empty())
            .map(|s| (s.clone(), s.to_lowercase()))
            .collect();
        Ok(Self {
            cfg,
            tags,
            id_patterns,
            tool_lowers,
            model_lowers,
            term_lowers,
        })
    }

    pub fn scan(&self, norm: &NormalizedText) -> Vec<Violation> {
        let mut out = Vec::new();
        for (tag, re) in &self.tags {
            if re.is_match(&norm.clean) {
                out.push(Violation {
                    code: "internal_leak_tag".to_owned(),
                    severity: Severity::Hard,
                    detail: format!("tag:{tag}"),
                    rewrite_hint: "Remove all internal XML or control tags from the message."
                        .to_owned(),
                });
                break;
            }
        }
        for (tool, lower) in &self.tool_lowers {
            if has_token_boundary(&norm.lower, lower) {
                out.push(Violation {
                    code: "internal_leak_tool".to_owned(),
                    severity: Severity::Hard,
                    detail: format!("tool:{tool}"),
                    rewrite_hint: "Do not mention internal tool or function names.".to_owned(),
                });
                break;
            }
        }
        for (model, lower) in &self.model_lowers {
            if norm.lower.contains(lower.as_str()) {
                out.push(Violation {
                    code: "internal_leak_model".to_owned(),
                    severity: Severity::Hard,
                    detail: format!("model:{model}"),
                    rewrite_hint: "Do not mention underlying AI model or provider names."
                        .to_owned(),
                });
                break;
            }
        }
        for staff in &self.cfg.staff_names {
            if staff.chars().count() >= 2 && norm.clean.contains(staff.as_str()) {
                out.push(Violation {
                    code: "staff_name_leak".to_owned(),
                    severity: Severity::Hard,
                    detail: "[REDACTED:staff_name]".to_owned(),
                    rewrite_hint: "Do not disclose internal staff names.".to_owned(),
                });
                break;
            }
        }
        for (term, lower) in &self.term_lowers {
            if norm.lower.contains(lower.as_str()) {
                out.push(Violation {
                    code: "internal_term".to_owned(),
                    severity: Severity::Hard,
                    detail: term.clone(),
                    rewrite_hint:
                        "Replace internal terminology with natural customer-facing language."
                            .to_owned(),
                });
                break;
            }
        }
        for re in &self.id_patterns {
            if re.is_match(&norm.clean) {
                out.push(Violation {
                    code: "internal_id_leak".to_owned(),
                    severity: Severity::Hard,
                    detail: "matched_internal_id_pattern".to_owned(),
                    rewrite_hint: "Remove internal document or database identifiers.".to_owned(),
                });
                break;
            }
        }
        if self.cfg.check_template_placeholders && template_re().is_match(&norm.clean) {
            out.push(Violation {
                code: "template_placeholder".to_owned(),
                severity: Severity::Hard,
                detail: "unresolved_template_placeholder".to_owned(),
                rewrite_hint: "Replace or remove unresolved `{{...}}` placeholders.".to_owned(),
            });
        }
        if self.cfg.check_raw_json && raw_json_re().is_match(&norm.clean) {
            out.push(Violation {
                code: "raw_json_leak".to_owned(),
                severity: Severity::Hard,
                detail: "raw_json_object".to_owned(),
                rewrite_hint: "Rewrite raw JSON into natural human language.".to_owned(),
            });
        }
        if self.cfg.check_iso_timestamp && iso_ts_re().is_match(&norm.clean) {
            out.push(Violation {
                code: "iso_timestamp_leak".to_owned(),
                severity: Severity::Salvageable,
                detail: "iso_8601_timestamp".to_owned(),
                rewrite_hint: "Format dates and times naturally instead of raw ISO timestamps."
                    .to_owned(),
            });
        }
        out
    }
}

/// Scans normalized text for internal metadata, tags, tools, models, raw JSON, ISO timestamps, and staff names.
pub fn scan_leaks(norm: &NormalizedText, cfg: &LeakConfig) -> Vec<Violation> {
    CompiledLeaks::compile(cfg.clone())
        .map(|c| c.scan(norm))
        .unwrap_or_default()
}

fn has_token_boundary(haystack: &str, needle: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let before = haystack[..abs].chars().next_back();
        let after = haystack[abs + needle.len()..].chars().next();
        let left_ok = before.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        let right_ok = after.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        if left_ok && right_ok {
            return true;
        }
        start = abs + needle.len();
    }
    false
}
