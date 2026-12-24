//! Removing a skill or server must not leave `features` naming a scope that is gone, nor turn database access off.
use super::yaml_edit::profile_prune;
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn profile() -> Value {
    json!({
        "roles": {"owner": ["run", "weather.read", "browser.read"]},
        "policy": {"scopes": ["run", "weather.read", "browser.read"]},
        "features": {
            "weather": {"title": "Weather", "read": ["weather.read"]},
            "browser": {"title": "Browser", "read": ["browser.read"], "write": ["weather.write"]},
        },
    })
}

fn drop(scopes: &[&str]) -> BTreeSet<String> {
    scopes.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn a_pruned_scope_leaves_the_feature_and_an_empty_feature_goes() {
    let mut doc = profile();
    assert!(profile_prune(
        &mut doc,
        &drop(&["weather.read", "weather.write"]),
        &BTreeSet::new()
    ));
    assert_eq!(
        doc["features"],
        json!({"browser": {"title": "Browser", "read": ["browser.read"], "write": []}})
    );
    assert_eq!(doc["roles"]["owner"], json!(["run", "browser.read"]));
}

#[test]
fn the_last_feature_is_never_pruned_away() {
    let mut doc = profile();
    let gone = drop(&["weather.read", "weather.write", "browser.read"]);
    assert!(!profile_prune(&mut doc, &gone, &BTreeSet::new()));
}

#[test]
fn a_profile_without_features_prunes_as_before() {
    let mut doc = profile();
    doc.as_object_mut().expect("map").remove("features");
    assert!(profile_prune(
        &mut doc,
        &drop(&["weather.read"]),
        &BTreeSet::new()
    ));
    assert_eq!(doc.get("features"), None);
}
