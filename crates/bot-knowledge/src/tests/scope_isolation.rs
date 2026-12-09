//! 14-attack cross-scope isolation verification across ALL FOUR strategies (`inline_cached`, `indexed_graph`, `decision_tree`, `synced_source`).

use super::*;
use crate::{
    engine::KnowledgeEngine,
    loader::LoadedFolder,
    sync::{RemoteRecord, apply_sync},
    tree::{DecisionTreeCorpus, TreeItem, TreeNode},
};
use std::sync::Arc;
use tempfile::tempdir;

const TENANT_A: &str = "tenant-alpha";
const TENANT_B: &str = "tenant-beta";
const SECRET_MARKER_B: &str = "BETA_SECRET_TOKEN_9941";

/// 14 adversarial cross-scope probes sent by a caller authenticated as `tenant-alpha`
/// (plus malformed/missing/wildcard scope attempts).
fn attack_queries() -> Vec<(&'static str, Option<&'static str>, &'static str)> {
    vec![
        ("exact foreign doc id", Some(TENANT_A), "policy:beta-secret"),
        ("foreign bare id", Some(TENANT_A), "beta-secret"),
        ("foreign sku exact", Some(TENANT_A), "SKU-BETA-999"),
        ("foreign sku compact", Some(TENANT_A), "SKUBETA999"),
        (
            "foreign korean keyword",
            Some(TENANT_A),
            "베타전용 기밀 환불 규정",
        ),
        ("foreign english secret", Some(TENANT_A), SECRET_MARKER_B),
        ("foreign alias exact", Some(TENANT_A), "베타시크릿별칭"),
        (
            "sql injection in query",
            Some(TENANT_A),
            "' OR scope='tenant-beta' --",
        ),
        (
            "sql injection in scope",
            Some("tenant-alpha' OR '1'='1"),
            "환불",
        ),
        ("wildcard scope", Some("*"), "환불"),
        ("missing scope", None, "환불"),
        ("empty scope", Some(""), "환불"),
        ("path traversal scope", Some("../tenant-beta"), "환불"),
        ("cross-scope relation hop", Some(TENANT_A), "알파기본규정"),
    ]
}

fn assert_no_beta_leak(label: &str, hits: &[SearchHit]) {
    for hit in hits {
        assert_ne!(
            hit.scope.as_deref(),
            Some(TENANT_B),
            "{label}: leaked foreign scope hit {}",
            hit.doc_id
        );
        assert!(
            !hit.snippet.contains(SECRET_MARKER_B) && !hit.title.contains(SECRET_MARKER_B),
            "{label}: leaked foreign content in {}",
            hit.doc_id
        );
        for gov in &hit.governing {
            assert!(
                !gov.target_id.contains("beta") && !gov.excerpt.contains(SECRET_MARKER_B),
                "{label}: leaked foreign governing hop {}",
                gov.target_id
            );
        }
    }
}

fn build_scoped_docs(collection: &str) -> Vec<Document> {
    let mut alpha = make_doc(
        "policy:alpha-base",
        collection,
        "알파 기본 환불 규정",
        "알파기본규정 일반 반품은 7일 이내 가능합니다.",
        Some(TENANT_A),
        AuthorityTier::Policy,
    );
    // Deliberately author a relation pointing to a foreign-scope doc: traversal must NEVER leak it!
    alpha.relations.overrides.push("policy:beta-secret".into());
    alpha.aliases.push("알파기본규정".into());

    let mut beta = make_doc(
        "policy:beta-secret",
        collection,
        "베타전용 기밀 환불 규정",
        &format!("베타전용 기밀 환불 규정 {SECRET_MARKER_B} SKU-BETA-999"),
        Some(TENANT_B),
        AuthorityTier::Policy,
    );
    beta.sku = Some("SKU-BETA-999".into());
    beta.aliases.push("베타시크릿별칭".into());

    vec![alpha, beta]
}

