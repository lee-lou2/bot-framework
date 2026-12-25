//! Scrub and salvage tests: surviving text stays byte-identical, URLs are never split, and near-duplicate removal keeps differing facts.

use crate::{
    GuardConfig, GuardPipeline, NormalizedText, PatternRule, Severity, StructureConfig,
    TrustedCorpus, split_sentences, strip_mild_markdown, structure::Wording,
};
use std::collections::BTreeSet;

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

#[test]
fn units_that_differ_in_a_number_link_or_identifier_are_not_duplicates() {
    let pipe = pipeline(GuardConfig::default());
    for raw in [
        "Ticket 101 answered by the support team\nTicket 102 answered by the support team",
        "오늘 오전 기준으로 담당자 답변을 기다리는 고객 문의는 모두 3건입니다. 오늘 오전 기준으로 담당자 답변을 기다리는 고객 문의는 모두 5건입니다.",
        "https://example.com/watch?v=AbC_dEf-123\nhttps://example.com/watch?v=AbC_dEf-124",
        "https://example.com/watch?v=abcdefghijk\nhttps://example.com/watch?v=abcdefghijK",
        "Deployed api.example.com to production without errors. Deployed web.example.com to production without errors.",
        "The nightly-report job finished without any errors on the main server. The weekly-report job finished without any errors on the main server.",
        "KRW settlement is completed for this month. USD settlement is completed for this month.",
        "Team 1 beat team 2 in the final match of the season today. Team 2 beat team 1 in the final match of the season today.",
    ] {
        let out = pipe.scrub(raw, &[]);
        assert_eq!(out.text, raw);
        assert!(
            out.applied_codes.is_empty(),
            "{raw}: {:?}",
            out.applied_codes
        );
        let report = pipe.check_draft(&[raw], &TrustedCorpus::default());
        assert!(report.ok, "{raw}: {:?}", report.violations);
    }
    let out = pipe.scrub(
        "Order 102 shipped to the customer today.",
        &["Order 101 shipped to the customer today"],
    );
    assert!(out.applied_codes.is_empty(), "{:?}", out.applied_codes);
}

#[test]
fn repeats_that_state_the_same_facts_are_still_dropped() {
    let pipe = pipeline(GuardConfig::default());
    for (raw, kept) in [
        (
            "담당자에게 전달하고 확인 중입니다. 담당자에게 전달하고 확인 중입니다!",
            "담당자에게 전달하고 확인 중입니다.",
        ),
        (
            "Order 101 is on its way to you now and should arrive soon. Order 101 is on its way to you now and should arrive very soon.",
            "Order 101 is on its way to you now and should arrive soon.",
        ),
        (
            "Details: https://example.com/a?id=7 for you.\nDetails: https://example.com/a?id=7, for you.",
            "Details: https://example.com/a?id=7 for you.",
        ),
    ] {
        let out = pipe.scrub(raw, &[]);
        assert_eq!(out.text, kept);
        assert_eq!(out.applied_codes, ["near_duplicate"]);
    }
}

#[test]
fn a_reply_with_a_new_figure_does_not_repeat_the_previous_reply() {
    let pipe = pipeline(GuardConfig::default());
    let previous =
        ["오늘 오전 기준으로 담당자 답변을 기다리는 고객 문의는 모두 3건입니다.".to_owned()];
    let check = |draft: &str| {
        pipe.check_draft_with_context(&[draft], &TrustedCorpus::default(), &previous, &[])
    };
    assert!(check("오늘 오전 기준으로 담당자 답변을 기다리는 고객 문의는 모두 5건입니다.").ok);
    let repeated = check(&previous[0]);
    assert_eq!(repeated.violations[0].code, "near_duplicate_reply");
}

/// The plain definition of similarity, against which the prepared comparison is checked.
fn jaccard_of_sets(a: &str, b: &str) -> f64 {
    let grams = |text: &str| -> BTreeSet<String> {
        let chars: Vec<char> = NormalizedText::from_raw(text).compact.chars().collect();
        match chars.len() {
            0 => BTreeSet::new(),
            1 | 2 => BTreeSet::from([chars.iter().collect()]),
            _ => chars.windows(3).map(|w| w.iter().collect()).collect(),
        }
    };
    let (a, b) = (grams(a), grams(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    a.intersection(&b).count() as f64 / a.union(&b).count() as f64
}

#[test]
fn prepared_wordings_compare_exactly_like_sets_of_trigrams() {
    let mut texts: Vec<String> = [
        "",
        " ",
        "a",
        "ab",
        "ba",
        "abc",
        "ab ab ab",
        "aaaaaa",
        "환불",
        "환불은 7일 이내에 됩니다.",
        "환불은 8일 이내에 됩니다.",
        "Refunds take 7 days.",
        "Refunds take seven days.",
        "ＲＥＦＵＮＤＳ take 7 days.",
        "\u{10ffff}\u{10ffff}\u{10ffff}",
        "🙂🙂🙂🙂",
    ]
    .map(str::to_owned)
    .to_vec();
    let words = [
        "refund",
        "order",
        "배송",
        "SKU-9X",
        "https://a.example/b",
        "7",
        "is",
        "late",
    ];
    let mut seed = 7usize;
    for length in 1..40 {
        let mut text = String::new();
        for _ in 0..length % 9 + 1 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345) % (1 << 31);
            text.push_str(words[seed / 65_536 % words.len()]);
            text.push(' ');
        }
        texts.push(text);
    }
    for a in &texts {
        for b in &texts {
            let expected = jaccard_of_sets(a, b);
            let (left, right) = (Wording::new(a), Wording::new(b));
            assert_eq!(left.similarity(&right), expected, "{a:?} / {b:?}");
            // The length shortcut must never decide differently.
            let same_facts = left.near_duplicate(&right, -1.0);
            for threshold in [0.0, 0.3, 0.72, 0.78, 1.0, 1.5] {
                assert_eq!(
                    left.near_duplicate(&right, threshold),
                    expected >= threshold && same_facts,
                    "{a:?} / {b:?} at {threshold}"
                );
            }
        }
    }
}
