//! Unit tests for `bot-knowledge` covering all four strategies, scope isolation, expiry, relations, and authority precedence.

mod scope_isolation;
mod strategies;

use crate::{
    model::*,
    tree::{ChoiceOutcome, DecisionOracle, ItemScore, OracleError, TreeItem},
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn spec(
    id: &str,
    strategy: Strategy,
    authority: AuthorityTier,
    scope_policy: ScopePolicy,
) -> CollectionSpec {
    CollectionSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        strategy,
        authority,
        scope_policy,
        inline_token_limit: DEFAULT_INLINE_TOKEN_LIMIT,
        relation_hops: 2,
        on_expired: ExpiredPolicy::Exclude,
        jsonl_catalogs: Vec::new(),
        tree_nodes_path: None,
        tree_items_path: None,
        kind_default: None,
    }
}

pub(super) fn required_scope(allowed: &[&str]) -> ScopePolicy {
    ScopePolicy::Required {
        field: "scope".to_owned(),
        allowed: allowed
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<BTreeSet<_>>(),
    }
}

pub(super) fn make_doc(
    id: &str,
    collection: &str,
    title: &str,
    body: &str,
    scope: Option<&str>,
    authority: AuthorityTier,
) -> Document {
    Document {
        id: id.to_owned(),
        collection: collection.to_owned(),
        kind: "policy".to_owned(),
        category: "general".to_owned(),
        title: title.to_owned(),
        summary: body.chars().take(120).collect(),
        body: body.to_owned(),
        rel_path: format!("{collection}/{id}.md"),
        sha256: crate::tokens::sha256_hex(body.as_bytes()),
        status: "active".to_owned(),
        valid_from: None,
        valid_until: None,
        scope: scope.map(str::to_owned),
        authority,
        is_mirror: authority == AuthorityTier::Mirror,
        aliases: Vec::new(),
        sku: None,
        relations: DocRelations::default(),
        extra: serde_json::json!({}),
        revisions: Vec::new(),
        sync: None,
    }
}

/// Deterministic mock oracle recording every menu option it observed (proving foreign scopes never enter prompts).
pub(super) struct MockOracle {
    pub seen_options: std::sync::Mutex<Vec<Vec<String>>>,
    pub pick_contains: String,
    pub noul: f64,
    pub directness: f64,
}

impl MockOracle {
    pub(super) fn new(pick_contains: &str, noul: f64, directness: f64) -> Self {
        Self {
            seen_options: std::sync::Mutex::new(Vec::new()),
            pick_contains: pick_contains.to_owned(),
            noul,
            directness,
        }
    }
}

impl DecisionOracle for MockOracle {
    fn choose(
        &self,
        _query: &str,
        options: &[(String, String)],
    ) -> Result<ChoiceOutcome, OracleError> {
        self.seen_options
            .lock()
            .unwrap()
            .push(options.iter().map(|(k, _)| k.clone()).collect());
        let picked = options
            .iter()
            .find(|(k, lbl)| k.contains(&self.pick_contains) || lbl.contains(&self.pick_contains))
            .map(|(k, _)| k.clone())
            .unwrap_or_else(|| "__none__".to_owned());
        let mut probs = BTreeMap::new();
        for (k, _) in options {
            probs.insert(k.clone(), if *k == picked { 0.92 } else { 0.02 });
        }
        Ok(ChoiceOutcome {
            choice: picked,
            probabilities: probs,
        })
    }

    fn score_items(
        &self,
        _query: &str,
        items: &[&TreeItem],
    ) -> Result<Vec<ItemScore>, OracleError> {
        Ok(items
            .iter()
            .map(|it| ItemScore {
                item_id: it.id.clone(),
                noul: self.noul,
                directness: self.directness,
            })
            .collect())
    }
}

/// Oracle double simulating an upstream Liquid System One outage.
pub(super) struct FailingOracle;

impl DecisionOracle for FailingOracle {
    fn choose(&self, _: &str, _: &[(String, String)]) -> Result<ChoiceOutcome, OracleError> {
        Err(OracleError::Unavailable("503 upstream down".into()))
    }
    fn score_items(&self, _: &str, _: &[&TreeItem]) -> Result<Vec<ItemScore>, OracleError> {
        Err(OracleError::Unavailable("503 upstream down".into()))
    }
}
