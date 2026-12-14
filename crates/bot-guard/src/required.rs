//! Conditional required-disclosure rules ensuring mandatory notices appear whenever triggers fire.

use crate::{GuardError, Severity, Violation, normalize::NormalizedText};
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Declarative required-disclosure rule evaluated against the latest user message and/or draft.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RequiredRule {
    pub code: String,
    #[serde(default)]
    pub severity: Severity,
    #[serde(default)]
    pub when_input: Option<String>,
    #[serde(default)]
    pub when_draft: Option<String>,
    pub require_pattern: String,
    #[serde(default)]
    pub safe_context: Option<String>,
    pub rewrite_hint: String,
}

#[derive(Clone, Debug)]
pub struct CompiledRequiredRule {
    code: String,
    severity: Severity,
    when_input: Option<Regex>,
    when_draft: Option<Regex>,
    require_pattern: Regex,
    safe_context: Option<Regex>,
    rewrite_hint: String,
}

impl CompiledRequiredRule {
    pub fn compile(rule: &RequiredRule) -> Result<Self, GuardError> {
        let code = rule.code.trim();
        if code.is_empty() {
            return Err(GuardError::InvalidRule {
                code: "required_rule".to_owned(),
                message: "code must not be empty".to_owned(),
            });
        }
        let when_input = compile_opt(&rule.when_input, code, "when_input")?;
        let when_draft = compile_opt(&rule.when_draft, code, "when_draft")?;
        if when_input.is_none() && when_draft.is_none() {
            return Err(GuardError::InvalidRule {
                code: code.to_owned(),
                message: "at least one of when_input or when_draft is required".to_owned(),
            });
        }
        let require_pattern =
            Regex::new(&rule.require_pattern).map_err(|e| GuardError::InvalidRule {
                code: code.to_owned(),
                message: format!("invalid require_pattern regex: {e}"),
            })?;
        let safe_context = compile_opt(&rule.safe_context, code, "safe_context")?;
        Ok(Self {
            code: code.to_owned(),
            severity: rule.severity,
            when_input,
            when_draft,
            require_pattern,
            safe_context,
            rewrite_hint: rule.rewrite_hint.clone(),
        })
    }

    fn triggered(&self, input_norm: Option<&NormalizedText>, draft_norm: &NormalizedText) -> bool {
        let input_hit = match (&self.when_input, input_norm) {
            (Some(re), Some(norm)) => re.is_match(&norm.clean) || re.is_match(&norm.lower),
            (Some(_), None) => false,
            (None, _) => true,
        };
        let draft_hit = match &self.when_draft {
            Some(re) => re.is_match(&draft_norm.clean) || re.is_match(&draft_norm.lower),
            None => true,
        };
        input_hit && draft_hit
    }
}

fn compile_opt(raw: &Option<String>, code: &str, field: &str) -> Result<Option<Regex>, GuardError> {
    match raw {
        Some(pat) if !pat.trim().is_empty() => Ok(Some(Regex::new(pat).map_err(|e| {
            GuardError::InvalidRule {
                code: code.to_owned(),
                message: format!("invalid {field} regex: {e}"),
            }
        })?)),
        _ => Ok(None),
    }
}

/// Evaluates all compiled conditional required-disclosure rules against the latest user turn and draft.
pub fn evaluate_required(
    draft_norm: &NormalizedText,
    user_messages: &[String],
    rules: &[CompiledRequiredRule],
) -> Vec<Violation> {
    if rules.is_empty() {
        return Vec::new();
    }
    let latest_input = user_messages.last().map(|s| NormalizedText::from_raw(s));
    let mut violations = Vec::new();
    for rule in rules {
        if !rule.triggered(latest_input.as_ref(), draft_norm) {
            continue;
        }
        if let Some(safe) = &rule.safe_context
            && (safe.is_match(&draft_norm.clean) || safe.is_match(&draft_norm.lower))
        {
            continue;
        }
        let satisfied = rule.require_pattern.is_match(&draft_norm.clean)
            || rule.require_pattern.is_match(&draft_norm.lower);
        if !satisfied {
            violations.push(Violation {
                code: rule.code.clone(),
                severity: rule.severity,
                detail: format!("missing required disclosure `{}`", rule.code),
                rewrite_hint: rule.rewrite_hint.clone(),
            });
        }
    }
    violations
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_phone_unsupported_disclosure_only_when_triggered() {
        let rule = RequiredRule {
            code: "phone_unsupported_disclosure".into(),
            severity: Severity::Hard,
            when_input: Some(r"(?:전화|유선|콜백|통화)".into()),
            when_draft: None,
            require_pattern: r"(?:유선|전화).{0,24}(?:어렵|미지원|지원하지|불가|진행하지|않)"
                .into(),
            safe_context: None,
            rewrite_hint: "전화·유선 상담은 지원하지 않음을 명확히 안내하세요.".into(),
        };
        let compiled = vec![CompiledRequiredRule::compile(&rule).unwrap()];

        let user_phone = vec!["전화로 상담받고 싶어요".to_owned()];
        let bad = NormalizedText::from_raw("담당자 연결해 드리겠습니다.");
        let v_bad = evaluate_required(&bad, &user_phone, &compiled);
        assert_eq!(v_bad.len(), 1);
        assert_eq!(v_bad[0].code, "phone_unsupported_disclosure");

        let good = NormalizedText::from_raw("전화 상담은 지원하지 않아 채팅으로 안내드립니다.");
        assert!(evaluate_required(&good, &user_phone, &compiled).is_empty());

        let user_other = vec!["배송 언제 오나요?".to_owned()];
        assert!(evaluate_required(&bad, &user_other, &compiled).is_empty());
    }
}
