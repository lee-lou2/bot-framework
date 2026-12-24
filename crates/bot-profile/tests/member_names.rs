//! The optional `name` of a `profile.yaml` member: validation, bundle round trip, and unchanged bytes without it.
mod support;

use bot_core::id::{PrincipalId, ProfileId};
use bot_profile::{Limits, from_bundle};
use support::{Files, base, codes, edit, ok, snapshot};

const OWNER: &str = r#"  - {identity: "local:owner", roles: [owner]}"#;
/// Computed before members could have a name: a profile without one must keep these bytes.
const PLAIN_REVISION: &str = "59d840b6deb2e900c065cfe5378744cca0527b26a003678fa6f52e60260ad4f1";
const PLAIN_POLICY: &str = "cd7cb3fad8d02d8f82172bb4268f8ca3aea048ea71ad18f3c093082ef6d8f4f2";

/// The owner with the given `name` value, written into profile.yaml.
fn named(name: &str) -> Files {
    let line = format!(r#"  - {{identity: "local:owner", roles: [owner], name: {name}}}"#);
    edit(base(), "profile.yaml", OWNER, &line)
}

fn owner() -> PrincipalId {
    PrincipalId("local:owner".into())
}

#[test]
fn a_profile_without_member_names_keeps_its_revision_bytes() {
    let snap = snapshot(&base());
    assert_eq!(snap.revision.0, PLAIN_REVISION);
    assert_eq!(snap.policy_revision.0, PLAIN_POLICY);
    assert!(snap.member_names.is_empty());
}

#[test]
fn a_member_name_is_kept_through_the_bundle_and_changes_no_permission() {
    let set = ok(&named("\"Kim Lee\""));
    let profile = ProfileId("personal".into());
    let snap = set.profile(&profile).unwrap();
    assert_eq!(snap.member_names[&owner()], "Kim Lee");
    assert_eq!(snap.member_names.len(), 1, "only the members who have one");
    assert_ne!(snap.revision.0, PLAIN_REVISION, "the file changed");
    assert_eq!(snap.policy_revision.0, PLAIN_POLICY);

    let bundle = set.bundle(&profile).unwrap();
    let restored = from_bundle(bundle, &profile, &snap.revision, &Limits::default()).unwrap();
    assert_eq!(restored.member_names, snap.member_names);
}

#[test]
fn a_name_that_would_not_read_as_written_is_rejected() {
    for bad in [
        "\"\"",
        "\" Kim\"",
        "\"Kim  Lee\"",
        "\"Kim\\nLee\"",
        "\"Kim [admin]\"",
        "\"Kim\\u200B\"",
    ] {
        assert!(!codes(&named(bad)).is_empty(), "{bad}");
    }
    assert_eq!(codes(&named("\"Kim [admin]\"")), ["member-name"]);
    assert_eq!(codes(&named("7")), ["schema"]);
}