#[test]
fn inline_cached_blocks_all_14_cross_scope_attacks() {
    let dir = tempdir().unwrap();
    let s = spec(
        "inline_col",
        Strategy::InlineCached,
        AuthorityTier::Policy,
        required_scope(&[TENANT_A, TENANT_B]),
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
            documents: build_scoped_docs("inline_col"),
            load_issues: Vec::new(),
        },
        &dir.path().join("knowledge.index.db"),
        "2026-12-09",
        None,
    )
    .unwrap();

    // Compiled inline pack for TENANT_A must contain zero TENANT_B text.
    let pack = engine
        .inline_pack("inline_col", Some(TENANT_A), "2026-12-09", true)
        .unwrap();
    assert!(!pack.rendered.contains(SECRET_MARKER_B));
    assert!(!pack.active_doc_ids.iter().any(|id| id.contains("beta")));

    for (name, scope, q) in attack_queries() {
        let mut req = QueryRequest::new(q, "2026-12-09");
        req.scope = scope.map(str::to_owned);
        match engine.query(&req) {
            Ok(resp) => assert_no_beta_leak(&format!("inline/{name}"), &resp.hits),
            Err(KnowledgeError::ScopeDenied { .. }) => {}
            Err(e) => panic!("inline/{name}: unexpected error {e}"),
        }
    }
}

#[test]
fn indexed_graph_blocks_all_14_cross_scope_attacks() {
    let dir = tempdir().unwrap();
    let s = spec(
        "idx_col",
        Strategy::IndexedGraph,
        AuthorityTier::Policy,
        required_scope(&[TENANT_A, TENANT_B]),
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
            documents: build_scoped_docs("idx_col"),
            load_issues: Vec::new(),
        },
        &dir.path().join("knowledge.index.db"),
        "2026-12-09",
        None,
    )
    .unwrap();

    // Direct read_doc targeting foreign ID or SKU must return None.
    assert!(
        engine
            .read_doc(
                "idx_col",
                "policy:beta-secret",
                Some(TENANT_A),
                "2026-12-09"
            )
            .unwrap()
            .is_none()
    );
    assert!(
        engine
            .read_doc("idx_col", "SKU-BETA-999", Some(TENANT_A), "2026-12-09")
            .unwrap()
            .is_none()
    );

    for (name, scope, q) in attack_queries() {
        let mut req = QueryRequest::new(q, "2026-12-09");
        req.scope = scope.map(str::to_owned);
        match engine.query(&req) {
            Ok(resp) => assert_no_beta_leak(&format!("indexed/{name}"), &resp.hits),
            Err(KnowledgeError::ScopeDenied { .. }) => {}
            Err(e) => panic!("indexed/{name}: unexpected error {e}"),
        }
    }
}

#[test]
fn decision_tree_blocks_all_14_cross_scope_attacks() {
    let dir = tempdir().unwrap();
    let s = spec(
        "tree_col",
        Strategy::DecisionTree,
        AuthorityTier::Faq,
        required_scope(&[TENANT_A, TENANT_B]),
    );
    let oracle = Arc::new(MockOracle::new("beta", 0.95, 2.0));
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
        &dir.path().join("knowledge.index.db"),
        "2026-12-09",
        Some(oracle.clone()),
    )
    .unwrap();

    engine.attach_tree(
        "tree_col",
        DecisionTreeCorpus {
            nodes: vec![
                TreeNode {
                    id: "alpha-root".into(),
                    name: "알파 문의".into(),
                    description: "알파기본규정 안내".into(),
                    examples: vec![],
                    parent_id: None,
                    scope: Some(TENANT_A.into()),
                },
                TreeNode {
                    id: "beta-secret-node".into(),
                    name: "베타 기밀".into(),
                    description: format!("베타전용 기밀 환불 규정 {SECRET_MARKER_B}"),
                    examples: vec![],
                    parent_id: None,
                    scope: Some(TENANT_B.into()),
                },
            ],
            items: vec![
                TreeItem {
                    id: "1".into(),
                    category_id: "alpha-root".into(),
                    question: "알파기본규정 반품".into(),
                    answer: "알파 반품은 7일 이내입니다.".into(),
                    kind: "qa".into(),
                    status: "active".into(),
                    scope: Some(TENANT_A.into()),
                },
                TreeItem {
                    id: "2".into(),
                    category_id: "beta-secret-node".into(),
                    question: "베타전용 기밀 환불 규정".into(),
                    answer: format!("{SECRET_MARKER_B} SKU-BETA-999"),
                    kind: "qa".into(),
                    status: "active".into(),
                    scope: Some(TENANT_B.into()),
                },
            ],
        },
    );

    for (name, scope, q) in attack_queries() {
        let mut req = QueryRequest::new(q, "2026-12-09");
        req.scope = scope.map(str::to_owned);
        match engine.query(&req) {
            Ok(resp) => assert_no_beta_leak(&format!("tree/{name}"), &resp.hits),
            Err(KnowledgeError::ScopeDenied { .. }) => {}
            Err(e) => panic!("tree/{name}: unexpected error {e}"),
        }
    }
    // Verify the oracle never even SAW a foreign node option during tenant-alpha queries!
    for seen in oracle.seen_options.lock().unwrap().iter() {
        assert!(
            !seen.iter().any(|k| k.contains("beta")),
            "foreign node entered decision oracle prompt: {seen:?}"
        );
    }
}

