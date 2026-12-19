//! Hardening tests for Korean non-currency suffixes, foreign-script leaks, reviewer failure policies, and opt-in nonce envelopes.

use crate::{
    EnvelopeError, FactConfig, GuardConfig, GuardPipeline, PreSendVerdict, ReviewerConfig,
    ReviewerMode, ReviewerOnError, StructureConfig, TargetScript, TrustedCorpus,
};

#[test]
fn korean_non_currency_compound_nouns_pass_while_real_currency_still_blocks() {
    let cfg = GuardConfig {
        facts: FactConfig {
            check_currency: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let pipe = GuardPipeline::compile(cfg).unwrap();
    let empty = TrustedCorpus::default();

    // Must pass: non-currency Korean compound words after digits.
    let must_pass = [
        "저희 정책의 1원칙은 투명한 안내입니다.",
        "2원화 구조로 운영되며 3원색 컬러를 제공합니다.",
        "1원룸 배송과 1원피스 상품은 모두 기본 규정 대상입니다.",
        "1원데이 클래스와 1원터치 결제를 지원합니다.",
        "1원산지 표기와 1원소 규정을 확인해 주세요.",
    ];
    for text in must_pass {
        let rep = pipe.check_draft(&[text], &empty);
        assert!(
            rep.ok,
            "non-currency Korean noun should pass: `{text}` -> {:?}",
            rep.violations
        );
    }

    // Must block: real currency expressions including copulas, ranges, commas, and scaled units.
    let must_block = [
        "배송비는 3,000원입니다.",
        "환불액은 5,000원정도입니다.",
        "환불 기준은 5000원초과 또는 5,000원기준입니다.",
        "추가 금액 100원단위로 차감되며 5,000원조정됩니다.",
        "할인가 10,000원대 상품입니다.",
        "추가 비용 5000원짜리 옵션입니다.",
        "총 환불 금액은 10,000원화 기준으로 처리됩니다.",
        "최대 1만원까지 지원됩니다.",
        "환불액은 2만원원칙과 무관하게 2만원입니다.",
    ];
    for text in must_block {
        let rep = pipe.check_draft(&[text], &empty);
        assert!(
            !rep.ok
                && rep
                    .violations
                    .iter()
                    .any(|v| v.code == "ungrounded_currency"),
            "real ungrounded currency must block: `{text}` -> {:?}",
            rep.violations
        );
    }
}

#[test]
fn forbid_foreign_scripts_catches_stray_leaks_while_allowing_brands_and_punctuation() {
    let cfg = GuardConfig {
        structure: StructureConfig {
            target_script: Some(TargetScript::Hangul),
            forbid_foreign_scripts: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let pipe = GuardPipeline::compile(cfg).unwrap();
    let empty = TrustedCorpus::default();

    // Must pass: Korean prose with Latin brand names, diacritics, middle dots, and digits.
    let allowed = [
        "고객님께서 주문하신 Maison Lumière · Café Noir 상품은 검수 완료 후 내일 정상 출고될 예정입니다.",
        "주문하신 상품의 배송 조회는 UPS·FedEx 운송장 번호 123456으로 바로 확인하실 수 있습니다.",
        "문의하신 Chloé 및 Hermès 스타일 액세서리 상품의 교환 및 반품 절차를 안내해 드립니다.",
    ];
    for text in allowed {
        let rep = pipe.check_draft(&[text], &empty);
        assert!(
            rep.ok,
            "brand names and middle dots must pass: `{text}` -> {:?}",
            rep.violations
        );
    }

    // Must block: even short stray Japanese, Chinese, Cyrillic, or Arabic leaks inside Korean prose.
    let blocked = [
        "주문 취소는 取消·交換 절차에 따라 안내해 드립니다.",
        "배송 안내: ご案内いたします. 영업일 기준 2일 소요됩니다.",
        "주문 상태 확인 중입니다 カタカナ 혼입 테스트입니다.",
        "고객님의 주문 번호는 Привет 확인 후 안내드리겠습니다.",
        "배송 문의 접수되었습니다 مرحبا 잠시만 기다려 주세요.",
        "보충 한자 혼입 테스트 𠮷 안내 문구입니다.",
        "라오 문자 혼입 테스트 ສະບາຍດີ 안내 문구입니다.",
    ];
    for text in blocked {
        let rep = pipe.check_draft(&[text], &empty);
        assert!(
            !rep.ok
                && rep
                    .violations
                    .iter()
                    .any(|v| v.code == "foreign_script_leak")
                && rep.has_hard_violation(),
            "stray foreign script must hard-block: `{text}` -> {:?}",
            rep.violations
        );
    }

    // Default off must preserve backwards-compatible behavior.
    let mut off_cfg = GuardConfig::default();
    off_cfg.structure.target_script = Some(TargetScript::Hangul);
    let off_pipe = GuardPipeline::compile(off_cfg).unwrap();
    let rep = off_pipe.check_draft(
        &["주문 취소는 取消 절차에 따라 영업일 기준 2일 내 처리됩니다."],
        &empty,
    );
    assert!(rep.ok, "forbid_foreign_scripts defaults to false");
}

#[test]
fn reviewer_on_error_defaults_fail_open_and_parses_abstain_and_fail_closed() {
    let default_cfg: ReviewerConfig =
        serde_json::from_str(r#"{"mode":"always","model":"reviewer_alias"}"#).unwrap();
    assert_eq!(default_cfg.on_error, ReviewerOnError::FailOpen);

    for (raw, expected) in [
        ("fail_open", ReviewerOnError::FailOpen),
        ("abstain", ReviewerOnError::Abstain),
        ("fail_closed", ReviewerOnError::FailClosed),
    ] {
        let cfg = GuardConfig {
            reviewer: ReviewerConfig {
                mode: ReviewerMode::Always,
                model: "reviewer_alias".into(),
                on_error: expected,
                ..Default::default()
            },
            ..Default::default()
        };
        let json = serde_json::to_string(&cfg.reviewer).unwrap();
        assert!(json.contains(raw));
        let pipe = GuardPipeline::compile(cfg).unwrap();
        let plan = pipe
            .build_reviewer_plan(&["hello".into()], &TrustedCorpus::default(), "draft", false)
            .expect("reviewer plan");
        assert_eq!(plan.on_error, expected);
    }
}

#[test]
fn envelope_namespace_strips_internal_reasoning_and_fails_closed_on_forgery() {
    // Reject invalid namespaces at compile time.
    let bad = GuardConfig {
        envelope_namespace: Some("bad namespace!".into()),
        ..Default::default()
    };
    assert!(GuardPipeline::compile(bad).is_err());

    let cfg = GuardConfig {
        envelope_namespace: Some("acme".into()),
        facts: FactConfig {
            check_currency: true,
            ..Default::default()
        },
        fallback_message: "Safe fallback.".into(),
        ..Default::default()
    };
    let pipe = GuardPipeline::compile(cfg).unwrap();
    let mut corpus = TrustedCorpus::default();
    corpus.add_trusted_doc("Standard shipping is $12.");

    // Internal reasoning may mention internal figures/notes without triggering customer-facing L1 blocks.
    let valid_raw = "<acme-internal-a1b2c3d4>\nChecked internal cost $999 and SKU-42.\n</acme-internal-a1b2c3d4>\n<acme-customer-a1b2c3d4>\nStandard shipping is $12.\n</acme-customer-a1b2c3d4>";
    assert_eq!(
        pipe.extract_enveloped_customer(valid_raw, "a1b2c3d4")
            .unwrap(),
        "Standard shipping is $12."
    );
    assert_eq!(
        pipe.check_enveloped_pre_send(valid_raw, "a1b2c3d4", &corpus, &[], &[]),
        PreSendVerdict::Allow("Standard shipping is $12.".into())
    );

    // Wrong nonce / missing tag / foreign tag leak must fail closed.
    assert_eq!(
        pipe.extract_enveloped_customer(valid_raw, "deadbeef"),
        Err(EnvelopeError::MissingOrDuplicateTag("internal"))
    );
    assert_eq!(
        pipe.check_enveloped_pre_send(valid_raw, "deadbeef", &corpus, &[], &[]),
        PreSendVerdict::Block {
            fallback: "Safe fallback.".into(),
            violation_codes: vec!["envelope_invalid".into()],
        }
    );

    let forged = "<acme-internal-a1b2c3d4>ok</acme-internal-a1b2c3d4>\n<acme-customer-a1b2c3d4>Hello <acme-internal-0000>leak</acme-customer-a1b2c3d4>";
    assert_eq!(
        pipe.check_enveloped_pre_send(forged, "a1b2c3d4", &corpus, &[], &[]),
        PreSendVerdict::Block {
            fallback: "Safe fallback.".into(),
            violation_codes: vec!["envelope_foreign_tag".into()],
        }
    );

    // Cross-namespace foreign envelope tag inside customer output must also fail closed.
    let cross_ns = "<acme-internal-a1b2c3d4>ok</acme-internal-a1b2c3d4>\n<acme-customer-a1b2c3d4>Hello <other-internal-1234>leak</acme-customer-a1b2c3d4>";
    assert_eq!(
        pipe.check_enveloped_pre_send(cross_ns, "a1b2c3d4", &corpus, &[], &[]),
        PreSendVerdict::Block {
            fallback: "Safe fallback.".into(),
            violation_codes: vec!["envelope_foreign_tag".into()],
        }
    );

    // Ungrounded customer currency inside valid envelope still fails closed via L1 check.
    let ungrounded = "<acme-internal-a1b2c3d4>ok</acme-internal-a1b2c3d4>\n<acme-customer-a1b2c3d4>Your refund is $999.</acme-customer-a1b2c3d4>";
    match pipe.check_enveloped_pre_send(ungrounded, "a1b2c3d4", &corpus, &[], &[]) {
        PreSendVerdict::Block {
            fallback,
            violation_codes,
        } => {
            assert_eq!(fallback, "Safe fallback.");
            assert!(violation_codes.iter().any(|c| c == "ungrounded_currency"));
        }
        other => panic!("expected Block, got {other:?}"),
    }
}
