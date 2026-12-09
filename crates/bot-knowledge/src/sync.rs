//! Strategy 4 (`synced_source`): SHA-256 baseline sync diffing, optimistic lock write checks, and scope enforcement.

use crate::{
    loader::{scope_allows, validate_query_scope},
    model::*,
    tokens::sha256_hex,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Persisted baseline state for an external synced knowledge source.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SyncState {
    pub source_system: String,
    pub cursor: Option<String>,
    pub entries: BTreeMap<String, SyncEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SyncEntry {
    pub remote_id: String,
    pub doc_id: String,
    pub scope: Option<String>,
    pub content_sha256: String,
    pub etag: Option<String>,
    pub synced_at: String,
}

/// Incoming remote record from an external knowledge connector.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteRecord {
    pub remote_id: String,
    pub doc_id: String,
    pub title: String,
    pub body: String,
    pub category: String,
    pub scope: Option<String>,
    pub etag: Option<String>,
    pub updated_at: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SyncDiff {
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub unchanged: Vec<String>,
    pub deleted: Vec<String>,
}

/// Computes a deterministic SHA-256 diff between `baseline` and incoming `remote` records.
pub fn compute_diff(baseline: &SyncState, remote: &[RemoteRecord]) -> SyncDiff {
    let mut diff = SyncDiff::default();
    let mut seen = BTreeMap::new();
    for rec in remote {
        let hash = sha256_hex(format!("{}\n{}", rec.title, rec.body).as_bytes());
        seen.insert(rec.remote_id.as_str(), hash.clone());
        match baseline.entries.get(&rec.remote_id) {
            None => diff.added.push(rec.remote_id.clone()),
            Some(prev) if prev.content_sha256 != hash || prev.etag != rec.etag => {
                diff.updated.push(rec.remote_id.clone());
            }
            Some(_) => diff.unchanged.push(rec.remote_id.clone()),
        }
    }
    for old_id in baseline.entries.keys() {
        if !seen.contains_key(old_id.as_str()) {
            diff.deleted.push(old_id.clone());
        }
    }
    diff.added.sort();
    diff.updated.sort();
    diff.unchanged.sort();
    diff.deleted.sort();
    diff
}

/// Applies `remote` records into an updated `SyncState` and returns compiled `Document`s enforcing `scope_policy`.
pub fn apply_sync(
    spec: &CollectionSpec,
    source_system: &str,
    cursor: Option<String>,
    remote: &[RemoteRecord],
    synced_at: &str,
) -> Result<(SyncState, Vec<Document>), KnowledgeError> {
    let mut state = SyncState {
        source_system: source_system.to_owned(),
        cursor,
        entries: BTreeMap::new(),
    };
    let mut docs = Vec::with_capacity(remote.len());
    for rec in remote {
        if let ScopePolicy::Required { allowed, .. } = &spec.scope_policy {
            let Some(sc) = rec
                .scope
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err(KnowledgeError::ScopeDenied {
                    collection: spec.id.clone(),
                    reason: format!("remote_record_missing_scope:{}", rec.remote_id),
                });
            };
            if !allowed.is_empty() && !allowed.contains(sc) {
                return Err(KnowledgeError::ScopeDenied {
                    collection: spec.id.clone(),
                    reason: format!("remote_record_scope_not_allowed:{sc}"),
                });
            }
        }
        let hash = sha256_hex(format!("{}\n{}", rec.title, rec.body).as_bytes());
        state.entries.insert(
            rec.remote_id.clone(),
            SyncEntry {
                remote_id: rec.remote_id.clone(),
                doc_id: rec.doc_id.clone(),
                scope: rec.scope.clone(),
                content_sha256: hash.clone(),
                etag: rec.etag.clone(),
                synced_at: synced_at.to_owned(),
            },
        );
        docs.push(Document {
            id: rec.doc_id.clone(),
            collection: spec.id.clone(),
            kind: spec
                .kind_default
                .clone()
                .unwrap_or_else(|| "synced".to_owned()),
            category: rec.category.clone(),
            title: rec.title.clone(),
            summary: String::new(),
            body: rec.body.clone(),
            rel_path: format!("synced/{}/{}.md", source_system, rec.remote_id),
            sha256: hash.clone(),
            status: "active".to_owned(),
            valid_from: None,
            valid_until: None,
            scope: rec.scope.clone(),
            authority: spec.authority,
            is_mirror: spec.authority == AuthorityTier::Mirror,
            aliases: vec![rec.remote_id.clone()],
            sku: None,
            relations: DocRelations::default(),
            extra: serde_json::json!({
                "source_system": source_system,
                "remote_id": rec.remote_id,
                "updated_at": rec.updated_at,
            }),
            revisions: Vec::new(),
            sync: Some(SyncMetadata {
                source_system: source_system.to_owned(),
                remote_id: rec.remote_id.clone(),
                remote_hash: hash,
                etag: rec.etag.clone(),
                synced_at: synced_at.to_owned(),
            }),
        });
    }
    Ok((state, docs))
}

/// Optimistic lock check before writing back to an external synced source: fails closed on remote drift.
pub fn verify_write_precondition(
    baseline: &SyncState,
    remote_id: &str,
    current_remote_hash: &str,
    current_remote_etag: Option<&str>,
) -> Result<(), KnowledgeError> {
    let Some(entry) = baseline.entries.get(remote_id) else {
        return Err(KnowledgeError::SyncConflict {
            doc_id: remote_id.to_owned(),
            expected: "<present_in_baseline>".to_owned(),
            actual: "<missing>".to_owned(),
        });
    };
    if entry.content_sha256 != current_remote_hash {
        return Err(KnowledgeError::SyncConflict {
            doc_id: entry.doc_id.clone(),
            expected: entry.content_sha256.clone(),
            actual: current_remote_hash.to_owned(),
        });
    }
    if let (Some(exp), Some(act)) = (entry.etag.as_deref(), current_remote_etag)
        && exp != act
    {
        return Err(KnowledgeError::SyncConflict {
            doc_id: entry.doc_id.clone(),
            expected: exp.to_owned(),
            actual: act.to_owned(),
        });
    }
    Ok(())
}

/// Filters synced documents strictly by `scope_policy` for retrieval.
pub fn filter_synced_docs<'a>(
    spec: &CollectionSpec,
    docs: &'a [Document],
    scope: Option<&str>,
) -> Result<Vec<&'a Document>, KnowledgeError> {
    validate_query_scope(spec, scope)?;
    Ok(docs
        .iter()
        .filter(|d| scope_allows(&spec.scope_policy, d.scope.as_deref(), scope))
        .collect())
}
