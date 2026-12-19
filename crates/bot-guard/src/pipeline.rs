//! Dual-point L1 guard pipeline: deterministic `scrub`, `check_draft`, `format_repair`, `salvage`, and fail-closed `check_pre_send`.

use crate::{
    GuardError, Severity, Violation,
    envelope::{EnvelopeError, EnvelopeSpec, parse_envelope},
    fact::{FactConfig, TrustedCorpus, verify_facts_with_user_context},
    input_route::{CompiledInputRoute, InputRouteMatch, InputRouteRule, evaluate_input_routes},
    leak::{CompiledLeaks, LeakConfig},
    link::{LinkConfig, scan_links},
    normalize::{NormalizedText, split_units},
    pattern::{CompiledPatternRule, PatternRule, evaluate_patterns},
    pii::{CompiledPii, PiiConfig},
    required::{CompiledRequiredRule, RequiredRule, evaluate_required},
    reviewer::{CompiledReviewer, CompiledReviewerDecision, CompiledReviewerPlan, ReviewerConfig},
    structure::{StructureConfig, scan_structure_for_output, strip_mild_markdown, trigram_jaccard},
};
use serde::{Deserialize, Serialize};
use std::time::Instant;

/// Declarative bundle configuring an entire L1 `GuardPipeline` (domain-neutral JSON/YAML serializable).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GuardConfig {
    #[serde(default)]
    pub pii: PiiConfig,
    #[serde(default)]
    pub leaks: LeakConfig,
    #[serde(default)]
    pub facts: FactConfig,
    #[serde(default)]
    pub links: LinkConfig,
    #[serde(default)]
    pub structure: StructureConfig,
    #[serde(default)]
    pub patterns: Vec<PatternRule>,
    #[serde(default)]
    pub input_routes: Vec<InputRouteRule>,
    #[serde(default)]
    pub required_rules: Vec<RequiredRule>,
    #[serde(default)]
    pub reviewer: ReviewerConfig,
    #[serde(default)]
    pub strip_mild_markdown: bool,
    /// When true, preserves structured outputs (e.g. JSON/YAML) verbatim by skipping prose unit deduplication,
    /// sentence-repetition checks, and line-dropping salvage.
    #[serde(default)]
    pub structured_output: bool,
    /// Optional nonce-envelope namespace (e.g. `"bot"` -> `<bot-internal-{nonce}>` / `<bot-customer-{nonce}>`).
    /// Off by default; when set, raw model output is strictly parsed to strip internal reasoning before L1 checks.
    #[serde(default)]
    pub envelope_namespace: Option<String>,
    /// Fail-closed fallback message returned by `check_pre_send` if all remediation fails.
    #[serde(default = "default_fallback")]
    pub fallback_message: String,
}

fn default_fallback() -> String {
    "We are checking the exact details and will follow up shortly.".to_owned()
}

/// Output of deterministic pre-verify scrubbing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScrubResult {
    pub text: String,
    pub applied_codes: Vec<String>,
}

/// Structured evaluation report returned by `check_draft` (never contains raw PII/secrets).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GuardReport {
    pub ok: bool,
    pub violations: Vec<Violation>,
    pub figures_blocked: Vec<String>,
    pub elapsed_us: u64,
}

impl GuardReport {
    pub fn has_hard_violation(&self) -> bool {
        self.violations.iter().any(|v| v.severity == Severity::Hard)
    }
}

/// Fail-closed verdict returned by `check_pre_send` immediately before outbound delivery.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PreSendVerdict {
    Allow(String),
    Block {
        fallback: String,
        violation_codes: Vec<String>,
    },
}

/// Compiled L1 guard pipeline suitable for shared dual-point enforcement (post-generation + pre-send).
#[derive(Clone, Debug)]
pub struct GuardPipeline {
    cfg: GuardConfig,
    compiled_pii: CompiledPii,
    compiled_leaks: CompiledLeaks,
    compiled_patterns: Vec<CompiledPatternRule>,
    compiled_input_routes: Vec<CompiledInputRoute>,
    compiled_required: Vec<CompiledRequiredRule>,
    compiled_reviewer: Option<CompiledReviewer>,
}

