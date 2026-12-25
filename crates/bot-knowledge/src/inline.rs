//! Strategy 1 (`inline_cached`): scope-isolated full prompt compilation with expiry enforcement and cliff detection.

use crate::{
    loader::{doc_validity, scope_allows, validate_query_scope},
    model::*,
    tokens::{GramCoverage, estimate_tokens, ko_grams},
};
use std::collections::BTreeSet;

/// Compiled prompt-cached inline knowledge pack for a collection and scope.
#[derive(Clone, Debug)]
pub struct InlinePack {
    pub collection: String,
    pub scope: Option<String>,
    pub compiled_as_of: String,
    /// Earliest `valid_until` (`YYYY-MM-DD`) among active documents embedded in `rendered`.
    pub earliest_expiry: Option<String>,
    pub estimated_tokens: usize,
    pub active_doc_ids: Vec<String>,
    pub excluded_doc_ids: Vec<(String, ValidityStatus)>,
    pub rendered: String,
}

impl InlinePack {
    /// Returns true if any embedded document has expired by `as_of_date`.
    pub fn is_stale_at(&self, as_of_date: &str) -> bool {
        self.earliest_expiry
            .as_deref()
            .is_some_and(|exp| as_of_date > exp)
    }
}

/// Evaluates whether a collection fits in `inline_cached` mode and returns `(resolved, tokens, cliff_lint)`.
pub fn evaluate_strategy(
    spec: &CollectionSpec,
    docs: &[Document],
    as_of_date: &str,
) -> (ResolvedStrategy, usize, Option<LintIssue>) {
    let total_tokens: usize = docs
        .iter()
        .filter(|d| {
            doc_validity(
                &d.status,
                d.valid_from.as_deref(),
                d.valid_until.as_deref(),
                as_of_date,
            )
            .is_active()
        })
        .map(|d| estimate_tokens(&d.title) + estimate_tokens(&d.summary) + estimate_tokens(&d.body))
        .sum();
    match spec.strategy {
        Strategy::InlineCached => (ResolvedStrategy::InlineCached, total_tokens, None),
        Strategy::IndexedGraph => (ResolvedStrategy::IndexedGraph, total_tokens, None),
        Strategy::DecisionTree => (ResolvedStrategy::DecisionTree, total_tokens, None),
        Strategy::SyncedSource => (ResolvedStrategy::SyncedSource, total_tokens, None),
        Strategy::Auto => {
            if total_tokens <= spec.inline_token_limit {
                (ResolvedStrategy::InlineCached, total_tokens, None)
            } else {
                let issue = LintIssue {
                    severity: LintSeverity::Warning,
                    code: LintCode::StrategyTransitionCliff,
                    collection: spec.id.clone(),
                    doc_id: None,
                    path: spec.path.clone(),
                    message: format!(
                        "collection `{}` estimated {} tokens exceeds inline_token_limit {}; transitioning auto strategy to indexed_graph (run regression eval before deploy)",
                        spec.id, total_tokens, spec.inline_token_limit
                    ),
                };
                (ResolvedStrategy::IndexedGraph, total_tokens, Some(issue))
            }
        }
    }
}

/// Compiles an `InlinePack` strictly enforcing `spec.scope_policy` and excluding non-active documents.
pub fn compile_inline(
    spec: &CollectionSpec,
    docs: &[Document],
    scope: Option<&str>,
    as_of_date: &str,
) -> Result<InlinePack, KnowledgeError> {
    compile_inline_iter(spec, docs.iter(), scope, as_of_date)
}

pub(crate) fn compile_inline_iter<'a>(
    spec: &CollectionSpec,
    docs: impl IntoIterator<Item = &'a Document>,
    scope: Option<&str>,
    as_of_date: &str,
) -> Result<InlinePack, KnowledgeError> {
    validate_query_scope(spec, scope)?;
    let mut active = Vec::new();
    let mut excluded = Vec::new();
    let mut earliest_expiry: Option<String> = None;

    for doc in docs {
        if !scope_allows(&spec.scope_policy, doc.scope.as_deref(), scope) {
            continue;
        }
        let validity = doc_validity(
            &doc.status,
            doc.valid_from.as_deref(),
            doc.valid_until.as_deref(),
            as_of_date,
        );
        if validity.is_active() {
            if let Some(until) = doc
                .valid_until
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                match &earliest_expiry {
                    None => earliest_expiry = Some(until.to_owned()),
                    Some(prev) if until < prev.as_str() => earliest_expiry = Some(until.to_owned()),
                    _ => {}
                }
            }
            active.push(doc);
        } else {
            excluded.push((doc.id.clone(), validity));
        }
    }

    // Active curated docs strictly precede mirrors; deterministic ID tie-break.
    active.sort_by(|a, b| {
        a.is_mirror
            .cmp(&b.is_mirror)
            .then_with(|| b.authority.cmp(&a.authority))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut sections = Vec::new();
    for doc in &active {
        let mut header = format!("### {} ({})", doc.title, doc.id);
        if doc.is_mirror {
            header.push_str(" [reference_mirror]");
        }
        if !doc.summary.is_empty() {
            sections.push(format!("{header}\n> {}\n\n{}", doc.summary, doc.body));
        } else {
            sections.push(format!("{header}\n\n{}", doc.body));
        }
    }
    if !excluded.is_empty() {
        let lines: Vec<String> = excluded
            .iter()
            .map(|(id, st)| format!("- [{}] {id}", st.as_str()))
            .collect();
        sections.push(format!("### Excluded Documents\n{}", lines.join("\n")));
    }
    let rendered = sections.join("\n\n");
    let estimated_tokens = estimate_tokens(&rendered);

    Ok(InlinePack {
        collection: spec.id.clone(),
        scope: scope.map(str::to_owned),
        compiled_as_of: as_of_date.to_owned(),
        earliest_expiry,
        estimated_tokens,
        active_doc_ids: active.into_iter().map(|d| d.id.clone()).collect(),
        excluded_doc_ids: excluded,
        rendered,
    })
}

/// Validates an existing `InlinePack` at `as_of_date`, returning `StaleInlinePack` if any embedded doc expired.
pub fn verify_freshness(
    pack: &InlinePack,
    source_docs: &[Document],
    as_of_date: &str,
) -> Result<(), KnowledgeError> {
    verify_freshness_iter(pack, source_docs.iter(), as_of_date)
}

pub(crate) fn verify_freshness_iter<'a>(
    pack: &InlinePack,
    source_docs: impl IntoIterator<Item = &'a Document>,
    as_of_date: &str,
) -> Result<(), KnowledgeError> {
    if !pack.is_stale_at(as_of_date) {
        return Ok(());
    }
    let embedded: BTreeSet<&str> = pack.active_doc_ids.iter().map(String::as_str).collect();
    let expired_ids: Vec<String> = source_docs
        .into_iter()
        .filter(|d| embedded.contains(d.id.as_str()))
        .filter(|d| {
            !doc_validity(
                &d.status,
                d.valid_from.as_deref(),
                d.valid_until.as_deref(),
                as_of_date,
            )
            .is_active()
        })
        .map(|d| d.id.clone())
        .collect();
    Err(KnowledgeError::StaleInlinePack {
        as_of: as_of_date.to_owned(),
        expired_ids,
    })
}