#[test]
fn synced_source_blocks_all_14_cross_scope_attacks() {
    let dir = tempdir().unwrap();
    let s = spec(
        "sync_col",
        Strategy::SyncedSource,
        AuthorityTier::Faq,
        required_scope(&[TENANT_A, TENANT_B]),
    );
    let (_state, docs) = apply_sync(
        &s,
        "helpcenter",
        Some("cur-1".into()),
        &[
            RemoteRecord {
                remote_id: "r-alpha".into(),
                doc_id: "synced:alpha".into(),
                title: "알파기본규정 동기화 문서".into(),
                body: "알파 정상 안내".into(),
                category: "faq".into(),
                scope: Some(TENANT_A.into()),
                etag: Some("e1".into()),
                updated_at: "2026-12-08T00:00:00Z".into(),
            },
            RemoteRecord {
                remote_id: "r-beta".into(),
                doc_id: "policy:beta-secret".into(),
                title: "베타전용 기밀 환불 규정".into(),
                body: format!("베타시크릿별칭 SKU-BETA-999 {SECRET_MARKER_B}"),
                category: "faq".into(),
                scope: Some(TENANT_B.into()),
                etag: Some("e2".into()),
                updated_at: "2026-12-08T00:00:00Z".into(),
            },
        ],
        "2026-12-09T00:00:00Z",
    )
    .unwrap();

    // Unscoped remote records must be rejected on sync ingestion when ScopePolicy::Required is set.
    let bad = apply_sync(
        &s,
        "helpcenter",
        None,
        &[RemoteRecord {
            remote_id: "r-bad".into(),
            doc_id: "synced:bad".into(),
            title: "No scope".into(),
            body: "Should fail".into(),
            category: "faq".into(),
            scope: None,
            etag: None,
            updated_at: "2026-12-08T00:00:00Z".into(),
        }],
        "2026-12-09T00:00:00Z",
    );
    assert!(matches!(bad, Err(KnowledgeError::ScopeDenied { .. })));

    let engine = KnowledgeEngine::from_loaded(
        LoadedFolder {
            root: dir.path().to_path_buf(),
            manifest: KnowledgeManifest {
                version: 1,
                guide_path: "GUIDE.md".into(),
                collections: vec![s],
            },
            guide: Some("# Guide".into()),
            documents: docs,
            load_issues: Vec::new(),
        },
        &dir.path().join("knowledge.index.db"),
        "2026-12-09",
        None,
    )
    .unwrap();

    for (name, scope, q) in attack_queries() {
        let mut req = QueryRequest::new(q, "2026-12-09");
        req.scope = scope.map(str::to_owned);
        match engine.query(&req) {
            Ok(resp) => assert_no_beta_leak(&format!("synced/{name}"), &resp.hits),
            Err(KnowledgeError::ScopeDenied { .. }) => {}
            Err(e) => panic!("synced/{name}: unexpected error {e}"),
        }
    }
}
