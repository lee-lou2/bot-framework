//! Strategy 2 (`indexed_graph`): atomic read-only SQLite sidecar (`knowledge.index.db`) builder and handle.

mod graph;
mod query;

use crate::{
    loader::materialize_edges,
    model::*,
    tokens::{alias_key, compact_sku, ko_grams, split_chunks},
};
use rusqlite::{Connection, OpenFlags, params};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

const SCHEMA_SQL: &str = r#"
PRAGMA user_version = 3;
CREATE TABLE kb_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE kb_doc (
    rid INTEGER PRIMARY KEY,
    doc_id TEXT NOT NULL,
    collection TEXT NOT NULL,
    kind TEXT NOT NULL,
    version_no INTEGER NOT NULL,
    tx_from TEXT NOT NULL,
    tx_to TEXT,
    status TEXT NOT NULL,
    valid_from TEXT,
    valid_until TEXT,
    scope TEXT,
    authority INTEGER NOT NULL,
    is_mirror INTEGER NOT NULL,
    category TEXT NOT NULL,
    title TEXT NOT NULL,
    summary TEXT NOT NULL,
    sku TEXT,
    alias_text TEXT NOT NULL DEFAULT '',
    body TEXT NOT NULL,
    rel_path TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    UNIQUE(doc_id, version_no)
);
CREATE INDEX kb_doc_scope_col ON kb_doc(collection, scope, version_no);
CREATE INDEX kb_doc_time ON kb_doc(doc_id, tx_from);
CREATE TABLE kb_alias (
    key TEXT NOT NULL,
    doc_id TEXT NOT NULL,
    source TEXT NOT NULL,
    PRIMARY KEY(key, doc_id, source)
);
CREATE INDEX kb_alias_key ON kb_alias(key);
CREATE TABLE kb_edge (
    src TEXT NOT NULL,
    rel TEXT NOT NULL,
    dst TEXT NOT NULL,
    origin TEXT NOT NULL,
    PRIMARY KEY(src, rel, dst)
);
CREATE INDEX kb_edge_dst ON kb_edge(dst, rel);
CREATE TABLE kb_chunk (
    cid INTEGER PRIMARY KEY,
    rid INTEGER NOT NULL REFERENCES kb_doc(rid),
    ord INTEGER NOT NULL,
    heading TEXT NOT NULL,
    text TEXT NOT NULL
);
CREATE INDEX kb_chunk_doc ON kb_chunk(rid, ord);
CREATE VIRTUAL TABLE kb_fts USING fts5(
    title,
    aliases,
    heading,
    grams,
    content='',
    tokenize='unicode61 remove_diacritics 0'
);
CREATE TABLE kb_lint (
    seq INTEGER PRIMARY KEY,
    severity TEXT NOT NULL,
    code TEXT NOT NULL,
    collection TEXT NOT NULL,
    doc_id TEXT,
    path TEXT NOT NULL,
    message TEXT NOT NULL
);
"#;

const CHUNK_CHARS: usize = 1200;

/// Handle to a compiled, read-only `knowledge.index.db` SQLite sidecar.
#[derive(Clone, Debug)]
pub struct KnowledgeIndex {
    path: PathBuf,
}

impl KnowledgeIndex {
    /// Atomically builds a fresh `knowledge.index.db` via temp file + `PRAGMA quick_check` + rename.
    pub fn build_atomic(
        target_path: &Path,
        docs: &[Document],
        lint: &[LintIssue],
        built_at: &str,
    ) -> Result<Self, KnowledgeError> {
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent).map_err(|source| KnowledgeError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
        let tmp_path = target_path.with_extension(format!("tmp.{}.db", std::process::id()));
        let _ = fs::remove_file(&tmp_path);

        let mut conn = Connection::open(&tmp_path)?;
        conn.execute_batch("PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF;")?;
        conn.execute_batch(SCHEMA_SQL)?;

        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO kb_meta(key, value) VALUES ('built_at', ?1), ('doc_count', ?2)",
            params![built_at, docs.len().to_string()],
        )?;

        let mut next_rid: i64 = 0;
        let mut next_cid: i64 = 0;

