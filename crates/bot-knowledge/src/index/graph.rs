//! Scope-enforced 1–2 hop relation traversal and SQLite row mapping helpers for `KnowledgeIndex`.

use super::KnowledgeIndex;
use crate::{
    loader::{doc_validity, governing_rank},
    model::*,
    tokens::excerpt_snippet,
};
use rusqlite::{Connection, params};
use std::collections::{BTreeSet, VecDeque};

pub(super) struct DocRow {
    pub doc_id: String,
    pub kind: String,
    pub category: String,
    pub title: String,
    pub summary: String,
    pub body: String,
    pub status: String,
    pub valid_from: Option<String>,
    pub valid_until: Option<String>,
    pub scope: Option<String>,
    pub authority: AuthorityTier,
    pub is_mirror: bool,
}

impl KnowledgeIndex {
    /// Expands governing relations up to `max_hops` (1 or 2), enforcing scope isolation on EVERY hop.
    pub(super) fn governing_neighbors(
        &self,
        conn: &Connection,
        spec: &CollectionSpec,
        root_id: &str,
        scope: Option<&str>,
        as_of_date: &str,
        max_hops: u8,
    ) -> Result<Vec<RelationExcerpt>, KnowledgeError> {
        let sql = format!(
            "SELECT e.rel, d.doc_id, d.title, d.summary, d.body, d.status, d.valid_from, d.valid_until
             FROM kb_edge e
             JOIN kb_doc d ON d.doc_id = e.dst AND d.version_no = 0
             WHERE e.src = ?1 AND {}
             ORDER BY d.doc_id ASC",
            scope_sql(&spec.scope_policy, scope, "?2")
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut visited: BTreeSet<String> = BTreeSet::from([root_id.to_owned()]);
        let mut queue: VecDeque<(String, u8)> = VecDeque::from([(root_id.to_owned(), 0)]);
        let mut found: Vec<(u8, u8, RelationExcerpt)> = Vec::new();

        while let Some((curr, depth)) = queue.pop_front() {
            if depth >= max_hops {
                continue;
            }
            let rows = stmt.query_map(params![curr, scope.unwrap_or("")], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            })?;
            for row in rows {
                let (rel, dst, title, summary, body, status, vf, vu) = row?;
                let Some(rank) = governing_rank(&rel) else {
                    continue;
                };
                if !visited.insert(dst.clone()) {
                    continue;
                }
                let validity = doc_validity(&status, vf.as_deref(), vu.as_deref(), as_of_date);
                if !validity.is_active() {
                    continue;
                }
                let next_hop = depth + 1;
                let excerpt = if !summary.is_empty() {
                    summary
                } else {
                    excerpt_snippet(&body, 600)
                };
                found.push((
                    next_hop,
                    rank,
                    RelationExcerpt {
                        rel,
                        target_id: dst.clone(),
                        title,
                        hop: next_hop,
                        validity,
                        excerpt,
                    },
                ));
                if next_hop < max_hops {
                    queue.push_back((dst, next_hop));
                }
            }
        }

        found.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.target_id.cmp(&b.2.target_id))
        });
        found.truncate(8);
        Ok(found.into_iter().map(|(_, _, ex)| ex).collect())
    }

    pub(super) fn related_neighbors(
        &self,
        conn: &Connection,
        spec: &CollectionSpec,
        root_id: &str,
        scope: Option<&str>,
        as_of_date: &str,
    ) -> Result<Vec<RelationExcerpt>, KnowledgeError> {
        let sql = format!(
            "SELECT e.rel, d.doc_id, d.title, d.summary, d.body, d.status, d.valid_from, d.valid_until
             FROM kb_edge e
             JOIN kb_doc d ON d.doc_id = e.dst AND d.version_no = 0
             WHERE e.src = ?1 AND e.rel = 'related' AND {}
             ORDER BY d.doc_id ASC LIMIT 6",
            scope_sql(&spec.scope_policy, scope, "?2")
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![root_id, scope.unwrap_or("")], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (rel, dst, title, summary, body, status, vf, vu) = row?;
            let validity = doc_validity(&status, vf.as_deref(), vu.as_deref(), as_of_date);
            out.push(RelationExcerpt {
                rel,
                target_id: dst,
                title,
                hop: 1,
                validity,
                excerpt: if !summary.is_empty() {
                    summary
                } else {
                    body.chars().take(240).collect()
                },
            });
        }
        Ok(out)
    }
}

