//! Read-only SQLite query paths: alias pinning, Korean-bigram FTS5 + coverage floor, substring fallback, and bi-temporal `read_doc`.

use super::{
    KnowledgeIndex,
    graph::{
        DocRow, int_to_authority, map_doc_row, map_read_row, matches_filters, next_day_iso,
        row_to_hit, scope_sql,
    },
};
use crate::{
    loader::{doc_validity, scope_allows, validate_query_scope},
    model::*,
    tokens::{alias_key, compact_sku, ko_grams, korean_only_grams},
};
use rusqlite::{Connection, params};
use std::collections::{BTreeMap, BTreeSet};

impl KnowledgeIndex {
    /// Searches one collection with SQL-enforced scope isolation, alias pinning, Korean-bigram FTS5,
    /// mirror quarantine, and 1–2 hop governing relation expansion.
    pub fn search_collection(
        &self,
        spec: &CollectionSpec,
        req: &QueryRequest,
    ) -> Result<Vec<SearchHit>, KnowledgeError> {
        validate_query_scope(spec, req.scope.as_deref())?;
        let conn = self.open_ro()?;
        let limit = req.limit.clamp(1, 50);
        let hops = req.relation_hops.unwrap_or(spec.relation_hops).clamp(1, 2);

        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut exact_hits = self.exact_alias_hits(&conn, spec, req, limit)?;
        for h in &exact_hits {
            seen.insert(h.doc_id.clone());
        }

        let mut others = Vec::new();
        if exact_hits.len() < limit {
            for h in self.fts_hits(&conn, spec, req, limit * 3)? {
                if seen.insert(h.doc_id.clone()) {
                    others.push(h);
                }
            }
        }
        if exact_hits.len() + others.len() < limit {
            for h in self.substring_hits(&conn, spec, req, limit * 2)? {
                if seen.insert(h.doc_id.clone()) {
                    others.push(h);
                }
            }
        }

        others.sort_by(|a, b| {
            (!a.validity.is_active())
                .cmp(&(!b.validity.is_active()))
                .then_with(|| {
                    (a.authority == AuthorityTier::Mirror)
                        .cmp(&(b.authority == AuthorityTier::Mirror))
                })
                .then_with(|| b.score.total_cmp(&a.score))
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        });

        let active_curated = exact_hits
            .iter()
            .chain(others.iter())
            .filter(|h| h.validity.is_active() && h.authority != AuthorityTier::Mirror)
            .count();
        if active_curated >= 2 {
            exact_hits.retain(|h| h.authority != AuthorityTier::Mirror);
            others.retain(|h| h.authority != AuthorityTier::Mirror);
        }

        exact_hits.extend(others);
        exact_hits.truncate(limit);

        for hit in &mut exact_hits {
            hit.governing = self.governing_neighbors(
                &conn,
                spec,
                &hit.doc_id,
                req.scope.as_deref(),
                &req.as_of_date,
                hops,
            )?;
        }
        Ok(exact_hits)
    }

