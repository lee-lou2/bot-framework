//! Relation target normalization, inverse edge materialization, and governing precedence ordering.

use crate::{model::Document, tokens::alias_key};
use regex::Regex;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

fn backtick_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"`([a-z0-9][a-z0-9_.:-]{2,80})`").expect("backtick id regex"))
}

/// Authored or materialized inverse edge `(src, rel, dst, origin)`.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct MaterializedEdge {
    pub src: String,
    pub rel: String,
    pub dst: String,
    pub origin: &'static str,
}

/// Resolves authored relation targets against known IDs/bare IDs/paths and materializes inverses.
pub fn materialize_edges(docs: &[Document]) -> Vec<MaterializedEdge> {
    let mut id_lookup: BTreeMap<String, String> = BTreeMap::new();
    for doc in docs {
        id_lookup.insert(doc.id.clone(), doc.id.clone());
        id_lookup.insert(alias_key(&doc.id), doc.id.clone());
        if let Some((_, bare)) = doc.id.split_once(':') {
            id_lookup
                .entry(bare.to_owned())
                .or_insert_with(|| doc.id.clone());
            id_lookup
                .entry(alias_key(bare))
                .or_insert_with(|| doc.id.clone());
        }
        id_lookup.insert(doc.rel_path.clone(), doc.id.clone());
    }

    let resolve = |raw: &str, default_prefix: Option<&str>| -> String {
        let trimmed = raw.trim();
        if let Some(found) = id_lookup.get(trimmed) {
            return found.clone();
        }
        if let Some(prefix) = default_prefix {
            let prefixed = format!("{prefix}:{trimmed}");
            if let Some(found) = id_lookup.get(&prefixed) {
                return found.clone();
            }
        }
        if let Some(found) = id_lookup.get(&alias_key(trimmed)) {
            return found.clone();
        }
        trimmed.to_owned()
    };

    let mut set = BTreeSet::new();
    for doc in docs {
        let pairs: [(&str, &[String], Option<&str>, &'static str); 7] = [
            (
                "overrides",
                &doc.relations.overrides,
                Some("policy"),
                "frontmatter",
            ),
            (
                "modifies",
                &doc.relations.modifies,
                Some("policy"),
                "frontmatter",
            ),
            (
                "modified_by",
                &doc.relations.modified_by,
                Some("policy"),
                "frontmatter",
            ),
            (
                "exceptions",
                &doc.relations.exceptions,
                Some("policy"),
                "frontmatter",
            ),
            ("applies_to", &doc.relations.applies_to, None, "frontmatter"),
            ("related", &doc.relations.related, None, "frontmatter"),
            (
                "policy_ref",
                &doc.relations.policy_ref,
                Some("policy"),
                "policy_ref",
            ),
        ];
        for (rel, targets, prefix, origin) in pairs {
            for raw_dst in targets {
                let dst = resolve(raw_dst, prefix);
                if dst.is_empty() || dst == doc.id {
                    continue;
                }
                set.insert(MaterializedEdge {
                    src: doc.id.clone(),
                    rel: rel.to_owned(),
                    dst: dst.clone(),
                    origin,
                });
                if let Some(inv) = inverse_rel(rel) {
                    set.insert(MaterializedEdge {
                        src: dst,
                        rel: inv.to_owned(),
                        dst: doc.id.clone(),
                        origin: "inverse",
                    });
                }
            }
        }
        // Extract verified inline backtick mentions matching known document IDs/bare IDs (never creates broken links).
        for cap in backtick_id_re().captures_iter(&doc.body) {
            if let Some(m) = cap.get(1) {
                let raw = m.as_str();
                let target = id_lookup
                    .get(raw)
                    .or_else(|| id_lookup.get(&format!("policy:{raw}")))
                    .or_else(|| id_lookup.get(&alias_key(raw)));
                if let Some(dst) = target
                    && dst != &doc.id
                {
                    set.insert(MaterializedEdge {
                        src: doc.id.clone(),
                        rel: "related".to_owned(),
                        dst: dst.clone(),
                        origin: "body_ref",
                    });
                }
            }
        }
    }
    set.into_iter().collect()
}

pub fn inverse_rel(rel: &str) -> Option<&'static str> {
    match rel {
        "overrides" => Some("overridden_by"),
        "overridden_by" => Some("overrides"),
        "modifies" => Some("modified_by"),
        "modified_by" => Some("modifies"),
        "exceptions" => Some("exception_of"),
        "exception_of" => Some("exceptions"),
        "applies_to" => Some("applied_by"),
        "applied_by" => Some("applies_to"),
        "related" => Some("related"),
        _ => None,
    }
}

/// Governing and cross-reference relation rank (lower = higher precedence when attaching context).
pub fn governing_rank(rel: &str) -> Option<u8> {
    match rel {
        "overridden_by" => Some(0),
        "exceptions" => Some(1),
        "modified_by" => Some(2),
        "applied_by" => Some(3),
        "policy_ref" => Some(4),
        "overrides" => Some(5),
        "modifies" => Some(6),
        "exception_of" => Some(7),
        "applies_to" => Some(8),
        "related" => Some(9),
        _ => None,
    }
}