/// Queries an `inline_cached` collection with mandatory scope isolation and live expiry filtering.
pub fn search_inline(
    spec: &CollectionSpec,
    docs: &[Document],
    req: &QueryRequest,
) -> Result<Vec<SearchHit>, KnowledgeError> {
    search_inline_iter(spec, docs.iter(), req)
}

pub(crate) fn search_inline_iter<'a>(
    spec: &CollectionSpec,
    docs: impl IntoIterator<Item = &'a Document>,
    req: &QueryRequest,
) -> Result<Vec<SearchHit>, KnowledgeError> {
    validate_query_scope(spec, req.scope.as_deref())?;
    let q_grams = ko_grams(&req.query);
    let coverage = GramCoverage::new(&q_grams);
    let mut hits = Vec::new();
    for doc in docs {
        if !scope_allows(
            &spec.scope_policy,
            doc.scope.as_deref(),
            req.scope.as_deref(),
        ) {
            continue;
        }
        if let Some(kind) = req.kind.as_deref()
            && !kind.eq_ignore_ascii_case("any")
            && doc.kind != kind
        {
            continue;
        }
        if let Some(cat) = req.category.as_deref()
            && doc.category != cat
        {
            continue;
        }
        let validity = doc_validity(
            &doc.status,
            doc.valid_from.as_deref(),
            doc.valid_until.as_deref(),
            &req.as_of_date,
        );
        if !validity.is_active() {
            continue;
        }
        let score = if q_grams.is_empty() {
            1.0
        } else {
            let matched = coverage.matched(&format!(
                "{} {} {} {}",
                doc.title,
                doc.aliases.join(" "),
                doc.summary,
                doc.body
            ));
            if matched == 0 {
                continue;
            }
            matched as f64 / q_grams.len() as f64
        };
        hits.push(SearchHit {
            doc_id: doc.id.clone(),
            collection: spec.id.clone(),
            kind: doc.kind.clone(),
            category: doc.category.clone(),
            title: doc.title.clone(),
            summary: doc.summary.clone(),
            snippet: crate::tokens::excerpt_snippet(&doc.body, 1000),
            score,
            authority: doc.authority,
            validity,
            match_kind: "inline_cached".to_owned(),
            scope: doc.scope.clone(),
            governing: Vec::new(),
            superseded_by: None,
            authority_note: doc.is_mirror.then(|| {
                "Reference mirror only; defer to active curated policies when both exist."
                    .to_owned()
            }),
        });
    }
    hits.sort_by(|a, b| {
        (a.authority == AuthorityTier::Mirror)
            .cmp(&(b.authority == AuthorityTier::Mirror))
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| a.doc_id.cmp(&b.doc_id))
    });
    hits.truncate(req.limit);
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_inline_functions_accept_untyped_empty_slice() {
        let spec = CollectionSpec {
            id: "policies".to_owned(),
            path: "policies".to_owned(),
            strategy: Strategy::InlineCached,
            authority: AuthorityTier::Policy,
            scope_policy: ScopePolicy::Unscoped,
            inline_token_limit: DEFAULT_INLINE_TOKEN_LIMIT,
            relation_hops: DEFAULT_RELATION_HOPS,
            on_expired: ExpiredPolicy::Exclude,
            jsonl_catalogs: Vec::new(),
            tree_nodes_path: None,
            tree_items_path: None,
            kind_default: None,
        };
        let pack = compile_inline(&spec, &[], None, "2026-12-25").unwrap();
        assert!(pack.active_doc_ids.is_empty());
        assert!(verify_freshness(&pack, &[], "2026-12-25").is_ok());
        let req = QueryRequest::new("shipping", "2026-12-25");
        let hits = search_inline(&spec, &[], &req).unwrap();
        assert!(hits.is_empty());
    }
}