    /// Bi-temporal `read_doc`: resolves exact ID or alias, selects version active at `as_of_date`,
    /// enforces `spec.scope_policy`, and returns governing + related neighbors.
    pub fn read_doc(
        &self,
        spec: &CollectionSpec,
        doc_ref: &str,
        scope: Option<&str>,
        as_of_date: &str,
        hops: u8,
    ) -> Result<Option<ReadDocResult>, KnowledgeError> {
        validate_query_scope(spec, scope)?;
        let conn = self.open_ro()?;
        let Some(doc_id) = self.resolve_doc_id(&conn, spec, doc_ref, scope)? else {
            return Ok(None);
        };
        let before = next_day_iso(as_of_date);

        let mut stmt = conn.prepare(
            "SELECT version_no, tx_from, status, valid_from, valid_until, scope, authority, is_mirror, title, summary, body
             FROM kb_doc
             WHERE doc_id = ?1 AND collection = ?2 AND tx_from < ?3 AND (tx_to IS NULL OR tx_to >= ?3)
             ORDER BY tx_from DESC, version_no ASC LIMIT 1",
        )?;
        let mut coverage_gap = false;
        let row = match stmt.query_row(params![doc_id, spec.id, before], map_read_row) {
            Ok(r) => Some(r),
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                coverage_gap = true;
                let mut fb = conn.prepare(
                    "SELECT version_no, tx_from, status, valid_from, valid_until, scope, authority, is_mirror, title, summary, body
                     FROM kb_doc
                     WHERE doc_id = ?1 AND collection = ?2
                     ORDER BY tx_from ASC, version_no ASC LIMIT 1",
                )?;
                match fb.query_row(params![doc_id, spec.id], map_read_row) {
                    Ok(r) => Some(r),
                    Err(rusqlite::Error::QueryReturnedNoRows) => None,
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) => return Err(e.into()),
        };

        let Some((
            ver,
            _tx_from,
            status,
            vf,
            vu,
            doc_scope,
            auth_i,
            mirror_i,
            title,
            summary,
            body,
        )) = row
        else {
            return Ok(None);
        };
        if !scope_allows(&spec.scope_policy, doc_scope.as_deref(), scope) {
            return Ok(None);
        }
        let authority = int_to_authority(auth_i);
        let is_mirror = mirror_i != 0 || authority == AuthorityTier::Mirror;
        let validity = doc_validity(&status, vf.as_deref(), vu.as_deref(), as_of_date);
        let governing =
            self.governing_neighbors(&conn, spec, &doc_id, scope, as_of_date, hops.clamp(1, 2))?;
        let related = self.related_neighbors(&conn, spec, &doc_id, scope, as_of_date)?;

        Ok(Some(ReadDocResult {
            doc_id,
            collection: spec.id.clone(),
            version_no: ver,
            title,
            summary,
            body,
            validity,
            authority,
            is_mirror,
            coverage_gap,
            scope: doc_scope,
            governing,
            related,
            authority_note: is_mirror.then(|| {
                "Reference mirror only; defer to active curated policies when both exist."
                    .to_owned()
            }),
        }))
    }