        for doc in docs {
            next_rid += 1;
            let current_rid = next_rid;
            let current_tx_from = doc
                .revisions
                .iter()
                .filter_map(|r| r.tx_to.as_deref())
                .max()
                .unwrap_or("1970-01-01T00:00:00Z");

            let mut alias_rows: BTreeSet<(String, &'static str)> = BTreeSet::new();
            let mut fts_alias_parts: Vec<String> = Vec::new();
            alias_rows.insert((alias_key(&doc.id), "id"));
            if let Some((_, bare)) = doc.id.split_once(':') {
                alias_rows.insert((alias_key(bare), "bare_id"));
                fts_alias_parts.push(bare.to_owned());
            }
            if let Some(sku) = &doc.sku {
                alias_rows.insert((alias_key(sku), "sku"));
                alias_rows.insert((compact_sku(sku), "sku_compact"));
                fts_alias_parts.push(sku.clone());
            }
            for alias in &doc.aliases {
                alias_rows.insert((alias_key(alias), "alias"));
                fts_alias_parts.push(alias.clone());
            }
            alias_rows.insert((alias_key(&doc.title), "title"));
            let alias_text = fts_alias_parts.join(" ");

            tx.execute(
                "INSERT INTO kb_doc (rid, doc_id, collection, kind, version_no, tx_from, tx_to, status, valid_from, valid_until, scope, authority, is_mirror, category, title, summary, sku, alias_text, body, rel_path, sha256)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, NULL, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
                params![
                    current_rid,
                    doc.id,
                    doc.collection,
                    doc.kind,
                    current_tx_from,
                    doc.status,
                    doc.valid_from,
                    doc.valid_until,
                    doc.scope,
                    doc.authority as i64,
                    i64::from(doc.is_mirror),
                    doc.category,
                    doc.title,
                    doc.summary,
                    doc.sku,
                    alias_text,
                    doc.body,
                    doc.rel_path,
                    doc.sha256,
                ],
            )?;

            for (k, src) in alias_rows {
                if !k.is_empty() {
                    tx.execute(
                        "INSERT OR IGNORE INTO kb_alias(key, doc_id, source) VALUES (?1, ?2, ?3)",
                        params![k, doc.id, src],
                    )?;
                }
            }

            let title_grams = ko_grams(&doc.title).join(" ");
            let alias_grams = ko_grams(&alias_text).join(" ");
            for (ord, (heading, text)) in
                split_chunks(&doc.body, CHUNK_CHARS).into_iter().enumerate()
            {
                next_cid += 1;
                tx.execute(
                    "INSERT INTO kb_chunk(cid, rid, ord, heading, text) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![next_cid, current_rid, ord as i64, heading, text],
                )?;
                let heading_grams = ko_grams(&heading).join(" ");
                let body_grams = ko_grams(&format!("{}\n{}", doc.summary, text)).join(" ");
                tx.execute(
                    "INSERT INTO kb_fts(rowid, title, aliases, heading, grams) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![next_cid, title_grams, alias_grams, heading_grams, body_grams],
                )?;
            }

            for rev in &doc.revisions {
                next_rid += 1;
                let ver = rev.version_no.max(1);
                tx.execute(
                    "INSERT INTO kb_doc (rid, doc_id, collection, kind, version_no, tx_from, tx_to, status, valid_from, valid_until, scope, authority, is_mirror, category, title, summary, sku, body, rel_path, sha256)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
                    params![
                        next_rid,
                        doc.id,
                        doc.collection,
                        doc.kind,
                        ver,
                        rev.tx_from,
                        rev.tx_to,
                        rev.status,
                        rev.valid_from,
                        rev.valid_until,
                        doc.scope,
                        doc.authority as i64,
                        i64::from(doc.is_mirror),
                        doc.category,
                        rev.title,
                        rev.summary,
                        doc.sku,
                        rev.body,
                        doc.rel_path,
                        rev.sha256,
                    ],
                )?;
            }
        }

        for edge in materialize_edges(docs) {
            tx.execute(
                "INSERT OR IGNORE INTO kb_edge(src, rel, dst, origin) VALUES (?1, ?2, ?3, ?4)",
                params![edge.src, edge.rel, edge.dst, edge.origin],
            )?;
        }

        for (seq, issue) in lint.iter().enumerate() {
            tx.execute(
                "INSERT INTO kb_lint(seq, severity, code, collection, doc_id, path, message) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    seq as i64,
                    format!("{:?}", issue.severity),
                    format!("{:?}", issue.code),
                    issue.collection,
                    issue.doc_id,
                    issue.path,
                    issue.message,
                ],
            )?;
        }

        tx.commit()?;
        let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if check != "ok" {
            let _ = fs::remove_file(&tmp_path);
            return Err(KnowledgeError::Invalid(format!(
                "sqlite quick_check failed: {check}"
            )));
        }
        drop(conn);
        fs::rename(&tmp_path, target_path).map_err(|source| KnowledgeError::Io {
            path: target_path.display().to_string(),
            source,
        })?;
        Ok(Self {
            path: target_path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn open_ro(&self) -> Result<Connection, KnowledgeError> {
        Ok(Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?)
    }
}