impl GuardPipeline {
    pub fn compile(cfg: GuardConfig) -> Result<Self, GuardError> {
        let compiled_pii = CompiledPii::compile(cfg.pii.clone())?;
        let compiled_leaks = CompiledLeaks::compile(cfg.leaks.clone())?;
        let mut compiled_patterns = Vec::with_capacity(cfg.patterns.len());
        for rule in &cfg.patterns {
            compiled_patterns.push(CompiledPatternRule::compile(rule)?);
        }
        let mut compiled_input_routes = Vec::with_capacity(cfg.input_routes.len());
        for rule in &cfg.input_routes {
            compiled_input_routes.push(CompiledInputRoute::compile(rule)?);
        }
        let mut compiled_required = Vec::with_capacity(cfg.required_rules.len());
        for rule in &cfg.required_rules {
            compiled_required.push(CompiledRequiredRule::compile(rule)?);
        }
        if let Some(ns) = &cfg.envelope_namespace {
            let trimmed = ns.trim();
            if trimmed.is_empty()
                || !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(GuardError::InvalidRule {
                    code: "envelope_namespace".to_owned(),
                    message: "must be non-empty ASCII alphanumeric, '-' or '_'".to_owned(),
                });
            }
        }
        let compiled_reviewer = CompiledReviewer::compile(&cfg.reviewer)?;
        Ok(Self {
            cfg,
            compiled_pii,
            compiled_leaks,
            compiled_patterns,
            compiled_input_routes,
            compiled_required,
            compiled_reviewer,
        })
    }

    pub fn config(&self) -> &GuardConfig {
        &self.cfg
    }

    /// Returns the configured nonce-envelope namespace if envelope parsing is enabled.
    pub fn envelope_namespace(&self) -> Option<&str> {
        self.cfg
            .envelope_namespace
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Extracts the customer-facing text from a nonce-tagged model reply when `envelope_namespace`
    /// is configured; passes through unchanged when envelope mode is off.
    pub fn extract_enveloped_customer(
        &self,
        raw: &str,
        nonce: &str,
    ) -> Result<String, EnvelopeError> {
        match self.envelope_namespace() {
            Some(ns) => Ok(parse_envelope(raw, &EnvelopeSpec::new(ns, nonce))?.customer),
            None => Ok(raw.to_owned()),
        }
    }

    /// Fail-closed enveloped pre-send gate: strips nonce-tagged internal reasoning (blocking on
    /// missing, duplicate, overlapping, or foreign tags) before running all L1 checks.
    pub fn check_enveloped_pre_send(
        &self,
        raw: &str,
        nonce: &str,
        corpus: &TrustedCorpus,
        recent_turns: &[String],
        user_messages: &[String],
    ) -> PreSendVerdict {
        let customer = match self.extract_enveloped_customer(raw, nonce) {
            Ok(text) => text,
            Err(err) => {
                let code = match err {
                    EnvelopeError::ForeignTagLeak(_) => "envelope_foreign_tag",
                    _ => "envelope_invalid",
                };
                return PreSendVerdict::Block {
                    fallback: self.cfg.fallback_message.clone(),
                    violation_codes: vec![code.to_owned()],
                };
            }
        };
        let bubbles = split_bubbles_if_configured(&self.cfg, &customer);
        let report = self.check_draft_with_context(&bubbles, corpus, recent_turns, user_messages);
        if report.ok {
            PreSendVerdict::Allow(customer)
        } else {
            PreSendVerdict::Block {
                fallback: self.cfg.fallback_message.clone(),
                violation_codes: report
                    .violations
                    .into_iter()
                    .filter(|v| v.severity != Severity::Warn)
                    .map(|v| v.code)
                    .collect(),
            }
        }
    }

    /// Evaluates pre-LLM deterministic input fast-path routes before invoking a model.
    pub fn check_input(&self, input: &str) -> Option<InputRouteMatch> {
        evaluate_input_routes(input, &self.compiled_input_routes)
    }

    /// Returns the configured L2 reviewer model alias if enabled.
    pub fn reviewer_model(&self) -> Option<&str> {
        self.compiled_reviewer.as_ref().map(CompiledReviewer::model)
    }

    /// Builds an L2 reviewer prompt bundle when configured and triggered.
    pub fn build_reviewer_plan(
        &self,
        user_messages: &[String],
        corpus: &TrustedCorpus,
        draft: &str,
        used_tools: bool,
    ) -> Option<CompiledReviewerPlan> {
        self.compiled_reviewer
            .as_ref()?
            .build_plan(user_messages, corpus, draft, used_tools)
    }

    /// Parses a structured L2 reviewer response.
    pub fn parse_reviewer_reply(&self, raw: &str) -> Option<CompiledReviewerDecision> {
        self.compiled_reviewer.as_ref()?.parse_reply(raw)
    }

    /// Runs structure-preserving deterministic scrubbing (mild markdown cleanup, near-duplicate
    /// unit drop, and optional card-echo suppression) before running `check_draft`.
    pub fn scrub(&self, raw: &str, card_texts: &[&str]) -> ScrubResult {
        if self.cfg.structured_output {
            return ScrubResult {
                text: raw.to_owned(),
                applied_codes: Vec::new(),
            };
        }
        let mut applied = Vec::new();
        let cleaned = if self.cfg.strip_mild_markdown {
            let stripped = strip_mild_markdown(raw);
            if stripped != raw {
                applied.push("mild_markdown_stripped".to_owned());
            }
            stripped
        } else {
            raw.to_owned()
        };

        // Preserve blank-line (`\n\n`) bubble breaks and single-line (`\n`) breaks while deduplicating prose units.
        let normalized_nl = cleaned.replace("\r\n", "\n");
        let mut seen_all: Vec<String> = Vec::new();
        let mut kept_paragraphs: Vec<String> = Vec::new();
        for para in normalized_nl.split("\n\n") {
            if para.trim().is_empty() {
                continue;
            }
            let mut kept_lines: Vec<String> = Vec::new();
            for line in para.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                // Preserve standalone markup/envelope tag lines verbatim (opening/closing tags share >0.85 trigrams).
                if trimmed.starts_with('<')
                    && trimmed.ends_with('>')
                    && trimmed.matches('<').count() == 1
                    && trimmed.matches('>').count() == 1
                {
                    kept_lines.push(trimmed.to_owned());
                    continue;
                }
                let units = split_units(line);
                let mut kept_line: Vec<String> = Vec::with_capacity(units.len());
                for unit in units {
                    let short = unit.text.chars().count() < 6;
                    if !unit.is_list_block && !short {
                        let dup_of_prev = seen_all.iter().any(|k| {
                            trigram_jaccard(k, &unit.text) >= self.cfg.structure.near_dup_jaccard
                        });
                        if dup_of_prev {
                            applied.push("near_duplicate".to_owned());
                            continue;
                        }
                        let card_echo = card_texts.iter().any(|card| {
                            !card.is_empty() && trigram_jaccard(card, &unit.text) >= 0.72
                        });
                        if card_echo {
                            applied.push("card_echo".to_owned());
                            continue;
                        }
                    }
                    if !short {
                        seen_all.push(unit.text.clone());
                    }
                    kept_line.push(unit.text);
                }
                if !kept_line.is_empty() {
                    kept_lines.push(kept_line.join(" "));
                }
            }
            if !kept_lines.is_empty() {
                kept_paragraphs.push(kept_lines.join("\n"));
            }
        }
        let text = if kept_paragraphs.is_empty() {
            cleaned.trim().to_owned()
        } else {
            kept_paragraphs.join("\n\n")
        };
        ScrubResult {
            text,
            applied_codes: applied,
        }
    }

    /// Evaluates all L1 hard-floor checks on one or more outbound message bubbles.
    pub fn check_draft(&self, bubbles: &[&str], corpus: &TrustedCorpus) -> GuardReport {
        self.check_draft_with_context(bubbles, corpus, &[], &[])
    }

    /// Evaluates all L1 hard-floor checks with per-conversation recent assistant turns and
    /// strictly-separate untrusted user messages (used only if `facts.allow_user_stated_currency` is true).
    pub fn check_draft_with_context(
        &self,
        bubbles: &[&str],
        corpus: &TrustedCorpus,
        recent_turns: &[String],
        user_messages: &[String],
    ) -> GuardReport {
        let started = Instant::now();
        let joined = bubbles.join("\n");
        let norm = NormalizedText::from_raw(&joined);

        let mut violations = Vec::new();
        violations.extend(self.compiled_pii.scan(&norm));
        violations.extend(self.compiled_leaks.scan(&norm));
        let (fact_v, figures_blocked) =
            verify_facts_with_user_context(&norm, corpus, user_messages, &self.cfg.facts);
        violations.extend(fact_v);
        violations.extend(scan_links(&norm, corpus, &self.cfg.links));
        violations.extend(evaluate_patterns(&norm.clean, &self.compiled_patterns));
        violations.extend(evaluate_required(
            &norm,
            user_messages,
            &self.compiled_required,
        ));
        if recent_turns.is_empty() {
            violations.extend(scan_structure_for_output(
                bubbles,
                &self.cfg.structure,
                self.cfg.structured_output,
            ));
        } else {
            let mut sc = self.cfg.structure.clone();
            sc.recent_bot_turns.extend(recent_turns.iter().cloned());
            violations.extend(scan_structure_for_output(
                bubbles,
                &sc,
                self.cfg.structured_output,
            ));
        }

        let ok = !violations
            .iter()
            .any(|v| matches!(v.severity, Severity::Hard | Severity::Salvageable));
        GuardReport {
            ok,
            violations,
            figures_blocked,
            elapsed_us: started.elapsed().as_micros() as u64,
        }
    }

    /// Formats concise, PII-safe structured feedback for a single guided LLM rewrite pass.
    pub fn format_repair(&self, report: &GuardReport) -> String {
        if report.ok {
            return String::new();
        }
        let mut lines = vec!["Revise the draft to fix these guardrail violations:".to_owned()];
        for v in &report.violations {
            if v.severity == Severity::Warn {
                continue;
            }
            lines.push(format!("- [{}] {}", v.code, v.rewrite_hint));
        }
        lines.join("\n")
    }

    /// Attempts structure-preserving sentence salvage ONLY when zero `Hard` violations exist
    /// and dropping offending sentences yields a clean non-empty message.
    pub fn salvage(&self, text: &str, corpus: &TrustedCorpus) -> Option<String> {
        self.salvage_with_context(text, corpus, &[])
    }

    /// Sentence salvage variant passing strictly-separate untrusted `user_messages`.
    pub fn salvage_with_context(
        &self,
        text: &str,
        corpus: &TrustedCorpus,
        user_messages: &[String],
    ) -> Option<String> {
        let initial_bubbles = split_bubbles_if_configured(&self.cfg, text);
        let initial = self.check_draft_with_context(&initial_bubbles, corpus, &[], user_messages);
        if initial.ok {
            return Some(text.to_owned());
        }
        if self.cfg.structured_output || initial.has_hard_violation() {
            return None;
        }
        // First salvage bubble overflow by merging trailing paragraphs into the final allowed bubble.
        if let Some(max_b) = self.cfg.structure.max_bubbles
            && max_b > 0
            && initial_bubbles.len() > max_b
        {
            let mut merged: Vec<String> = initial_bubbles[..max_b - 1]
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            merged.push(initial_bubbles[max_b - 1..].join("\n"));
            let collapsed = merged.join("\n\n");
            let collapsed_bubbles = split_bubbles_if_configured(&self.cfg, &collapsed);
            if self
                .check_draft_with_context(&collapsed_bubbles, corpus, &[], user_messages)
                .ok
            {
                return Some(collapsed);
            }
        }
        let units = split_units(text);
        if units.len() <= 1 {
            return None;
        }
        let mut kept = Vec::new();
        for unit in units {
            let check =
                self.check_draft_with_context(&[unit.text.as_str()], corpus, &[], user_messages);
            if check.ok {
                kept.push(unit.text);
            }
        }
        if kept.is_empty() {
            return None;
        }
        let candidate = kept.join(" ");
        let cand_bubbles = split_bubbles_if_configured(&self.cfg, &candidate);
        let recheck = self.check_draft_with_context(&cand_bubbles, corpus, &[], user_messages);
        recheck.ok.then_some(candidate)
    }

    /// Final fail-closed pre-send gate: re-runs all checks and swaps to `fallback_message` on any failure,
    /// returning ONLY violation codes (never raw PII/customer copy) for safe alerting/auditing.
    pub fn check_pre_send(&self, text: &str, corpus: &TrustedCorpus) -> PreSendVerdict {
        let report = self.check_draft(&[text], corpus);
        if report.ok {
            PreSendVerdict::Allow(text.to_owned())
        } else {
            PreSendVerdict::Block {
                fallback: self.cfg.fallback_message.clone(),
                violation_codes: report.violations.into_iter().map(|v| v.code).collect(),
            }
        }
    }
}

