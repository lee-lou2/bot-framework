//! Parsing and checks of the `features` map in `profile.yaml` (ids, titles, and which scopes each feature covers).
use crate::issue::Issues;
use bot_core::{
    access::{Feature, MAX_TITLE_CHARS},
    profile::Scopes,
    scope::RUN_SCOPE,
};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

fn strings(value: Option<&Value>) -> Scopes {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// Every scope must be under the profile ceiling and belong to one level of one feature; `run` and `access.*` stay out.
pub(crate) fn parse(
    value: Option<&Value>,
    policy_scopes: &Scopes,
    issues: &mut Issues,
) -> BTreeMap<String, Feature> {
    let empty = Map::new();
    let map = value.and_then(Value::as_object).unwrap_or(&empty);
    let mut used: BTreeSet<String> = BTreeSet::new();
    let mut titles: BTreeSet<String> = BTreeSet::new();
    let mut out = BTreeMap::new();
    for (id, entry) in map {
        let at = format!("/features/{id}");
        let title = entry
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .trim();
        if title.is_empty()
            || title.chars().count() > MAX_TITLE_CHARS
            || title.chars().any(|c| c.is_control() || "=,:".contains(c))
        {
            issues.error_at(
                "feature-title",
                "profile.yaml",
                format!("{at}/title"),
                format!(
                    "feature `{id}` needs a title of 1-{MAX_TITLE_CHARS} characters without `=`, `,`, `:` or control characters"
                ),
            );
        }
        if !titles.insert(title.to_lowercase()) {
            issues.error_at(
                "feature-title",
                "profile.yaml",
                format!("{at}/title"),
                format!("another feature already has the title `{title}`"),
            );
        }
        let read = strings(entry.get("read"));
        let write = strings(entry.get("write"));
        if read.is_empty() && write.is_empty() {
            issues.error_at(
                "feature-empty",
                "profile.yaml",
                at.clone(),
                format!("feature `{id}` needs at least one scope under `read` or `write`"),
            );
        }
        for (level, scopes) in [("read", &read), ("write", &write)] {
            for scope in scopes {
                let at = format!("{at}/{level}");
                if scope == RUN_SCOPE || scope.starts_with("access.") {
                    issues.error_at(
                        "feature-scope-reserved",
                        "profile.yaml",
                        at.clone(),
                        format!("`{scope}` cannot be part of a feature (`run` and `access.*` are reserved)"),
                    );
                } else if !policy_scopes.contains(scope) {
                    issues.error_at(
                        "feature-scope-unknown",
                        "profile.yaml",
                        at.clone(),
                        format!("feature `{id}` names `{scope}`, which is not in `policy.scopes`"),
                    );
                }
                if !used.insert(scope.clone()) {
                    issues.error_at(
                        "feature-scope-duplicate",
                        "profile.yaml",
                        at,
                        format!("scope `{scope}` appears twice in `features`; list it once"),
                    );
                }
            }
        }
        out.insert(
            id.clone(),
            Feature {
                title: title.to_owned(),
                read,
                write,
            },
        );
    }
    out
}
