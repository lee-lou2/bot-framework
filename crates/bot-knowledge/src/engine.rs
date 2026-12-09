//! Unified `KnowledgeEngine` orchestrating all four strategies, mandatory scope checks, inline expiry guards, and cross-collection authority precedence (`Canonical > Policy > Faq > Mirror`).

use crate::{
    index::KnowledgeIndex,
    inline::{InlinePack, compile_inline, evaluate_strategy, search_inline, verify_freshness},
    lint::{enforce_boot, lint_corpus},
    loader::{LoadedFolder, load_folder, validate_query_scope},
    model::*,
    tokens::alias_key,
    tree::{DecisionOracle, DecisionTreeCorpus},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{Arc, RwLock},
};

/// Unified knowledge engine compiled from a declarative folder (`knowledge.yaml` + `GUIDE.md`).
pub struct KnowledgeEngine {
    manifest: KnowledgeManifest,
    guide: Option<String>,
    docs: Vec<Document>,
    lint: Vec<LintIssue>,
    resolved: BTreeMap<String, ResolvedStrategy>,
    index: Option<KnowledgeIndex>,
    trees: BTreeMap<String, DecisionTreeCorpus>,
    oracle: Option<Arc<dyn DecisionOracle>>,
    inline_cache: RwLock<BTreeMap<(String, Option<String>), InlinePack>>,
}

impl KnowledgeEngine {
    /// Loads, lints, and compiles a knowledge folder, placing the read-only SQLite sidecar at `index_path`.
    pub fn from_folder(
        root: &Path,
        index_path: &Path,
        as_of_date: &str,
        oracle: Option<Arc<dyn DecisionOracle>>,
    ) -> Result<Self, KnowledgeError> {
        let loaded = load_folder(root)?;
        Self::from_loaded(loaded, index_path, as_of_date, oracle)
    }

    /// Compiles an engine from pre-loaded `LoadedFolder` data (also useful for programmatic/synced corpora).
    pub fn from_loaded(
        loaded: LoadedFolder,
        index_path: &Path,
        as_of_date: &str,
        oracle: Option<Arc<dyn DecisionOracle>>,
    ) -> Result<Self, KnowledgeError> {
        let lint = lint_corpus(
            &loaded.manifest,
            &loaded.documents,
            &loaded.load_issues,
            as_of_date,
        );
        enforce_boot(&lint)?;

        let mut resolved = BTreeMap::new();
        let mut need_index = false;
        let mut trees = BTreeMap::new();

        for spec in &loaded.manifest.collections {
            let coll_docs: Vec<Document> = loaded
                .documents
                .iter()
                .filter(|d| d.collection == spec.id)
                .cloned()
                .collect();
            let (strat, _tokens, _cliff) = evaluate_strategy(spec, &coll_docs, as_of_date);
            resolved.insert(spec.id.clone(), strat);
            if matches!(
                strat,
                ResolvedStrategy::IndexedGraph | ResolvedStrategy::SyncedSource
            ) {
                need_index = true;
            }
            if strat == ResolvedStrategy::DecisionTree {
                let corpus = load_tree_corpus(&loaded.root, spec)?;
                trees.insert(spec.id.clone(), corpus);
            }
        }

        let index = if need_index {
            Some(KnowledgeIndex::build_atomic(
                index_path,
                &loaded.documents,
                &lint,
                as_of_date,
            )?)
        } else {
            None
        };

        Ok(Self {
            manifest: loaded.manifest,
            guide: loaded.guide,
            docs: loaded.documents,
            lint,
            resolved,
            index,
            trees,
            oracle,
            inline_cache: RwLock::new(BTreeMap::new()),
        })
    }

    /// Registers an in-memory `DecisionTreeCorpus` for a `decision_tree` collection (e.g. from external loader/tests).
    pub fn attach_tree(&mut self, collection_id: impl Into<String>, corpus: DecisionTreeCorpus) {
        self.trees.insert(collection_id.into(), corpus);
    }

    pub fn manifest(&self) -> &KnowledgeManifest {
        &self.manifest
    }

    pub fn guide(&self) -> Option<&str> {
        self.guide.as_deref()
    }

    pub fn lint_issues(&self) -> &[LintIssue] {
        &self.lint
    }

    pub fn resolved_strategy(&self, collection: &str) -> Option<ResolvedStrategy> {
        self.resolved.get(collection).copied()
    }

