//! Strategy 3 (`decision_tree`): scope-isolated hierarchical taxonomy descent via pluggable `DecisionOracle` with BM25 lexical recall and fail-safe outage abstain.

use crate::{
    loader::{scope_allows, validate_query_scope},
    model::*,
    tokens::ko_grams,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const FLAT_MAX_NODES: usize = 254;
const FLAT_MAX_MENU_BYTES: usize = 74_000;
const NONE_KEY: &str = "__none__";
const NONE_MIN_PROB: f64 = 0.5;
const RESCUE_BELOW: f64 = 0.9;
const RESCUE_NODES: usize = 2;
const LEVEL_BONUS: f64 = 0.10;
const HOLD_BELOW: f64 = 0.80;
const RECALL_LEXICAL: usize = 30;
const RECALL_ITEMS: usize = 20;

/// Taxonomy node belonging to an optional scope.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TreeNode {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub examples: Vec<String>,
    pub parent_id: Option<String>,
    pub scope: Option<String>,
}

/// Q&A or article item filed under a taxonomy node.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TreeItem {
    pub id: String,
    pub category_id: String,
    pub question: String,
    pub answer: String,
    #[serde(default = "default_qa_kind")]
    pub kind: String,
    #[serde(default = "default_active")]
    pub status: String,
    pub scope: Option<String>,
}

fn default_qa_kind() -> String {
    "qa".to_owned()
}
fn default_active() -> String {
    "active".to_owned()
}

/// Structured choice answer from a System One / decision oracle (`__none__` is always last).
#[derive(Clone, Debug)]
pub struct ChoiceOutcome {
    pub choice: String,
    pub probabilities: BTreeMap<String, f64>,
}

/// Per-item leaf relevance score (`noul` in `[0,1]`, `directness` in `[0,2]`).
#[derive(Clone, Debug)]
pub struct ItemScore {
    pub item_id: String,
    pub noul: f64,
    pub directness: f64,
}

#[derive(Clone, Debug)]
pub enum OracleError {
    Unavailable(String),
    InvalidResponse(String),
}

/// Pluggable decision oracle (implemented by System One HTTP client or deterministic test doubles).
pub trait DecisionOracle: Send + Sync {
    /// Selects one key from ordered `(key, label)` options (preserving insertion order; `__none__` last).
    fn choose(
        &self,
        query: &str,
        options: &[(String, String)],
    ) -> Result<ChoiceOutcome, OracleError>;

    /// Scores candidate items for direct reply suitability (`noul`) and directness (`0..=2`).
    fn score_items(&self, query: &str, items: &[&TreeItem]) -> Result<Vec<ItemScore>, OracleError>;
}

/// In-memory taxonomy + item corpus for a `decision_tree` collection.
#[derive(Clone, Debug, Default)]
pub struct DecisionTreeCorpus {
    pub nodes: Vec<TreeNode>,
    pub items: Vec<TreeItem>,
}

#[derive(Clone, Debug)]
pub struct TreeSearchResult {
    pub hits: Vec<SearchHit>,
    pub abstained: bool,
    pub abstain_reason: Option<AbstainReason>,
    pub routed_leaf: Option<String>,
}

