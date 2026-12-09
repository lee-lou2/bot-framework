//! `srt` admission accepts registered `(server, revision)` pairs and refuses unknown servers or revision mismatches.

use super::*;

#[tokio::test]
async fn admit_accepts_registered_server_and_refuses_unknown_or_mismatched_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = open(dir.path()).await;
    assert!(sandbox.admit("demo-agenda", "img1").is_ok());
    // Unknown servers and mismatched revisions remain refused.
    assert!(matches!(sandbox.admit("other", "img1"), Err(Error::Denied)));
    assert!(matches!(
        sandbox.admit("demo-agenda", "img2"),
        Err(Error::Denied)
    ));
    let process = sandbox.spawn(spec("r1.1.c2", false)).await.unwrap();
    process.handle.terminate().await.unwrap();
}