    /// Returns a fresh prompt-cached `InlinePack` for `collection` and `scope` at `as_of_date`.
    ///
    /// If a cached pack has an `earliest_expiry < as_of_date`, it automatically recompiles from source
    /// so expired documents are never served silently.
    pub fn inline_pack(
        &self,
        collection: &str,
        scope: Option<&str>,
        as_of_date: &str,
        auto_recompile: bool,
    ) -> Result<InlinePack, KnowledgeError> {
        let spec = self.spec(collection)?;
        let coll_docs: Vec<Document> = self
            .docs
            .iter()
            .filter(|d| d.collection == spec.id)
            .cloned()
            .collect();
        let key = (spec.id.clone(), scope.map(str::to_owned));

        if let Ok(cache) = self.inline_cache.read()
            && let Some(existing) = cache.get(&key)
        {
            match verify_freshness(existing, &coll_docs, as_of_date) {
                Ok(()) if existing.compiled_as_of == as_of_date => return Ok(existing.clone()),
                Err(stale) if !auto_recompile => return Err(stale),
                _ => {}
            }
        }
        let fresh = compile_inline(spec, &coll_docs, scope, as_of_date)?;
        if let Ok(mut cache) = self.inline_cache.write() {
            cache.insert(key, fresh.clone());
        }
        Ok(fresh)
    }

    /// Unified query across all selected collections, enforcing scope isolation across all 4 strategies
    /// and applying cross-collection conflict precedence (`Canonical > Policy > Faq > Mirror`).
    pub fn query(&self, req: &QueryRequest) -> Result<QueryResponse, KnowledgeError> {
        let targets: Vec<&CollectionSpec> = if req.collections.is_empty() {
            self.manifest.collections.iter().collect()
        } else {
            let wanted: BTreeSet<&str> = req.collections.iter().map(String::as_str).collect();
            self.manifest
                .collections
                .iter()
                .filter(|c| wanted.contains(c.id.as_str()))
                .collect()
        };

        let mut all_hits = Vec::new();
        let mut strategies_used = Vec::new();
        let mut oracle_unavailable = false;
        let mut tree_abstained = false;

        for spec in targets {
            validate_query_scope(spec, req.scope.as_deref())?;
            let strat = self
                .resolved
                .get(&spec.id)
                .copied()
                .unwrap_or(ResolvedStrategy::IndexedGraph);
            strategies_used.push((spec.id.clone(), strat));

            match strat {
                ResolvedStrategy::InlineCached => {
                    let coll_docs: Vec<Document> = self
                        .docs
                        .iter()
                        .filter(|d| d.collection == spec.id)
                        .cloned()
                        .collect();
                    all_hits.extend(search_inline(spec, &coll_docs, req)?);
                }
                ResolvedStrategy::IndexedGraph | ResolvedStrategy::SyncedSource => {
                    if let Some(idx) = &self.index {
                        all_hits.extend(idx.search_collection(spec, req)?);
                    }
                }
                ResolvedStrategy::DecisionTree => {
                    if let Some(tree) = self.trees.get(&spec.id) {
                        let out = tree.search(spec, req, self.oracle.as_deref())?;
                        if out.abstained {
                            tree_abstained = true;
                            if out.abstain_reason == Some(AbstainReason::OracleUnavailable) {
                                oracle_unavailable = true;
                            }
                        } else {
                            all_hits.extend(out.hits);
                        }
                    }
                }
            }
        }

        let conflicts = resolve_cross_collection_conflicts(&mut all_hits);
        all_hits.sort_by(|a, b| {
            a.superseded_by
                .is_some()
                .cmp(&b.superseded_by.is_some())
                .then_with(|| (!a.validity.is_active()).cmp(&(!b.validity.is_active())))
                .then_with(|| b.authority.cmp(&a.authority))
                .then_with(|| b.score.total_cmp(&a.score))
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        });
        all_hits.truncate(req.limit.clamp(1, 50));

        let (abstained, abstain_reason) = if all_hits.is_empty() {
            if oracle_unavailable {
                (true, Some(AbstainReason::OracleUnavailable))
            } else if tree_abstained {
                (true, Some(AbstainReason::LowConfidence))
            } else {
                (true, Some(AbstainReason::NoResults))
            }
        } else {
            (false, None)
        };

        Ok(QueryResponse {
            hits: all_hits,
            abstained,
            abstain_reason,
            conflicts,
            strategies_used,
        })
    }

