//! Strategy behavior tests: inline expiry enforcement, 25K cliff lint, 2-hop relations, bi-temporal revisions, mirror quarantine, oracle outage abstain, optimistic sync lock, and cross-collection precedence.

use super::*;
use crate::{
    engine::KnowledgeEngine,
    loader::LoadedFolder,
    sync::{RemoteRecord, apply_sync, compute_diff, verify_write_precondition},
    tree::{DecisionTreeCorpus, TreeItem, TreeNode},
};
use std::{fs, sync::Arc};
use tempfile::tempdir;

#[test]
fn inline_pack_detects_expiry_and_rejects_or_recompiles() {
    let dir = tempdir().unwrap();
    let s = spec(
        "promo",
        Strategy::InlineCached,
        AuthorityTier::Policy,
        ScopePolicy::Unscoped,
    );
    let mut promo = make_doc(
        "policy:winter-promo",
        "promo",
        "겨울 무료반품 이벤트",
        "12월 5일까지 무료 반품 지원",
        None,
        AuthorityTier::Policy,
    );
    promo.valid_from = Some("2026-12-01".into());
    promo.valid_until = Some("2026-12-05".into());
    let base = make_doc(
        "policy:standard",
        "promo",
        "기본 반품 정책",
        "편도 3,500원",
        None,
        AuthorityTier::Policy,
    );

    let engine = KnowledgeEngine::from_loaded(
        LoadedFolder {
            root: dir.path().to_path_buf(),
            manifest: KnowledgeManifest {
                version: 1,
                guide_path: "GUIDE.md".into(),
                collections: vec![s],
            },
            guide: Some("# Guide".into()),
            documents: vec![promo, base],
            load_issues: Vec::new(),
        },
        &dir.path().join("knowledge.index.db"),
        "2026-12-02",
        None,
    )
    .unwrap();

    // Compiled on 2026-12-02: both docs active, earliest_expiry = 2026-12-05.
    let pack = engine
        .inline_pack("promo", None, "2026-12-02", false)
        .unwrap();
    assert_eq!(pack.earliest_expiry.as_deref(), Some("2026-12-05"));
    assert_eq!(pack.active_doc_ids.len(), 2);

    // On 2026-12-06 without auto_recompile, fails closed with StaleInlinePack.
    let err = engine
        .inline_pack("promo", None, "2026-12-06", false)
        .unwrap_err();
    match err {
        KnowledgeError::StaleInlinePack { expired_ids, .. } => {
            assert_eq!(expired_ids, vec!["policy:winter-promo"]);
        }
        other => panic!("expected StaleInlinePack, got {other:?}"),
    }

    // With auto_recompile = true, expired doc is dropped cleanly.
    let refreshed = engine
        .inline_pack("promo", None, "2026-12-06", true)
        .unwrap();
    assert_eq!(refreshed.active_doc_ids, vec!["policy:standard"]);
    assert!(!refreshed.rendered.contains("12월 5일까지 무료 반품"));

    // ExpiredPolicy::RejectBoot must refuse booting with an already-expired active doc.
    let mut strict_spec = spec(
        "strict",
        Strategy::InlineCached,
        AuthorityTier::Policy,
        ScopePolicy::Unscoped,
    );
    strict_spec.on_expired = ExpiredPolicy::RejectBoot;
    let mut expired = make_doc(
        "policy:old",
        "strict",
        "만료 공지",
        "지난 프로모션",
        None,
        AuthorityTier::Policy,
    );
    expired.valid_until = Some("2026-12-01".into());
    let boot = KnowledgeEngine::from_loaded(
        LoadedFolder {
            root: dir.path().to_path_buf(),
            manifest: KnowledgeManifest {
                version: 1,
                guide_path: "GUIDE.md".into(),
                collections: vec![strict_spec],
            },
            guide: Some("# Guide".into()),
            documents: vec![expired],
            load_issues: Vec::new(),
        },
        &dir.path().join("strict.db"),
        "2026-12-09",
        None,
    );
    assert!(matches!(boot, Err(KnowledgeError::BootRejected { .. })));
}

