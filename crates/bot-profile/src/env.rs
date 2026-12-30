//! Parsing and validation for `env.yaml` non-secret maps and `memory/*.md` seed documents.
use crate::{
    frontmatter::{self, Kind},
    issue::{Issue, Issues},
    limits::Limits,
    names,
    parse::{text_of, yaml_of},
    scan::Tree,
    schemas::bundled,
};
use bot_core::{
    id::PrincipalId,
    profile::{Document, MemorySeed},
    state::Visibility,
};
use serde_json::Value;
use std::collections::BTreeMap;

const SECRETISH: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "PRIVATE_KEY",
    "API_KEY",
];

pub(crate) fn parse_env(
    tree: &Tree,
    path: &str,
    limits: &Limits,
    issues: &mut Issues,
) -> BTreeMap<String, String> {
    let Some(value) = yaml_of(tree, path, &bundled().env, limits, issues) else {
        return BTreeMap::new();
    };
    let Some(map) = value.as_object() else {
        return BTreeMap::new();
    };
    if map.len() > limits.max_env_vars {
        issues.error(
            "too-many",
            path,
            format!(
                "Too many environment variables (max {})",
                limits.max_env_vars
            ),
        );
        return BTreeMap::new();
    }
    let mut out = BTreeMap::new();
    for (key, v) in map {
        let upper = key.to_ascii_uppercase();
        let reserved = key.starts_with("BOT_")
            || upper.starts_with("LD_")
            || upper.starts_with("DYLD_")
            || upper == "PATH";
        if key.len() > 128 || reserved {
            issues.error_at(
                "reserved-env",
                path,
                format!("/{key}"),
                "Reserved or invalid env name (`BOT_`, `LD_`, `DYLD_` prefixes, `PATH`, or > 128 chars)",
            );
            continue;
        }
        let value = v.as_str().unwrap_or_default();
        if value.len() > limits.max_env_value {
            issues.error_at(
                "too-large",
                path,
                format!("/{key}"),
                format!("Value is too long (max {} bytes)", limits.max_env_value),
            );
            continue;
        }
        if SECRETISH.iter().any(|w| upper.contains(w)) {
            issues.warning(
                "env-looks-secret",
                path,
                format!("`{key}` looks like a secret; use tools.yaml secrets instead of env.yaml"),
            );
        }
        out.insert(key.clone(), value.to_owned());
    }
    out
}

pub(crate) fn seeds(
    tree: &Tree,
    paths: &[String],
    agent_dir: &str,
    limits: &Limits,
    issues: &mut Issues,
) -> Vec<MemorySeed> {
    if paths.len() > limits.max_memory_seeds {
        issues.error(
            "too-many",
            &format!("{agent_dir}/memory"),
            format!("Too many memory seeds (max {})", limits.max_memory_seeds),
        );
        return Vec::new();
    }
    let mut out = Vec::new();
    for path in paths {
        let Some(md) = text_of(tree, path, issues) else {
            continue;
        };
        let mut found: Vec<Issue> = Vec::new();
        let parsed = frontmatter::parse(path, md, &Kind::Memory, limits, &mut found);
        issues.extend(found);
        let Some(parsed) = parsed else { continue };
        let meta = parsed.meta.unwrap_or(Value::Null);
        let owner = meta
            .get("owner")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if names::identity_kind(owner).is_none() {
            issues.error_at(
                "bad-identity",
                path,
                "front matter /owner",
                format!("owner must have `<kind>:<name>` format: {owner}"),
            );
            continue;
        }
        if parsed.body.trim().is_empty() {
            issues.error("empty-file", path, "Memory seed has no content");
            continue;
        }
        let visibility = match meta.get("visibility").and_then(Value::as_str) {
            Some("profile") => Visibility::Profile,
            _ => Visibility::Private,
        };
        out.push(MemorySeed {
            document: Document {
                relative_path: path.clone(),
                text: parsed.body.trim().to_owned(),
            },
            owner: PrincipalId(owner.to_owned()),
            visibility,
        });
    }
    out
}