pub(super) fn map_doc_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DocRow> {
    let auth_i: i64 = r.get(10)?;
    let mirror_i: i64 = r.get(11)?;
    let authority = int_to_authority(auth_i);
    Ok(DocRow {
        doc_id: r.get(0)?,
        kind: r.get(1)?,
        category: r.get(2)?,
        title: r.get(3)?,
        summary: r.get(4)?,
        body: r.get(5)?,
        status: r.get(6)?,
        valid_from: r.get(7)?,
        valid_until: r.get(8)?,
        scope: r.get(9)?,
        authority,
        is_mirror: mirror_i != 0 || authority == AuthorityTier::Mirror,
    })
}

#[allow(clippy::type_complexity)]
pub(super) fn map_read_row(
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<(
    u32,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    i64,
    String,
    String,
    String,
)> {
    Ok((
        r.get::<_, u32>(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
        r.get(9)?,
        r.get(10)?,
    ))
}

pub(super) fn int_to_authority(v: i64) -> AuthorityTier {
    match v {
        1 => AuthorityTier::Mirror,
        2 => AuthorityTier::Faq,
        4 => AuthorityTier::Canonical,
        _ => AuthorityTier::Policy,
    }
}

pub(super) fn matches_filters(doc: &DocRow, req: &QueryRequest) -> bool {
    if let Some(kind) = req.kind.as_deref()
        && !matches!(kind.to_ascii_lowercase().as_str(), "*" | "all" | "any")
        && doc.kind != kind
    {
        return false;
    }
    if let Some(cat) = req.category.as_deref()
        && !matches!(cat.to_ascii_lowercase().as_str(), "*" | "all" | "any")
        && doc.category != cat
    {
        return false;
    }
    true
}

pub(super) fn row_to_hit(
    doc: DocRow,
    collection: &str,
    as_of_date: &str,
    score: f64,
    match_kind: &str,
) -> SearchHit {
    let validity = doc_validity(
        &doc.status,
        doc.valid_from.as_deref(),
        doc.valid_until.as_deref(),
        as_of_date,
    );
    SearchHit {
        doc_id: doc.doc_id,
        collection: collection.to_owned(),
        kind: doc.kind,
        category: doc.category,
        title: doc.title,
        summary: doc.summary,
        snippet: excerpt_snippet(&doc.body, 1000),
        score,
        authority: doc.authority,
        validity,
        match_kind: match_kind.to_owned(),
        scope: doc.scope,
        governing: Vec::new(),
        superseded_by: None,
        authority_note: doc.is_mirror.then(|| {
            "Reference mirror only; defer to active curated policies when both exist.".to_owned()
        }),
    }
}

pub(super) fn scope_sql(policy: &ScopePolicy, scope: Option<&str>, param: &str) -> String {
    match policy {
        ScopePolicy::Required { .. } => format!("d.scope = {param}"),
        ScopePolicy::Unscoped => match scope {
            Some(_) => format!("(d.scope IS NULL OR d.scope = {param})"),
            None => format!("(d.scope IS NULL AND {param} = '')"),
        },
    }
}

pub(super) fn next_day_iso(date: &str) -> String {
    if let Ok(d) = chrono::NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d")
        && let Some(next) = d.succ_opt()
    {
        return format!("{}T00:00:00Z", next.format("%Y-%m-%d"));
    }
    format!("{}T23:59:59Z", date.trim())
}
