//! `request.stop` needs only `run`, opens no approval, takes no arguments, and completes through the ledger.

use super::*;
use bot_core::builtin::STOP_TOOL;

#[test]
fn stopping_ones_own_requests_needs_only_run_and_no_approval() {
    let w = World::new();
    w.ledger.add_run(run_context(
        "personal",
        "r1",
        1,
        "local:owner",
        "main",
        &["run"],
    ));
    assert_eq!(
        done(w.call("c1", STOP_TOOL, "{}")),
        r#"{"requests":[],"stopped":0}"#
    );
    assert!(matches!(
        w.call("c2", STOP_TOOL, r#"{"all":true}"#),
        Err(Error::Invalid)
    ));
}