#[test]
fn auto_strategy_emits_cliff_warning_when_crossing_inline_limit() {
    let dir = tempdir().unwrap();
    let mut s = spec(
        "docs",
        Strategy::Auto,
        AuthorityTier::Policy,
        ScopePolicy::Unscoped,
    );
    s.inline_token_limit = 50;
    let big = make_doc(
        "policy:large",
        "docs",
        "대용량 문서",
        &"반품 환불 교환 배송 정책 안내 문구입니다. ".repeat(40),
        None,
        AuthorityTier::Policy,
    );
    let engine = KnowledgeEngine::from_loaded(
        LoadedFolder {
            root: dir.path().to_path_buf(),
            manifest: KnowledgeManifest {
                version: 1,
                guide_path: "GUIDE.md".into(),
                collections: vec![s],
            },
            guide: Some("# Guide".into()),
            documents: vec![big],
            load_issues: Vec::new(),
        },
        &dir.path().join("cliff.db"),
        "2026-12-09",
        None,
    )
    .unwrap();
    assert_eq!(
        engine.resolved_strategy("docs"),
        Some(ResolvedStrategy::IndexedGraph)
    );
    assert!(
        engine
            .lint_issues()
            .iter()
            .any(|i| i.code == LintCode::StrategyTransitionCliff)
    );
}

#[test]
fn indexed_graph_expands_two_hop_relations_bitemporal_revisions_and_quarantines_mirrors() {
    let dir = tempdir().unwrap();
    let s = spec(
        "kb",
        Strategy::IndexedGraph,
        AuthorityTier::Policy,
        ScopePolicy::Unscoped,
    );

    let mut prod = make_doc(
        "product:leather-bag",
        "kb",
        "베지터블 가죽 토트백",
        "천연 소가죽 토트백 SKU-BAG-01",
        None,
        AuthorityTier::Canonical,
    );
    prod.kind = "product".into();
    prod.sku = Some("SKU-BAG-01".into());
    prod.relations.policy_ref.push("policy:return-base".into());

    let mut base_pol = make_doc(
        "policy:return-base",
        "kb",
        "기본 반품 정책",
        "기본 반품 배송비는 3,500원입니다.",
        None,
        AuthorityTier::Policy,
    );
    base_pol.revisions.push(DocRevision {
        version_no: 1,
        tx_from: "2026-01-01T00:00:00Z".into(),
        tx_to: Some("2026-06-01T00:00:00Z".into()),
        title: "기본 반품 정책 (구버전)".into(),
        summary: "구버전 편도 2,500원".into(),
        body: "2026년 상반기 편도 배송비는 2,500원이었습니다.".into(),
        status: "active".into(),
        valid_from: None,
        valid_until: None,
        relations: DocRelations::default(),
        sha256: "rev1".into(),
    });

    let mut vip_override = make_doc(
        "policy:vip-free-return",
        "kb",
        "VIP 무료 반품 특례",
        "VIP 회원은 월 2회 반품 배송비 무료입니다.",
        None,
        AuthorityTier::Policy,
    );
    vip_override
        .relations
        .overrides
        .push("policy:return-base".into());

    let mirror = make_doc(
        "policy:mirror-old-return",
        "kb",
        "반품 정책 미러 사본",
        "반품 배송비 안내 구형 미러 문서",
        None,
        AuthorityTier::Mirror,
    );

    let engine = KnowledgeEngine::from_loaded(
        LoadedFolder {
            root: dir.path().to_path_buf(),
            manifest: KnowledgeManifest {
                version: 1,
                guide_path: "GUIDE.md".into(),
                collections: vec![s],
            },
            guide: Some("# Guide".into()),
            documents: vec![prod, base_pol, vip_override, mirror],
            load_issues: Vec::new(),
        },
        &dir.path().join("graph.db"),
        "2026-12-09",
        None,
    )
    .unwrap();

    // 2-hop governing expansion: SKU-BAG-01 -> return-base (hop 1) -> vip-free-return (hop 2 via inverse overridden_by).
    let resp = engine
        .query(&QueryRequest::new("SKU-BAG-01", "2026-12-09"))
        .unwrap();
    assert_eq!(resp.hits[0].doc_id, "product:leather-bag");
    assert_eq!(resp.hits[0].match_kind, "alias_exact");
    let gov_ids: Vec<(&str, u8)> = resp.hits[0]
        .governing
        .iter()
        .map(|g| (g.target_id.as_str(), g.hop))
        .collect();
    assert!(gov_ids.contains(&("policy:return-base", 1)), "{gov_ids:?}");
    assert!(
        gov_ids.contains(&("policy:vip-free-return", 2)),
        "{gov_ids:?}"
    );

    // Bi-temporal read_doc: historical tx_time (2026-03-15) returns v1; pre-history flags coverage_gap.
    let hist = engine
        .read_doc("kb", "policy:return-base", None, "2026-03-15")
        .unwrap()
        .unwrap();
    assert_eq!(hist.version_no, 1);
    assert!(!hist.coverage_gap);
    assert!(hist.body.contains("2,500원"));

    let gap = engine
        .read_doc("kb", "policy:return-base", None, "2025-01-01")
        .unwrap()
        .unwrap();
    assert!(gap.coverage_gap);

    // Curated > Mirror quarantine: 2 active curated hits (`return-base` + `vip-free-return`) quarantine mirror.
    let q = engine
        .query(&QueryRequest::new("반품 배송비", "2026-12-09"))
        .unwrap();
    assert!(
        !q.hits
            .iter()
            .any(|h| h.doc_id == "policy:mirror-old-return"),
        "mirror should be quarantined when >=2 curated docs match: {:?}",
        q.hits.iter().map(|h| &h.doc_id).collect::<Vec<_>>()
    );
}

