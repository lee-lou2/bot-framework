//! Scrub and salvage tests: surviving text stays byte-identical, URLs are never split, and near-duplicate removal keeps differing facts.

use crate::{
    GuardConfig, GuardPipeline, PatternRule, Severity, StructureConfig, TrustedCorpus,
    split_sentences, strip_mild_markdown,
};

fn pipeline(cfg: GuardConfig) -> GuardPipeline {
    GuardPipeline::compile(cfg).unwrap()
}

fn promise_rule() -> PatternRule {
    PatternRule {
        code: "bot_promise".into(),
        severity: Severity::Salvageable,
        pattern: r"(?i)I will call you".into(),
        after_neg: vec![],
        before_cond: vec![],
        safe_context: vec![],
        window_chars: 20,
        rewrite_hint: "Do not promise a manual follow-up.".into(),
    }
}

#[test]
fn urls_with_query_strings_pass_scrub_byte_for_byte() {
    let pipe = pipeline(GuardConfig::default());
    for line in [
        "https://www.youtube.com/watch?v=AbC_dEf-123",
        "https://example.com/board/?idx=12",
        "Here it is: https://example.com/board/?idx=12 and https://example.com/a!b?c=d.",
        "(see https://example.com/find?q=a&page=2)",
        "링크는 https://example.com/검색?q=신발 입니다. 확인해 주세요!",
        "www.example.com/watch?v=1 or example.com/watch?v=2",
        "Double  spaces.  And!No space?All kept.",
    ] {
        let out = pipe.scrub(line, &[]);
        assert_eq!(out.text, line);
        assert!(
            out.applied_codes.is_empty(),
            "{line}: {:?}",
            out.applied_codes
        );
    }
}

#[test]
fn sentences_split_after_a_url_but_never_inside_it() {
    assert_eq!(
        split_sentences("Watch https://example.com/watch?v=1! Seen https://example.com/a? Yes."),
        [
            "Watch https://example.com/watch?v=1!",
            "Seen https://example.com/a?",
            "Yes."
        ]
    );
    assert_eq!(
        split_sentences("Docs (https://example.com/a_(b)?c=1). Next."),
        ["Docs (https://example.com/a_(b)?c=1).", "Next."]
    );
    // Look-alikes without a URL keep splitting.
    assert_eq!(
        split_sentences("정말요?네 맞아요!"),
        ["정말요?", "네 맞아요!"]
    );
    assert_eq!(split_sentences("Really?Yes."), ["Really?", "Yes."]);
    assert_eq!(
        split_sentences("Is it example.com? No."),
        ["Is it example.com?", "No."]
    );
}

#[test]
fn a_dropped_repeat_leaves_the_rest_of_its_line_untouched() {
    let pipe = pipeline(GuardConfig::default());
    let out = pipe.scrub(
        "주문 확인 중입니다.  자세한 내용은 https://example.com/o?id=7 참고하세요. 주문 확인 중입니다.",
        &[],
    );
    assert_eq!(
        out.text,
        "주문 확인 중입니다.  자세한 내용은 https://example.com/o?id=7 참고하세요."
    );
    assert_eq!(out.applied_codes, ["near_duplicate"]);
}

#[test]
fn markdown_stripping_leaves_urls_alone() {
    assert_eq!(
        strip_mild_markdown("**Link**: https://example.com/a__b__c?x=1 and __done__"),
        "Link: https://example.com/a__b__c?x=1 and done"
    );
    assert_eq!(
        strip_mild_markdown("**https://example.com/a?b=1**"),
        "https://example.com/a?b=1"
    );
}

#[test]
fn salvage_drops_only_the_offending_sentence_and_keeps_urls_and_line_breaks() {
    let pipe = pipeline(GuardConfig {
        patterns: vec![promise_rule()],
        ..GuardConfig::default()
    });
    let draft = "Video: https://example.com/watch?v=ABC\n\n- first item\n- second item\nI will call you later. Thanks for waiting.";
    assert_eq!(
        pipe.salvage(draft, &TrustedCorpus::default()).as_deref(),
        Some(
            "Video: https://example.com/watch?v=ABC\n\n- first item\n- second item\nThanks for waiting."
        )
    );
}

#[test]
fn salvage_still_collapses_paragraphs_when_the_bubble_limit_needs_it() {
    let pipe = pipeline(GuardConfig {
        patterns: vec![promise_rule()],
        structure: StructureConfig {
            max_bubbles: Some(1),
            ..StructureConfig::default()
        },
        ..GuardConfig::default()
    });
    assert_eq!(
        pipe.salvage(
            "First part here.\n\nI will call you.\n\nLast part here.",
            &TrustedCorpus::default()
        )
        .as_deref(),
        Some("First part here. Last part here.")
    );
}

#[test]
fn a_query_string_is_not_a_question_about_an_answered_slot() {
    let pipe = pipeline(GuardConfig {
        structure: StructureConfig {
            answered_slot_patterns: vec!["(?i)size".into()],
            ..StructureConfig::default()
        },
        ..GuardConfig::default()
    });
    let corpus = TrustedCorpus::default();
    let link = "The chart is at https://example.com/chart?size=1 for you.";
    assert!(pipe.check_draft(&[link], &corpus).ok);
    let asked = pipe.check_draft(&["What size do you wear?"], &corpus);
    assert!(
        asked
            .violations
            .iter()
            .any(|v| v.code == "repeat_question_loop")
    );
}
