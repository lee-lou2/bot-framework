//! Tests for `ReloadableKnowledge`: unchanged fast-path, atomic reload, date rollover, and fail-closed error retention.

use crate::{QueryRequest, ReloadOutcome, ReloadableKnowledge};
use std::{fs, path::Path};
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn setup_folder(root: &Path, shipping_fee: &str) {
    write_file(
        &root.join("knowledge.yaml"),
        "version: 1\ncollections:\n  - id: policies\n    path: policies\n    strategy: indexed_graph\n    authority: policy\n",
    );
    write_file(
        &root.join("GUIDE.md"),
        "Search policies before answering shipping questions.\n",
    );
    write_file(
        &root.join("policies/shipping.md"),
        &format!(
            "---\nid: policy-shipping\ntitle: Shipping Policy\nstatus: active\nvalid_from: \"2026-01-01\"\nvalid_until: \"2026-12-31\"\n---\nStandard shipping fee is {shipping_fee}.\n"
        ),
    );
}

#[test]
fn reload_skips_unchanged_reloads_on_edit_and_keeps_last_good_on_broken_disk() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("kb");
    let idx = tmp.path().join("idx");
    setup_folder(&root, "$10");

    let live = ReloadableKnowledge::open(&root, &idx, "2026-06-01", None).unwrap();
    assert_eq!(live.generation(), 0);
    let q = QueryRequest::new("shipping fee", "2026-06-01").with_limit(5);
    let res0 = live.snapshot().query(&q).unwrap();
    assert!(res0.hits[0].snippet.contains("$10"));

    // Unchanged fast-path does not bump generation.
    assert_eq!(
        live.reload_if_changed("2026-06-01").unwrap(),
        ReloadOutcome::Unchanged
    );
    assert_eq!(live.generation(), 0);

    // Editing a policy doc triggers atomic reload and serves updated content.
    setup_folder(&root, "$15");
    let reloaded = live.reload_if_changed("2026-06-01").unwrap();
    assert!(matches!(
        reloaded,
        ReloadOutcome::Reloaded { generation: 1, .. }
    ));
    assert_eq!(live.generation(), 1);
    let res1 = live.snapshot().query(&q).unwrap();
    assert!(res1.hits[0].snippet.contains("$15"));

    // Existing snapshot handle remains readable while broken disk update fails closed.
    let prior_snap = live.snapshot();
    write_file(&root.join("knowledge.yaml"), "version: [broken_yaml\n");
    assert!(live.reload_if_changed("2026-06-01").is_err());
    assert_eq!(live.generation(), 1);
    assert!(
        live.snapshot().query(&q).unwrap().hits[0]
            .snippet
            .contains("$15")
    );
    assert!(
        prior_snap.query(&q).unwrap().hits[0]
            .snippet
            .contains("$15")
    );
}

#[test]
fn reload_recompiles_when_as_of_date_advances_past_valid_until() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("kb");
    let idx = tmp.path().join("idx");
    setup_folder(&root, "$10");

    let live = ReloadableKnowledge::open(&root, &idx, "2026-06-01", None).unwrap();
    let doc_before = live
        .snapshot()
        .read_doc("policies", "policy-shipping", None, "2026-06-01")
        .unwrap()
        .unwrap();
    assert!(doc_before.validity.is_active());

    let out = live.reload_if_changed("2027-01-15").unwrap();
    assert!(matches!(out, ReloadOutcome::Reloaded { generation: 1, .. }));
    let doc_after = live
        .snapshot()
        .read_doc("policies", "policy-shipping", None, "2027-01-15")
        .unwrap()
        .unwrap();
    assert!(!doc_after.validity.is_active());
}

#[test]
fn prior_snapshot_survives_reload_concurrent_reloads_do_not_corrupt_and_txt_guide_reloads() {
    use std::sync::Arc;
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("kb");
    let idx = tmp.path().join("idx");
    write_file(
        &root.join("knowledge.yaml"),
        "version: 1\nguide_path: GUIDE.txt\ncollections:\n  - id: policies\n    path: policies\n    strategy: indexed_graph\n    authority: policy\n",
    );
    write_file(&root.join("GUIDE.txt"), "Guide version 1.\n");
    write_file(
        &root.join("policies/shipping.md"),
        "---\nid: policy-shipping\ntitle: Shipping\nstatus: active\nvalid_from: \"2026-01-01\"\nvalid_until: \"2026-12-31\"\n---\nStandard shipping fee is $10.\n",
    );

    let live = Arc::new(ReloadableKnowledge::open(&root, &idx, "2026-06-01", None).unwrap());
    let old_snap = live.snapshot();
    assert_eq!(old_snap.guide(), Some("Guide version 1.\n"));

    // Editing a `.txt` guide_path must trigger reload_if_changed.
    write_file(&root.join("GUIDE.txt"), "Guide version 2.\n");
    let reloaded = live.reload_if_changed("2026-06-01").unwrap();
    assert!(matches!(
        reloaded,
        ReloadOutcome::Reloaded { generation: 1, .. }
    ));
    assert_eq!(live.snapshot().guide(), Some("Guide version 2.\n"));

    // Prior snapshot handle MUST still query its SQLite sidecar cleanly after reload.
    let q = QueryRequest::new("shipping fee", "2026-06-01").with_limit(5);
    assert!(old_snap.query(&q).unwrap().hits[0].snippet.contains("$10"));

    // 8 concurrent force_reload threads + concurrent readers must never trigger SQLITE_CANTOPEN.
    let mut handles = Vec::new();
    for _ in 0..8 {
        let live_c = live.clone();
        let q_c = q.clone();
        handles.push(std::thread::spawn(move || {
            for _ in 0..3 {
                live_c.force_reload("2026-06-01").unwrap();
                let snap = live_c.snapshot();
                assert!(!snap.query(&q_c).unwrap().hits.is_empty());
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert!(!live.snapshot().query(&q).unwrap().hits.is_empty());
    assert!(!old_snap.query(&q).unwrap().hits.is_empty());
}