impl DecisionTreeCorpus {
    /// Runs scope-isolated decision-tree retrieval. On oracle outage, returns fail-safe `AbstainReason::OracleUnavailable`.
    pub fn search(
        &self,
        spec: &CollectionSpec,
        req: &QueryRequest,
        oracle: Option<&dyn DecisionOracle>,
    ) -> Result<TreeSearchResult, KnowledgeError> {
        validate_query_scope(spec, req.scope.as_deref())?;
        let Some(oracle) = oracle else {
            return Ok(TreeSearchResult {
                hits: Vec::new(),
                abstained: true,
                abstain_reason: Some(AbstainReason::OracleUnavailable),
                routed_leaf: None,
            });
        };

        // Strict scope filter BEFORE any menu construction, recall, or scoring.
        let scoped_nodes: Vec<&TreeNode> = self
            .nodes
            .iter()
            .filter(|n| scope_allows(&spec.scope_policy, n.scope.as_deref(), req.scope.as_deref()))
            .collect();
        let scoped_node_ids: BTreeSet<&str> = scoped_nodes.iter().map(|n| n.id.as_str()).collect();
        let scoped_items: Vec<&TreeItem> = self
            .items
            .iter()
            .filter(|it| it.status.eq_ignore_ascii_case("active"))
            .filter(|it| scoped_node_ids.contains(it.category_id.as_str()))
            .filter(|it| {
                scope_allows(
                    &spec.scope_policy,
                    it.scope.as_deref(),
                    req.scope.as_deref(),
                )
            })
            .collect();

        if scoped_nodes.is_empty() || scoped_items.is_empty() {
            return Ok(TreeSearchResult {
                hits: Vec::new(),
                abstained: true,
                abstain_reason: Some(AbstainReason::NoResults),
                routed_leaf: None,
            });
        }

        let children_map = build_children(&scoped_nodes);
        let node_map: BTreeMap<&str, &TreeNode> =
            scoped_nodes.iter().map(|n| (n.id.as_str(), *n)).collect();

        // Lexical item hints (strictly within scoped_items).
        let lexical_items = rank_items_bm25(&req.query, &scoped_items, RECALL_ITEMS);
        let mut hints_by_node: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for it in &lexical_items {
            let entry = hints_by_node.entry(it.category_id.as_str()).or_default();
            if entry.len() < 3 {
                entry.push(it.question.as_str());
            }
        }

        // Route from root forest (or recursively down cut branches).
        let (routed_leaf, decision_score, runners_up) = match route_tree(
            &req.query,
            &node_map,
            &children_map,
            &hints_by_node,
            None,
            oracle,
        ) {
            Ok(res) => res,
            Err(OracleError::Unavailable(_) | OracleError::InvalidResponse(_)) => {
                return Ok(TreeSearchResult {
                    hits: Vec::new(),
                    abstained: true,
                    abstain_reason: Some(AbstainReason::OracleUnavailable),
                    routed_leaf: None,
                });
            }
        };

        // Build candidate leaf pool: routed subtree + optional runners-up rescue + lexical item matches.
        let mut pool_ids: BTreeSet<&str> = BTreeSet::new();
        let mut pool: Vec<&TreeItem> = Vec::new();
        let mut own_count = 0usize;

        if let Some(leaf) = routed_leaf.as_deref() {
            let subtree = collect_subtree(leaf, &children_map);
            for it in &scoped_items {
                if subtree.contains(it.category_id.as_str()) && pool_ids.insert(it.id.as_str()) {
                    if it.category_id == leaf {
                        own_count += 1;
                    }
                    pool.push(*it);
                }
            }
        }
        if decision_score < RESCUE_BELOW {
            for runner in runners_up.iter().take(RESCUE_NODES) {
                let subtree = collect_subtree(runner, &children_map);
                let mut added = 0usize;
                for it in &scoped_items {
                    if added >= 64 {
                        break;
                    }
                    if subtree.contains(it.category_id.as_str()) && pool_ids.insert(it.id.as_str())
                    {
                        pool.push(*it);
                        added += 1;
                    }
                }
            }
        }
        for it in lexical_items {
            if pool_ids.insert(it.id.as_str()) {
                pool.push(it);
            }
        }

        if pool.is_empty() {
            return Ok(TreeSearchResult {
                hits: Vec::new(),
                abstained: true,
                abstain_reason: Some(AbstainReason::NoResults),
                routed_leaf,
            });
        }

        let item_map: BTreeMap<&str, &TreeItem> =
            pool.iter().map(|it| (it.id.as_str(), *it)).collect();
        let scored = match oracle.score_items(&req.query, &pool) {
            Ok(s) => s,
            Err(OracleError::Unavailable(_) | OracleError::InvalidResponse(_)) => {
                return Ok(TreeSearchResult {
                    hits: Vec::new(),
                    abstained: true,
                    abstain_reason: Some(AbstainReason::OracleUnavailable),
                    routed_leaf,
                });
            }
        };

        let mut hits = Vec::new();
        for sc in scored {
            let Some(item) = item_map.get(sc.item_id.as_str()) else {
                continue;
            };
            let bonus = if routed_leaf.as_deref() == Some(item.category_id.as_str())
                && pool.len() > own_count
            {
                LEVEL_BONUS
            } else {
                0.0
            };
            let combined = (sc.noul.clamp(0.0, 1.0) * 0.7)
                + ((sc.directness.clamp(0.0, 2.0) / 2.0) * 0.3)
                + bonus;
            hits.push(SearchHit {
                doc_id: format!("tree:{}", item.id),
                collection: spec.id.clone(),
                kind: item.kind.clone(),
                category: item.category_id.clone(),
                title: item.question.clone(),
                summary: item.answer.chars().take(240).collect(),
                snippet: crate::tokens::excerpt_snippet(&item.answer, 1000),
                score: combined,
                authority: spec.authority,
                validity: ValidityStatus::Active,
                match_kind: "decision_tree".to_owned(),
                scope: item.scope.clone(),
                governing: Vec::new(),
                superseded_by: None,
                authority_note: None,
            });
        }
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        });

        let abstained = hits.first().is_none_or(|top| top.score + 1e-9 < HOLD_BELOW);
        let final_leaf = if !abstained {
            routed_leaf.or_else(|| hits.first().map(|h| h.category.clone()))
        } else {
            routed_leaf
        };
        hits.truncate(req.limit);

        Ok(TreeSearchResult {
            hits,
            abstained,
            abstain_reason: abstained.then_some(AbstainReason::LowConfidence),
            routed_leaf: final_leaf,
        })
    }
}

