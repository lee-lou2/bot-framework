//! Structured-output and bubble-overflow tests that reach private pipeline helpers.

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
    assert!(pipe.structured_output());
    let leaked_json = r#"{"reasoning":"ok","reply_text":"Bearer sk-secret-token-1234567890"}"#;
    let leaked_report = pipe.check_draft(&[leaked_json], &TrustedCorpus::default());
    assert!(!leaked_report.ok && leaked_report.has_hard_violation());
    let repair = pipe.format_repair(&leaked_report);
    assert!(
        repair.contains("ONLY valid JSON"),
        "structured_output repair prompt must preserve JSON schema: {repair}"
    );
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

#[test]
fn check_duplicates_false_skips_dedup_and_repeat_checks_without_enabling_json_mode() {
    let default_cfg: GuardConfig = serde_json::from_str("{}").unwrap();
    assert!(default_cfg.structure.check_duplicates);
    assert!(!default_cfg.structured_output);

    let cfg: GuardConfig = serde_json::from_str(
        r#"{
            "strip_mild_markdown": true,
            "structured_output": false,
            "structure": { "check_duplicates": false },
            "leaks": { "tool_names": ["internal.query"] }
        }"#,
    )
    .unwrap();
    let pipe = GuardPipeline::compile(cfg).unwrap();
    assert!(!pipe.structured_output());
    assert!(!pipe.config().structure.check_duplicates);

    let repeated = "**Summary** — Confirmed today.\nConfirmed today.";
    let scrubbed = pipe.scrub(repeated, &[]);
    assert_eq!(
        scrubbed.text,
        "Summary — Confirmed today.\nConfirmed today."
    );
    assert_eq!(scrubbed.applied_codes, vec!["mild_markdown_stripped"]);

    let recent = vec!["Summary — Confirmed today.\nConfirmed today.".to_owned()];
    let report =
        pipe.check_draft_with_context(&[&scrubbed.text], &TrustedCorpus::default(), &recent, &[]);
    assert!(
        report.ok,
        "check_duplicates=false must skip repeat_sentence and near_duplicate_reply: {:?}",
        report.violations
    );

    // Non-duplicate L1 checks still run and produce prose repair instructions (never JSON-only).
    let leaked = "Checked via internal.query.\nChecked via internal.query.";
    let leaked_report = pipe.check_draft(&[leaked], &TrustedCorpus::default());
    assert!(!leaked_report.ok);
    assert!(
        leaked_report
            .violations
            .iter()
            .any(|v| v.code == "internal_leak_tool")
    );
    assert!(
        !leaked_report
            .violations
            .iter()
            .any(|v| v.code == "repeat_sentence")
    );
    let repair = pipe.format_repair(&leaked_report);
    assert!(
        !repair.contains("ONLY valid JSON"),
        "prose bot with check_duplicates=false must not get JSON-only repair prompt: {repair}"
    );
}