    /// Reads one document at `as_of_date` with bi-temporal revision selection and scope enforcement.
    pub fn read_doc(
        &self,
        collection: &str,
        doc_ref: &str,
        scope: Option<&str>,
        as_of_date: &str,
    ) -> Result<Option<ReadDocResult>, KnowledgeError> {
        let spec = self.spec(collection)?;
        if let Some(idx) = &self.index {
            return idx.read_doc(spec, doc_ref, scope, as_of_date, spec.relation_hops);
        }
        validate_query_scope(spec, scope)?;
        let key = alias_key(doc_ref);
        let found = self.docs.iter().find(|d| {
            d.collection == spec.id
                && crate::loader::scope_allows(&spec.scope_policy, d.scope.as_deref(), scope)
                && (d.id == doc_ref || alias_key(&d.id) == key || alias_key(&d.title) == key)
        });
        Ok(found.map(|d| ReadDocResult {
            doc_id: d.id.clone(),
            collection: d.collection.clone(),
            version_no: 0,
            title: d.title.clone(),
            summary: d.summary.clone(),
            body: d.body.clone(),
            validity: crate::loader::doc_validity(
                &d.status,
                d.valid_from.as_deref(),
                d.valid_until.as_deref(),
                as_of_date,
            ),
            authority: d.authority,
            is_mirror: d.is_mirror,
            coverage_gap: false,
            scope: d.scope.clone(),
            governing: Vec::new(),
            related: Vec::new(),
            authority_note: d.is_mirror.then(|| {
                "Reference mirror only; defer to active curated policies when both exist."
                    .to_owned()
            }),
        }))
    }

    fn spec(&self, collection: &str) -> Result<&CollectionSpec, KnowledgeError> {
        self.manifest
            .collections
            .iter()
            .find(|c| c.id == collection)
            .ok_or_else(|| KnowledgeError::Invalid(format!("unknown collection `{collection}`")))
    }
}

/// Resolves cross-collection overlaps using strict `Canonical > Policy > Faq > Mirror` precedence.
fn resolve_cross_collection_conflicts(hits: &mut [SearchHit]) -> Vec<ConflictResolution> {
    let mut by_key: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, hit) in hits.iter().enumerate() {
        if !hit.validity.is_active() {
            continue;
        }
        let k = alias_key(&hit.title);
        if k.chars().count() >= 3 {
            by_key.entry(k).or_default().push(idx);
        }
    }
    let mut resolutions = Vec::new();
    for (key, indices) in by_key {
        if indices.len() < 2 {
            continue;
        }
        let colls: BTreeSet<&str> = indices
            .iter()
            .map(|&i| hits[i].collection.as_str())
            .collect();
        if colls.len() < 2 {
            continue;
        }
        let &winner_idx = indices
            .iter()
            .max_by(|&&a, &&b| {
                hits[a]
                    .authority
                    .cmp(&hits[b].authority)
                    .then_with(|| hits[a].score.total_cmp(&hits[b].score))
            })
            .unwrap();
        let winner_id = hits[winner_idx].doc_id.clone();
        let winner_auth = hits[winner_idx].authority;
        for &idx in &indices {
            if idx == winner_idx || hits[idx].collection == hits[winner_idx].collection {
                continue;
            }
            if hits[idx].authority < winner_auth {
                hits[idx].superseded_by = Some(winner_id.clone());
                resolutions.push(ConflictResolution {
                    key: key.clone(),
                    winner_id: winner_id.clone(),
                    winner_authority: winner_auth,
                    loser_id: hits[idx].doc_id.clone(),
                    loser_authority: hits[idx].authority,
                });
            }
        }
    }
    resolutions
}

fn load_tree_corpus(
    root: &Path,
    spec: &CollectionSpec,
) -> Result<DecisionTreeCorpus, KnowledgeError> {
    let mut corpus = DecisionTreeCorpus::default();
    if let Some(rel) = &spec.tree_nodes_path {
        let p = root.join(rel);
        if p.is_file() {
            let raw = std::fs::read_to_string(&p).map_err(|source| KnowledgeError::Io {
                path: p.display().to_string(),
                source,
            })?;
            let val: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|e| KnowledgeError::Manifest(format!("{rel}: {e}")))?;
            let arr = if let Some(inner) = val.get("nodes") {
                inner.clone()
            } else {
                val
            };
            corpus.nodes = serde_json::from_value(arr)
                .map_err(|e| KnowledgeError::Manifest(format!("{rel}: {e}")))?;
        }
    }
    if let Some(rel) = &spec.tree_items_path {
        let p = root.join(rel);
        if p.is_file() {
            let raw = std::fs::read_to_string(&p).map_err(|source| KnowledgeError::Io {
                path: p.display().to_string(),
                source,
            })?;
            for line in raw.lines().filter(|l| !l.trim().is_empty()) {
                let item = serde_json::from_str(line)
                    .map_err(|e| KnowledgeError::Manifest(format!("{rel}: {e}")))?;
                corpus.items.push(item);
            }
        }
    }
    Ok(corpus)
}