fn route_tree(
    query: &str,
    node_map: &BTreeMap<&str, &TreeNode>,
    children_map: &BTreeMap<Option<&str>, Vec<&str>>,
    hints: &BTreeMap<&str, Vec<&str>>,
    start: Option<&str>,
    oracle: &dyn DecisionOracle,
) -> Result<(Option<String>, f64, Vec<String>), OracleError> {
    let pool_ids: Vec<&str> = match start {
        None => dfs_order(None, children_map),
        Some(s) => dfs_order(Some(s), children_map),
    };
    if pool_ids.len() == 1 {
        return Ok((Some(pool_ids[0].to_owned()), 1.0, Vec::new()));
    }

    let menu_ids = select_menu(query, &pool_ids, node_map, hints);
    let mut options: Vec<(String, String)> = menu_ids
        .iter()
        .filter_map(|id| {
            let n = node_map.get(id)?;
            Some(((*id).to_owned(), format_menu_label(n, node_map, hints)))
        })
        .collect();
    if start.is_none() {
        options.push((
            NONE_KEY.to_owned(),
            "None of the categories apply to this request.".to_owned(),
        ));
    }

    let out = oracle.choose(query, &options)?;
    let none_prob = out.probabilities.get(NONE_KEY).copied().unwrap_or(0.0);
    let mut chosen = out.choice.clone();
    if chosen == NONE_KEY
        && none_prob < NONE_MIN_PROB
        && let Some((best_k, _)) = out
            .probabilities
            .iter()
            .filter(|(k, _)| k.as_str() != NONE_KEY)
            .max_by(|a, b| a.1.total_cmp(b.1))
    {
        chosen = best_k.clone();
    }
    if chosen == NONE_KEY {
        return Ok((None, none_prob, Vec::new()));
    }
    let chosen_prob = out.probabilities.get(&chosen).copied().unwrap_or(0.0);

    // Collect non-lineage runners-up for low-confidence rescue.
    let mut runners: Vec<(&String, f64)> = out
        .probabilities
        .iter()
        .filter(|(k, _)| k.as_str() != NONE_KEY && k.as_str() != chosen.as_str())
        .map(|(k, v)| (k, *v))
        .collect();
    runners.sort_by(|a, b| b.1.total_cmp(&a.1));
    let runners_up: Vec<String> = runners.into_iter().map(|(k, _)| k.clone()).collect();

    // Cut-branch recursion when menu was truncated and chosen node has omitted descendants.
    let menu_set: BTreeSet<&str> = menu_ids.iter().copied().collect();
    if menu_ids.len() < pool_ids.len()
        && let Some(kids) = children_map.get(&Some(chosen.as_str()))
        && kids.iter().any(|k| !menu_set.contains(k))
    {
        return route_tree(query, node_map, children_map, hints, Some(&chosen), oracle);
    }

    Ok((Some(chosen), chosen_prob, runners_up))
}

fn build_children<'a>(nodes: &[&'a TreeNode]) -> BTreeMap<Option<&'a str>, Vec<&'a str>> {
    let ids: BTreeSet<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
    let mut map: BTreeMap<Option<&'a str>, Vec<&'a str>> = BTreeMap::new();
    for n in nodes {
        let parent = n.parent_id.as_deref().filter(|p| ids.contains(p));
        map.entry(parent).or_default().push(n.id.as_str());
    }
    map
}

fn dfs_order<'a>(
    root: Option<&'a str>,
    children: &BTreeMap<Option<&'a str>, Vec<&'a str>>,
) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut stack: Vec<&'a str> = match root {
        Some(r) => vec![r],
        None => children
            .get(&None)
            .map(|v| v.iter().rev().copied().collect())
            .unwrap_or_default(),
    };
    while let Some(id) = stack.pop() {
        out.push(id);
        if let Some(kids) = children.get(&Some(id)) {
            for k in kids.iter().rev() {
                stack.push(*k);
            }
        }
    }
    out
}

fn collect_subtree<'a>(
    root: &'a str,
    children: &BTreeMap<Option<&'a str>, Vec<&'a str>>,
) -> BTreeSet<&'a str> {
    dfs_order(Some(root), children).into_iter().collect()
}

