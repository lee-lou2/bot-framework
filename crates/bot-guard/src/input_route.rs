//! Pre-LLM deterministic input fast-path routes evaluated on normalized user text before model calls.

use crate::{GuardError, normalize::NormalizedText};
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Declarative pre-LLM input route: when `pattern` matches and `exclude_pattern` does not,
/// returns `response` immediately with zero model calls.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InputRouteRule {
    pub code: String,
    pub pattern: String,
    #[serde(default)]
    pub exclude_pattern: Option<String>,
    pub response: String,
}

/// Matched pre-LLM input route outcome.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InputRouteMatch {
    pub code: String,
    pub response: String,
}

#[derive(Clone, Debug)]
pub struct CompiledInputRoute {
    code: String,
    pattern: Regex,
    exclude_pattern: Option<Regex>,
    response: String,
}

impl CompiledInputRoute {
    pub fn compile(rule: &InputRouteRule) -> Result<Self, GuardError> {
        let code = rule.code.trim();
        if code.is_empty() {
            return Err(GuardError::InvalidRule {
                code: "input_route".to_owned(),
                message: "code must not be empty".to_owned(),
            });
        }
        if rule.response.trim().is_empty() {
            return Err(GuardError::InvalidRule {
                code: code.to_owned(),
                message: "response must not be empty".to_owned(),
            });
        }
        let pattern = Regex::new(&rule.pattern).map_err(|e| GuardError::InvalidRule {
            code: code.to_owned(),
            message: format!("invalid pattern regex: {e}"),
        })?;
        let exclude_pattern = match &rule.exclude_pattern {
            Some(raw) if !raw.trim().is_empty() => {
                Some(Regex::new(raw).map_err(|e| GuardError::InvalidRule {
                    code: code.to_owned(),
                    message: format!("invalid exclude_pattern regex: {e}"),
                })?)
            }
            _ => None,
        };
        Ok(Self {
            code: code.to_owned(),
            pattern,
            exclude_pattern,
            response: rule.response.clone(),
        })
    }

    pub fn matches(&self, norm: &NormalizedText) -> bool {
        let hit = self.pattern.is_match(&norm.clean) || self.pattern.is_match(&norm.lower);
        if !hit {
            return false;
        }
        if let Some(ex) = &self.exclude_pattern
            && (ex.is_match(&norm.clean) || ex.is_match(&norm.lower))
        {
            return false;
        }
        true
    }

    pub fn to_match(&self) -> InputRouteMatch {
        InputRouteMatch {
            code: self.code.clone(),
            response: self.response.clone(),
        }
    }
}

/// Evaluates compiled input routes in declared order; first match wins.
pub fn evaluate_input_routes(
    input: &str,
    routes: &[CompiledInputRoute],
) -> Option<InputRouteMatch> {
    if routes.is_empty() || input.trim().is_empty() {
        return None;
    }
    let norm = NormalizedText::from_raw(input);
    routes
        .iter()
        .find(|route| route.matches(&norm))
        .map(CompiledInputRoute::to_match)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_hazard_and_respects_exclusion() {
        let rule = InputRouteRule {
            code: "safety_hazard".into(),
            pattern: r"(?:알레르기|발진|화상)".into(),
            exclude_pattern: Some(r"(?:없어요|괜찮아요)".into()),
            response: "사용을 중단하시고 전문의 진료를 권장드립니다.".into(),
        };
        let compiled = vec![CompiledInputRoute::compile(&rule).unwrap()];

        let hit = evaluate_input_routes("바르고 나서 발진이 생겼어요", &compiled).unwrap();
        assert_eq!(hit.code, "safety_hazard");
        assert!(hit.response.contains("전문의"));

        // Zero-width evasion still caught.
        let evaded = evaluate_input_routes("발\u{200B}진이 났어요", &compiled);
        assert!(evaded.is_some());

        // Negated symptom excluded cleanly.
        assert!(evaluate_input_routes("알레르기 반응은 없어요", &compiled).is_none());
    }
}
