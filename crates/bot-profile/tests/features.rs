//! `features` in profile.yaml: parsing, validation, bundle round trip, and unchanged bytes for profiles without it.
mod support;

use bot_core::id::ProfileId;
use bot_profile::{Limits, from_bundle};
use support::{Files, base, codes, edit, ok, snapshot};

/// Computed before `features` existed: a profile without it must keep these bytes.
const BASE_REVISION: &str = "59d840b6deb2e900c065cfe5378744cca0527b26a003678fa6f52e60260ad4f1";
const BASE_POLICY: &str = "cd7cb3fad8d02d8f82172bb4268f8ca3aea048ea71ad18f3c093082ef6d8f4f2";

fn features(block: &str) -> Files {
    edit(
        base(),
        "profile.yaml",
        "secrets: [calendar-reader]",
        &format!("features:\n{block}secrets: [calendar-reader]"),
    )
}

const AGENDA: &str =
    "  agenda:\n    title: Calendar\n    read: [calendar.read]\n    write: [calendar.delete]\n";

#[test]
fn a_profile_without_features_keeps_its_revision_bytes() {
    let snap = snapshot(&base());
    assert_eq!(snap.revision.0, BASE_REVISION);
    assert_eq!(snap.policy_revision.0, BASE_POLICY);
    assert!(snap.features.is_empty());
    let empty = edit(
        base(),
        "profile.yaml",
        "secrets: [calendar-reader]",
        "features: {}\nsecrets: [calendar-reader]",
    );
    assert_eq!(
        snapshot(&empty).policy_revision.0,
        BASE_POLICY,
        "an empty map is the same policy"
    );
}

#[test]
fn features_parse_round_trip_and_bind_into_the_policy_revision() {
    let files = features(AGENDA);
    let set = ok(&files);
    let id = ProfileId("personal".into());
    let snap = set.profile(&id).unwrap();
    let agenda = &snap.features["agenda"];
    assert_eq!(agenda.title, "Calendar");
    assert!(agenda.read.contains("calendar.read") && agenda.write.contains("calendar.delete"));
    assert!(snap.levels.is_empty());
    assert_ne!(snap.policy_revision.0, BASE_POLICY);
    let bundle = set.bundle(&id).unwrap();
    let restored = from_bundle(bundle, &id, &snap.revision, &Limits::default()).unwrap();
    assert_eq!(restored.features, snap.features);

    let untitled = snapshot(&features("  agenda:\n    read: [calendar.read]\n"));
    assert_eq!(untitled.features["agenda"].title, "agenda");
    let other_title = snapshot(&features(&AGENDA.replace("Calendar", "Agenda")));
    assert_ne!(other_title.policy_revision, snap.policy_revision);
}

#[test]
fn bad_features_are_rejected_with_their_own_codes() {
    let cases: &[(&str, &str)] = &[
        ("  agenda: {}\n", "feature-empty"),
        ("  agenda: {read: [], write: []}\n", "feature-empty"),
        (
            "  agenda: {read: [calendar.create]}\n",
            "feature-scope-unknown",
        ),
        ("  agenda: {read: [run]}\n", "feature-scope-reserved"),
        (
            "  agenda: {write: [access.grant]}\n",
            "feature-scope-reserved",
        ),
        (
            "  agenda: {read: [calendar.read], write: [calendar.read]}\n",
            "feature-scope-duplicate",
        ),
        (
            "  agenda: {read: [calendar.read]}\n  other: {read: [calendar.read]}\n",
            "feature-scope-duplicate",
        ),
        (
            "  agenda: {title: A, read: [calendar.read]}\n  other: {title: a, write: [calendar.delete]}\n",
            "feature-title",
        ),
        (
            "  agenda: {title: \"a=b\", read: [calendar.read]}\n",
            "feature-title",
        ),
        (
            "  agenda: {title: \" \", read: [calendar.read]}\n",
            "feature-title",
        ),
        ("  Agenda: {read: [calendar.read]}\n", "schema"),
        ("  agenda: {read: [calendar.read], extra: 1}\n", "schema"),
        ("  agenda: {title: \"\", read: [calendar.read]}\n", "schema"),
    ];
    for (block, code) in cases {
        let found = codes(&features(block));
        assert!(found.contains(code), "{block:?} -> {found:?}");
    }
    let long = format!(
        "  agenda: {{title: \"{}\", read: [calendar.read]}}\n",
        "a".repeat(41)
    );
    assert!(codes(&features(&long)).contains(&"schema"));
}

#[test]
fn a_feature_scope_must_be_under_the_profile_ceiling() {
    let files = edit(
        features(AGENDA),
        "profile.yaml",
        "scopes: [run, calendar.read, calendar.delete]",
        "scopes: [run, calendar.read]",
    );
    assert!(codes(&files).contains(&"feature-scope-unknown"));
}