#[test]
fn decision_tree_abstains_safely_on_oracle_outage() {
    let dir = tempdir().unwrap();
    let s = spec(
        "faq",
        Strategy::DecisionTree,
        AuthorityTier::Faq,
        ScopePolicy::Unscoped,
    );
    let mut engine = KnowledgeEngine::from_loaded(
        LoadedFolder {
            root: dir.path().to_path_buf(),
            manifest: KnowledgeManifest {
                version: 1,
                guide_path: "GUIDE.md".into(),
                collections: vec![s],
            },
            guide: Some("# Guide".into()),
            documents: Vec::new(),
            load_issues: Vec::new(),
        },
        &dir.path().join("tree.db"),
        "2026-12-09",
        Some(Arc::new(FailingOracle)),
    )
    .unwrap();
    engine.attach_tree(
        "faq",
        DecisionTreeCorpus {
            nodes: vec![
                TreeNode {
                    id: "n1".into(),
                    name: "배송".into(),
                    description: "배송 안내".into(),
                    examples: vec![],
                    parent_id: None,
                    scope: None,
                },
                TreeNode {
                    id: "n2".into(),
                    name: "반품".into(),
                    description: "반품 안내".into(),
                    examples: vec![],
                    parent_id: None,
                    scope: None,
                },
            ],
            items: vec![TreeItem {
                id: "1".into(),
                category_id: "n1".into(),
                question: "배송 언제 와요?".into(),
                answer: "2~3일 소요됩니다.".into(),
                kind: "qa".into(),
                status: "active".into(),
                scope: None,
            }],
        },
    );
    let resp = engine
        .query(&QueryRequest::new("배송 언제 와요?", "2026-12-09"))
        .unwrap();
    assert!(resp.abstained);
    assert_eq!(resp.abstain_reason, Some(AbstainReason::OracleUnavailable));
    assert!(resp.hits.is_empty());
}

#[test]
fn cross_collection_conflict_enforces_canonical_over_policy_over_faq_over_mirror() {
    let dir = tempdir().unwrap();
    let c_pol = spec(
        "policies",
        Strategy::InlineCached,
        AuthorityTier::Policy,
        ScopePolicy::Unscoped,
    );
    let c_mir = spec(
        "mirrors",
        Strategy::IndexedGraph,
        AuthorityTier::Mirror,
        ScopePolicy::Unscoped,
    );
    let docs = vec![
        make_doc(
            "policy:refund-fee",
            "policies",
            "반품 배송비 기준",
            "최신 반품 배송비는 3,500원입니다.",
            None,
            AuthorityTier::Policy,
        ),
        make_doc(
            "policy:mirror-refund-fee",
            "mirrors",
            "반품 배송비 기준",
            "구형 미러 문서: 반품 배송비 2,500원",
            None,
            AuthorityTier::Mirror,
        ),
    ];
    let engine = KnowledgeEngine::from_loaded(
        LoadedFolder {
            root: dir.path().to_path_buf(),
            manifest: KnowledgeManifest {
                version: 1,
                guide_path: "GUIDE.md".into(),
                collections: vec![c_pol, c_mir],
            },
            guide: Some("# Guide".into()),
            documents: docs,
            load_issues: Vec::new(),
        },
        &dir.path().join("conflict.db"),
        "2026-12-09",
        None,
    )
    .unwrap();

    assert!(
        engine
            .lint_issues()
            .iter()
            .any(|i| i.code == LintCode::CrossCollectionConflict)
    );
    let resp = engine
        .query(&QueryRequest::new("반품 배송비 기준", "2026-12-09"))
        .unwrap();
    assert_eq!(resp.hits[0].doc_id, "policy:refund-fee");
    assert_eq!(resp.hits[0].superseded_by, None);
    let loser = resp
        .hits
        .iter()
        .find(|h| h.doc_id == "policy:mirror-refund-fee")
        .unwrap();
    assert_eq!(loser.superseded_by.as_deref(), Some("policy:refund-fee"));
    assert_eq!(resp.conflicts.len(), 1);
}