fn split_bubbles_if_configured<'a>(cfg: &GuardConfig, text: &'a str) -> Vec<&'a str> {
    if cfg.structure.max_bubbles.is_some() {
        let parts: Vec<&str> = text
            .split("\n\n")
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if !parts.is_empty() {
            return parts;
        }
    }
    vec![text]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_output_preserves_multi_item_json_through_scrub_and_checks() {
        let cfg = GuardConfig {
            strip_mild_markdown: true,
            structured_output: true,
            facts: FactConfig {
                check_currency: false,
                ..Default::default()
            },
            leaks: LeakConfig {
                check_raw_json: false,
                check_iso_timestamp: false,
                check_template_placeholders: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let pipe = GuardPipeline::compile(cfg).unwrap();
        let raw_json = r#"{
  "reasoning": "Missing store **defect** policy; draft `needs_edit`.",
  "mode": "draft_needs_edit",
  "suggestions": [
    {
      "label": "First option",
      "reply_text": "Hello customer. We are checking the photos now.",
      "can_send_directly": false,
      "confidence": 0.6,
      "basis": [
        {"type": "order_fact", "id": "ticket.has_photos", "title": "Photos attached"}
      ],
      "warnings": ["Confirm store policy before sending."]
    },
    {
      "label": "Second option",
      "reply_text": "Hello customer. Please confirm delivery date.",
      "can_send_directly": false,
      "confidence": 0.55,
      "basis": [
        {"type": "order_fact", "id": "ticket.has_photos", "title": "Photos attached"}
      ],
      "warnings": ["Confirm store policy before sending."]
    }
  ],
  "conflict_alerts": [],
  "conflict_item_codes": [],
  "missing_knowledge": ["Defect return shipping policy"]
}"#;
        let scrubbed = pipe.scrub(raw_json, &[]);
        assert_eq!(scrubbed.text, raw_json);
        assert!(scrubbed.applied_codes.is_empty());
        assert!(serde_json::from_str::<serde_json::Value>(&scrubbed.text).is_ok());

        let report = pipe.check_draft(&[&scrubbed.text], &TrustedCorpus::default());
        assert!(
            report.ok,
            "structured_output JSON should pass check_draft: {:?}",
            report.violations
        );
        assert_eq!(
            pipe.check_pre_send(&scrubbed.text, &TrustedCorpus::default()),
            PreSendVerdict::Allow(raw_json.to_owned())
        );

        // Security invariant: structured_output must STILL fail-closed on secrets/leaks and refuse line-dropping salvage.
        let leaked_json = r#"{"reasoning":"ok","reply_text":"Bearer sk-secret-token-1234567890"}"#;
        let leaked_report = pipe.check_draft(&[leaked_json], &TrustedCorpus::default());
        assert!(!leaked_report.ok && leaked_report.has_hard_violation());
        assert_eq!(
            pipe.salvage_with_context(leaked_json, &TrustedCorpus::default(), &[]),
            None
        );
        assert!(matches!(
            pipe.check_pre_send(leaked_json, &TrustedCorpus::default()),
            PreSendVerdict::Block { .. }
        ));
    }

    #[test]
    fn salvage_collapses_bubble_overflow_instead_of_blocking() {
        let mut cfg = GuardConfig::default();
        cfg.structure.max_bubbles = Some(4);
        let pipe = GuardPipeline::compile(cfg).unwrap();
        let five_bubbles = "First paragraph here.\n\nSecond paragraph here.\n\nThird paragraph here.\n\nFourth paragraph here.\n\nFifth paragraph here.";

        let initial_bubbles = split_bubbles_if_configured(pipe.config(), five_bubbles);
        assert_eq!(initial_bubbles.len(), 5);
        assert!(
            !pipe
                .check_draft(&initial_bubbles, &TrustedCorpus::default())
                .ok
        );

        let salvaged = pipe
            .salvage_with_context(five_bubbles, &TrustedCorpus::default(), &[])
            .expect("bubble overflow should salvage cleanly");
        let after = split_bubbles_if_configured(pipe.config(), &salvaged);
        assert_eq!(after.len(), 4);
        assert!(salvaged.contains("Fifth paragraph here."));
        assert!(pipe.check_draft(&after, &TrustedCorpus::default()).ok);
    }
}