fn format_menu_label(
    node: &TreeNode,
    node_map: &BTreeMap<&str, &TreeNode>,
    hints: &BTreeMap<&str, Vec<&str>>,
) -> String {
    let mut path_parts = vec![node.name.as_str()];
    let mut curr = node.parent_id.as_deref();
    let mut guard = 0;
    while let Some(pid) = curr {
        guard += 1;
        if guard > 16 {
            break;
        }
        let Some(p) = node_map.get(pid) else {
            break;
        };
        path_parts.push(p.name.as_str());
        curr = p.parent_id.as_deref();
    }
    path_parts.reverse();
    let desc: String = node.description.chars().take(240).collect();
    let mut label = format!("{} | {desc}", path_parts.join(" > "));
    if let Some(qs) = hints.get(node.id.as_str()) {
        let joined = qs
            .iter()
            .map(|q| q.chars().take(80).collect::<String>())
            .collect::<Vec<_>>()
            .join("; ");
        label.push_str(" | hints: ");
        label.push_str(&joined);
    }
    label
}

fn select_menu<'a>(
    query: &str,
    pool_ids: &[&'a str],
    node_map: &BTreeMap<&'a str, &'a TreeNode>,
    hints: &BTreeMap<&str, Vec<&str>>,
) -> Vec<&'a str> {
    let full_bytes: usize = pool_ids
        .iter()
        .filter_map(|id| node_map.get(id))
        .map(|n| n.id.len() + format_menu_label(n, node_map, hints).len() + 8)
        .sum();
    if pool_ids.len() <= FLAT_MAX_NODES && full_bytes <= FLAT_MAX_MENU_BYTES {
        return pool_ids.to_vec();
    }
    // Prefilter: keep top lexical matches + their ancestors + shallow roots up to 254 / 74KB.
    let q_grams: BTreeSet<String> = ko_grams(query).into_iter().collect();
    let mut scored: Vec<(usize, &'a str)> = pool_ids
        .iter()
        .filter_map(|id| {
            let n = node_map.get(id)?;
            let doc_grams: BTreeSet<String> = ko_grams(&format!(
                "{} {} {}",
                n.name,
                n.description,
                n.examples.join(" ")
            ))
            .into_iter()
            .collect();
            Some((q_grams.intersection(&doc_grams).count(), *id))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));

    let mut chosen: BTreeSet<&'a str> = BTreeSet::new();
    let mut bytes = 0usize;
    let mut push_with_ancestors = |id: &'a str| -> bool {
        let mut chain = vec![id];
        let mut cur = node_map.get(id).and_then(|n| n.parent_id.as_deref());
        while let Some(pid) = cur {
            if let Some((&k, p)) = node_map.get_key_value(pid) {
                chain.push(k);
                cur = p.parent_id.as_deref();
            } else {
                break;
            }
        }
        for anc in chain.into_iter().rev() {
            if chosen.contains(anc) || chosen.len() >= FLAT_MAX_NODES {
                continue;
            }
            let Some(n) = node_map.get(anc) else { continue };
            let sz = anc.len() + format_menu_label(n, node_map, hints).len() + 8;
            if bytes + sz > FLAT_MAX_MENU_BYTES {
                return true;
            }
            bytes += sz;
            chosen.insert(anc);
        }
        chosen.len() >= FLAT_MAX_NODES
    };
    for &(_, id) in scored.iter().take(RECALL_LEXICAL) {
        if push_with_ancestors(id) {
            break;
        }
    }
    for &id in pool_ids {
        if push_with_ancestors(id) {
            break;
        }
    }
    // Emit in DFS tree order.
    pool_ids
        .iter()
        .copied()
        .filter(|id| chosen.contains(id))
        .collect()
}

fn rank_items_bm25<'a>(query: &str, items: &[&'a TreeItem], limit: usize) -> Vec<&'a TreeItem> {
    let q_terms = ko_grams(query);
    if q_terms.is_empty() || items.is_empty() {
        return Vec::new();
    }
    let n = items.len() as f64;
    let docs: Vec<Vec<String>> = items
        .iter()
        .map(|it| ko_grams(&format!("{} {}", it.question, it.answer)))
        .collect();
    let avg_dl = (docs.iter().map(Vec::len).sum::<usize>() as f64 / n).max(1.0);
    let mut df: BTreeMap<&str, usize> = BTreeMap::new();
    for d in &docs {
        for t in d {
            *df.entry(t.as_str()).or_default() += 1;
        }
    }
    let mut scored: Vec<(f64, usize)> = Vec::new();
    for (idx, d) in docs.iter().enumerate() {
        let dl = d.len() as f64;
        let set: BTreeSet<&str> = d.iter().map(String::as_str).collect();
        let mut s = 0.0;
        for qt in &q_terms {
            if set.contains(qt.as_str()) {
                let f = *df.get(qt.as_str()).unwrap_or(&0) as f64;
                let idf = (1.0 + (n - f + 0.5) / (f + 0.5)).ln();
                let tf = 1.0;
                s += idf * (tf * 2.2) / (tf + 1.2 * (1.0 - 0.75 + 0.75 * dl / avg_dl));
            }
        }
        if s > 0.0 {
            scored.push((s, idx));
        }
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, idx)| items[idx])
        .collect()
}
