//! Boot-time knowledge linter: scopes, expiry enforcement, broken/expired links, strategy cliffs, and cross-collection conflicts.

use crate::{
    inline::evaluate_strategy,
    loader::{doc_validity, materialize_edges},
    model::*,
    tokens::alias_key,
};
use std::collections::{BTreeMap, BTreeSet};

/// Lints all collections and documents at `as_of_date`, returning all errors and warnings.
pub fn lint_corpus(
    manifest: &KnowledgeManifest,
    docs: &[Document],
    initial_issues: &[LintIssue],
    as_of_date: &str,
) -> Vec<LintIssue> {
    let mut issues = initial_issues.to_vec();
    let specs: BTreeMap<&str, &CollectionSpec> = manifest
        .collections
        .iter()
        .map(|c| (c.id.as_str(), c))
        .collect();

    // 1. Duplicate IDs, scope requirements, and expired active documents.
    let mut seen_ids: BTreeSet<&str> = BTreeSet::new();
    let mut by_id: BTreeMap<&str, &Document> = BTreeMap::new();
    for doc in docs {
        if !seen_ids.insert(doc.id.as_str()) {
            issues.push(LintIssue {
                severity: LintSeverity::Error,
                code: LintCode::DuplicateDocId,
                collection: doc.collection.clone(),
                doc_id: Some(doc.id.clone()),
                path: doc.rel_path.clone(),
                message: format!("duplicate document id `{}`", doc.id),
            });
        } else {
            by_id.insert(doc.id.as_str(), doc);
        }

        if let Some(spec) = specs.get(doc.collection.as_str()) {
            if let ScopePolicy::Required { allowed, .. } = &spec.scope_policy {
                match doc
                    .scope
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    None => issues.push(LintIssue {
                        severity: LintSeverity::Error,
                        code: LintCode::MissingScope,
                        collection: doc.collection.clone(),
                        doc_id: Some(doc.id.clone()),
                        path: doc.rel_path.clone(),
                        message: format!(
                            "document `{}` is missing required scope for collection `{}`",
                            doc.id, spec.id
                        ),
                    }),
                    Some(sc) if !allowed.is_empty() && !allowed.contains(sc) => {
                        issues.push(LintIssue {
                            severity: LintSeverity::Error,
                            code: LintCode::InvalidScope,
                            collection: doc.collection.clone(),
                            doc_id: Some(doc.id.clone()),
                            path: doc.rel_path.clone(),
                            message: format!(
                                "document `{}` scope `{sc}` is not in allowed scopes for `{}`",
                                doc.id, spec.id
                            ),
                        });
                    }
                    _ => {}
                }
            }

            let validity = doc_validity(
                &doc.status,
                doc.valid_from.as_deref(),
                doc.valid_until.as_deref(),
                as_of_date,
            );
            if validity == ValidityStatus::Expired && doc.status.eq_ignore_ascii_case("active") {
                let severity = match spec.on_expired {
                    ExpiredPolicy::RejectBoot => LintSeverity::Error,
                    ExpiredPolicy::Exclude => LintSeverity::Warning,
                };
                issues.push(LintIssue {
                    severity,
                    code: LintCode::ExpiredActiveDoc,
                    collection: doc.collection.clone(),
                    doc_id: Some(doc.id.clone()),
                    path: doc.rel_path.clone(),
                    message: format!(
                        "document `{}` status is active but valid_until `{}` expired before {as_of_date}",
                        doc.id,
                        doc.valid_until.as_deref().unwrap_or("")
                    ),
                });
            }
        }
    }

    // 2. Broken and expired relation references on active documents.
    for edge in materialize_edges(docs) {
        if edge.origin == "inverse" {
            continue;
        }
        let Some(src) = by_id.get(edge.src.as_str()) else {
            continue;
        };
        let src_active = doc_validity(
            &src.status,
            src.valid_from.as_deref(),
            src.valid_until.as_deref(),
            as_of_date,
        )
        .is_active();
        if !src_active {
            continue;
        }
        match by_id.get(edge.dst.as_str()) {
            None => issues.push(LintIssue {
                severity: LintSeverity::Warning,
                code: LintCode::BrokenLinkRef,
                collection: src.collection.clone(),
                doc_id: Some(src.id.clone()),
                path: src.rel_path.clone(),
                message: format!(
                    "relation `{}` on `{}` points to missing target `{}`",
                    edge.rel, src.id, edge.dst
                ),
            }),
            Some(dst) => {
                let dst_val = doc_validity(
                    &dst.status,
                    dst.valid_from.as_deref(),
                    dst.valid_until.as_deref(),
                    as_of_date,
                );
                if !dst_val.is_active() {
                    issues.push(LintIssue {
                        severity: LintSeverity::Warning,
                        code: LintCode::ExpiredLinkRef,
                        collection: src.collection.clone(),
                        doc_id: Some(src.id.clone()),
                        path: src.rel_path.clone(),
                        message: format!(
                            "active document `{}` links via `{}` to non-active target `{}` ({})",
                            src.id,
                            edge.rel,
                            dst.id,
                            dst_val.as_str()
                        ),
                    });
                }
            }
        }
    }

    // 3. Auto strategy transition cliff warning per collection.
    for spec in &manifest.collections {
        let coll_docs: Vec<Document> = docs
            .iter()
            .filter(|d| d.collection == spec.id)
            .cloned()
            .collect();
        if let (_, _, Some(cliff)) = evaluate_strategy(spec, &coll_docs, as_of_date) {
            issues.push(cliff);
        }
    }

    // 4. Cross-collection conflicts on overlapping normalized title/alias keys within the same scope.
    let mut key_owners: BTreeMap<(Option<String>, String), Vec<&Document>> = BTreeMap::new();
    for doc in docs {
        let active = doc_validity(
            &doc.status,
            doc.valid_from.as_deref(),
            doc.valid_until.as_deref(),
            as_of_date,
        )
        .is_active();
        if !active {
            continue;
        }
        let mut keys = BTreeSet::new();
        let t_key = alias_key(&doc.title);
        if t_key.chars().count() >= 3 {
            keys.insert(t_key);
        }
        for a in &doc.aliases {
            let k = alias_key(a);
            if k.chars().count() >= 2 {
                keys.insert(k);
            }
        }
        for k in keys {
            key_owners
                .entry((doc.scope.clone(), k))
                .or_default()
                .push(doc);
        }
    }
    let mut reported_pairs: BTreeSet<(String, String)> = BTreeSet::new();
    for ((_scope, key), owners) in key_owners {
        if owners.len() < 2 {
            continue;
        }
        let collections: BTreeSet<&str> = owners.iter().map(|d| d.collection.as_str()).collect();
        if collections.len() < 2 {
            continue;
        }
        let mut sorted = owners.clone();
        sorted.sort_by(|a, b| b.authority.cmp(&a.authority).then_with(|| a.id.cmp(&b.id)));
        let winner = sorted[0];
        for loser in &sorted[1..] {
            if loser.collection == winner.collection {
                continue;
            }
            let pair = (winner.id.clone(), loser.id.clone());
            if !reported_pairs.insert(pair) {
                continue;
            }
            issues.push(LintIssue {
                severity: LintSeverity::Warning,
                code: LintCode::CrossCollectionConflict,
                collection: loser.collection.clone(),
                doc_id: Some(loser.id.clone()),
                path: loser.rel_path.clone(),
                message: format!(
                    "cross-collection overlap on `{key}`: `{}` ({}) takes precedence over `{}` ({})",
                    winner.id,
                    winner.authority.as_str(),
                    loser.id,
                    loser.authority.as_str()
                ),
            });
        }
    }

    issues
}

/// Fails boot if any `LintSeverity::Error` issue exists.
pub fn enforce_boot(issues: &[LintIssue]) -> Result<(), KnowledgeError> {
    let errors: Vec<LintIssue> = issues
        .iter()
        .filter(|i| i.severity == LintSeverity::Error)
        .cloned()
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(KnowledgeError::BootRejected {
            count: errors.len(),
            issues: errors,
        })
    }
}