    fn resolve_doc_id(
        &self,
        conn: &Connection,
        spec: &CollectionSpec,
        doc_ref: &str,
        scope: Option<&str>,
    ) -> Result<Option<String>, KnowledgeError> {
        let key = alias_key(doc_ref);
        let compact = compact_sku(doc_ref);
        let sql = format!(
            "SELECT DISTINCT d.doc_id
             FROM kb_alias a
             JOIN kb_doc d ON d.doc_id = a.doc_id AND d.version_no = 0
             WHERE d.collection = ?1 AND (a.key = ?2 OR a.key = ?3) AND {}
             ORDER BY CASE a.source
               WHEN 'id' THEN 0 WHEN 'bare_id' THEN 1 WHEN 'sku' THEN 2 WHEN 'sku_compact' THEN 2
               WHEN 'alias' THEN 3 WHEN 'title' THEN 4 ELSE 5 END, d.doc_id
             LIMIT 1",
            scope_sql(&spec.scope_policy, scope, "?4")
        );
        let mut stmt = conn.prepare(&sql)?;
        match stmt.query_row(params![spec.id, key, compact, scope.unwrap_or("")], |r| {
            r.get::<_, String>(0)
        }) {
            Ok(id) => Ok(Some(id)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn exact_alias_hits(
        &self,
        conn: &Connection,
        spec: &CollectionSpec,
        req: &QueryRequest,
        limit: usize,
    ) -> Result<Vec<SearchHit>, KnowledgeError> {
        let key = alias_key(&req.query);
        let compact = compact_sku(&req.query);
        if key.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT DISTINCT d.doc_id, d.kind, d.category, d.title, d.summary, d.body, d.status, d.valid_from, d.valid_until, d.scope, d.authority, d.is_mirror
             FROM kb_alias a
             JOIN kb_doc d ON d.doc_id = a.doc_id AND d.version_no = 0
             WHERE d.collection = ?1 AND (a.key = ?2 OR a.key = ?3) AND {}
             ORDER BY d.is_mirror ASC, d.authority DESC, d.doc_id ASC
             LIMIT ?5",
            scope_sql(&spec.scope_policy, req.scope.as_deref(), "?4")
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                spec.id,
                key,
                compact,
                req.scope.as_deref().unwrap_or(""),
                limit as i64
            ],
            map_doc_row,
        )?;
        let mut out = Vec::new();
        for row in rows {
            let r: DocRow = row?;
            if !matches_filters(&r, req) {
                continue;
            }
            out.push(row_to_hit(
                r,
                &spec.id,
                &req.as_of_date,
                100.0,
                "alias_exact",
            ));
        }
        if out.len() > 1 {
            for h in &mut out {
                h.match_kind = "alias_ambiguous".to_owned();
            }
        }
        Ok(out)
    }

    fn fts_hits(
        &self,
        conn: &Connection,
        spec: &CollectionSpec,
        req: &QueryRequest,
        limit: usize,
    ) -> Result<Vec<SearchHit>, KnowledgeError> {
        let grams = ko_grams(&req.query);
        if grams.is_empty() {
            return Ok(Vec::new());
        }
        let fts_query = grams
            .iter()
            .take(60)
            .map(|g| format!("\"{}\"", g.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" OR ");
        let ko_q = korean_only_grams(&req.query);
        let candidate_limit = (limit * 16).max(128) as i64;
        let sql = format!(
            "SELECT d.doc_id, d.kind, d.category, d.title, d.summary, c.text, d.status, d.valid_from, d.valid_until, d.scope, d.authority, d.is_mirror,
                    c.heading, d.alias_text, -bm25(kb_fts, 10.0, 6.0, 3.0, 1.0) AS rank_score
             FROM kb_fts
             JOIN kb_chunk c ON c.cid = kb_fts.rowid
             JOIN kb_doc d ON d.rid = c.rid AND d.version_no = 0
             WHERE kb_fts MATCH ?1 AND d.collection = ?2 AND {}
             ORDER BY rank_score DESC
             LIMIT ?4",
            scope_sql(&spec.scope_policy, req.scope.as_deref(), "?3")
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                fts_query,
                spec.id,
                req.scope.as_deref().unwrap_or(""),
                candidate_limit
            ],
            |r| {
                Ok((
                    map_doc_row(r)?,
                    r.get::<_, String>(12)?,
                    r.get::<_, String>(13)?,
                    r.get::<_, f64>(14)?,
                ))
            },
        )?;

        let mut best: BTreeMap<String, SearchHit> = BTreeMap::new();
        for item in rows {
            let (doc, heading, alias_meta, bm25_score) = item?;
            if !matches_filters(&doc, req) {
                continue;
            }
            let mut score = bm25_score;
            if !ko_q.is_empty() {
                let haystack: BTreeSet<String> = ko_grams(&format!(
                    "{} {} {} {} {}",
                    doc.title, doc.summary, heading, doc.body, alias_meta
                ))
                .into_iter()
                .collect();
                let matched = ko_q.iter().filter(|g| haystack.contains(*g)).count();
                let passes = if ko_q.len() <= 6 {
                    matched * 2 >= ko_q.len()
                } else {
                    let floor = (ko_q.len() / 8).clamp(2, 4);
                    matched >= floor
                };
                if !passes {
                    continue;
                }
                score += (matched as f64 / ko_q.len() as f64) * 15.0;
            }
            let hit = row_to_hit(doc, &spec.id, &req.as_of_date, score, "fts5_bigram");
            match best.get(&hit.doc_id) {
                Some(prev) if prev.score >= hit.score => {}
                _ => {
                    best.insert(hit.doc_id.clone(), hit);
                }
            }
        }
        Ok(best.into_values().collect())
    }

    fn substring_hits(
        &self,
        conn: &Connection,
        spec: &CollectionSpec,
        req: &QueryRequest,
        limit: usize,
    ) -> Result<Vec<SearchHit>, KnowledgeError> {
        let key = alias_key(&req.query);
        if key.chars().count() < 2 {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT DISTINCT d.doc_id, d.kind, d.category, d.title, d.summary, d.body, d.status, d.valid_from, d.valid_until, d.scope, d.authority, d.is_mirror
             FROM kb_alias a
             JOIN kb_doc d ON d.doc_id = a.doc_id AND d.version_no = 0
             WHERE d.collection = ?1 AND instr(a.key, ?2) > 0 AND {}
             ORDER BY d.is_mirror ASC, d.authority DESC, d.doc_id ASC
             LIMIT ?4",
            scope_sql(&spec.scope_policy, req.scope.as_deref(), "?3")
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                spec.id,
                key,
                req.scope.as_deref().unwrap_or(""),
                limit as i64
            ],
            map_doc_row,
        )?;
        let mut out = Vec::new();
        for row in rows {
            let r = row?;
            if !matches_filters(&r, req) {
                continue;
            }
            out.push(row_to_hit(r, &spec.id, &req.as_of_date, 0.5, "substring"));
        }
        Ok(out)
    }
}