#[test]
fn synced_source_diff_and_optimistic_lock_reject_remote_drift() {
    let s = spec(
        "synced",
        Strategy::SyncedSource,
        AuthorityTier::Faq,
        ScopePolicy::Unscoped,
    );
    let r1 = RemoteRecord {
        remote_id: "doc-1".into(),
        doc_id: "synced:doc-1".into(),
        title: "FAQ 1".into(),
        body: "Original body".into(),
        category: "faq".into(),
        scope: None,
        etag: Some("etag-v1".into()),
        updated_at: "2026-12-01T00:00:00Z".into(),
    };
    let (baseline, _) = apply_sync(
        &s,
        "helpcenter",
        Some("c1".into()),
        std::slice::from_ref(&r1),
        "2026-12-01T00:00:00Z",
    )
    .unwrap();
    let expected_hash = baseline.entries["doc-1"].content_sha256.clone();

    // Matching hash + etag passes precondition.
    verify_write_precondition(&baseline, "doc-1", &expected_hash, Some("etag-v1")).unwrap();
    // Stale etag or changed content hash fails closed with SyncConflict.
    assert!(matches!(
        verify_write_precondition(&baseline, "doc-1", &expected_hash, Some("etag-v2")),
        Err(KnowledgeError::SyncConflict { .. })
    ));
    assert!(matches!(
        verify_write_precondition(&baseline, "doc-1", "different-hash", Some("etag-v1")),
        Err(KnowledgeError::SyncConflict { .. })
    ));

    let diff = compute_diff(
        &baseline,
        &[
            RemoteRecord {
                body: "Updated body".into(),
                etag: Some("etag-v2".into()),
                ..r1
            },
            RemoteRecord {
                remote_id: "doc-2".into(),
                doc_id: "synced:doc-2".into(),
                title: "FAQ 2".into(),
                body: "New doc".into(),
                category: "faq".into(),
                scope: None,
                etag: Some("etag-n1".into()),
                updated_at: "2026-12-09T00:00:00Z".into(),
            },
        ],
    );
    assert_eq!(diff.added, vec!["doc-2"]);
    assert_eq!(diff.updated, vec!["doc-1"]);
    assert!(diff.deleted.is_empty());
}

#[test]
fn folder_loader_reads_manifest_guide_markdown_and_jsonl_catalog() {
    let dir = tempdir().unwrap();
    fs::create_dir_all(dir.path().join("policies")).unwrap();
    fs::create_dir_all(dir.path().join("catalog")).unwrap();
    fs::write(
        dir.path().join("GUIDE.md"),
        "# Knowledge Guide\nUse policies before mirrors.\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("knowledge.yaml"),
        r#"version: 1
guide_path: GUIDE.md
collections:
  - id: policies
    path: policies
    strategy: auto
    authority: policy
    jsonl_catalogs:
      - catalog/items.jsonl
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("policies/shipping.md"),
        "---\nid: shipping\ntitle: 배송 안내\ncategory: shipping\naliases: [택배, 출고]\n---\n평일 오후 2시 이전 주문은 당일 출고됩니다.\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("catalog/items.jsonl"),
        "{\"id\":\"card-wallet\",\"sku\":\"CW-001\",\"name\":\"이니셜 카드지갑\",\"summary\":\"천연 소가죽 지갑\"}\n",
    )
    .unwrap();

    let engine = KnowledgeEngine::from_folder(
        dir.path(),
        &dir.path().join("knowledge.index.db"),
        "2026-12-09",
        None,
    )
    .unwrap();
    assert!(engine.guide().unwrap().contains("Knowledge Guide"));
    assert_eq!(
        engine.resolved_strategy("policies"),
        Some(ResolvedStrategy::InlineCached)
    );
    let resp = engine
        .query(&QueryRequest::new("당일 출고", "2026-12-09"))
        .unwrap();
    assert_eq!(resp.hits[0].doc_id, "policy:shipping");
}
