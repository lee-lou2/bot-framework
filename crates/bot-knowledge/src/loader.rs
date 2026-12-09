//! Declarative folder loader (`knowledge.yaml` + `GUIDE.md`), Markdown/JSONL ingestion, validity, and relation edges.

pub use crate::relations::{MaterializedEdge, governing_rank, inverse_rel, materialize_edges};
use crate::{
    model::*,
    tokens::{compact_sku, sha256_hex},
    yaml::{parse_strict, split_frontmatter},
};
use regex::Regex;
use serde_json::{Map, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};

fn wikilink_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[\[([^\[\]|]+)(?:\|[^\[\]]+)?\]\]").expect("wikilink regex"))
}

fn mdlink_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[[^\]]+\]\((\./[^)\s]+\.md)\)").expect("mdlink regex"))
}

/// Evaluates valid-time status against an inclusive `YYYY-MM-DD` date string.
pub fn doc_validity(
    status: &str,
    valid_from: Option<&str>,
    valid_until: Option<&str>,
    as_of: &str,
) -> ValidityStatus {
    match status.trim().to_ascii_lowercase().as_str() {
        "draft" => return ValidityStatus::Draft,
        "deprecated" => return ValidityStatus::Deprecated,
        _ => {}
    }
    if let Some(from) = valid_from.map(str::trim).filter(|s| !s.is_empty())
        && as_of < from
    {
        return ValidityStatus::Upcoming;
    }
    if let Some(until) = valid_until.map(str::trim).filter(|s| !s.is_empty())
        && as_of > until
    {
        return ValidityStatus::Expired;
    }
    ValidityStatus::Active
}

/// Returns true when a document is classified as a reference mirror.
pub fn is_mirror_doc(authority: AuthorityTier, category: &str, doc_id: &str) -> bool {
    if authority == AuthorityTier::Mirror {
        return true;
    }
    let cat = category.trim().to_ascii_lowercase();
    matches!(
        cat.as_str(),
        "mirror" | "reference-mirror" | "reference_mirror"
    ) || doc_id.starts_with("policy:mirror-")
}

/// Validates whether `doc_scope` is accessible to a caller with `query_scope` under `policy`.
pub fn scope_allows(
    policy: &ScopePolicy,
    doc_scope: Option<&str>,
    query_scope: Option<&str>,
) -> bool {
    match policy {
        ScopePolicy::Unscoped => match (doc_scope, query_scope) {
            (None, _) => true,
            (Some(d), Some(q)) => d == q,
            (Some(_), None) => false,
        },
        ScopePolicy::Required { allowed, .. } => {
            let Some(q) = query_scope.map(str::trim).filter(|s| !s.is_empty()) else {
                return false;
            };
            if !allowed.is_empty() && !allowed.contains(q) {
                return false;
            }
            doc_scope.map(str::trim) == Some(q)
        }
    }
}

/// Checks whether a caller query scope is permitted to query a collection at all.
pub fn validate_query_scope(
    spec: &CollectionSpec,
    query_scope: Option<&str>,
) -> Result<(), KnowledgeError> {
    if let ScopePolicy::Required { allowed, .. } = &spec.scope_policy {
        let Some(q) = query_scope.map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(KnowledgeError::ScopeDenied {
                collection: spec.id.clone(),
                reason: "scope_required".to_owned(),
            });
        };
        if !allowed.is_empty() && !allowed.contains(q) {
            return Err(KnowledgeError::ScopeDenied {
                collection: spec.id.clone(),
                reason: format!("scope_not_allowed:{q}"),
            });
        }
    }
    Ok(())
}

/// Loaded knowledge folder payload ready for linting and strategy compilation.
#[derive(Clone, Debug)]
pub struct LoadedFolder {
    pub root: PathBuf,
    pub manifest: KnowledgeManifest,
    pub guide: Option<String>,
    pub documents: Vec<Document>,
    pub load_issues: Vec<LintIssue>,
}

/// Loads `knowledge.yaml`, optional `GUIDE.md`, and all collection Markdown/JSONL documents.
pub fn load_folder(root: &Path) -> Result<LoadedFolder, KnowledgeError> {
    let manifest_path = root.join("knowledge.yaml");
    let raw = fs::read_to_string(&manifest_path).map_err(|source| KnowledgeError::Io {
        path: manifest_path.display().to_string(),
        source,
    })?;
    let val = parse_strict("knowledge.yaml", &raw)?;
    let manifest: KnowledgeManifest =
        serde_json::from_value(val).map_err(|e| KnowledgeError::Manifest(e.to_string()))?;
    if manifest.version != 1 {
        return Err(KnowledgeError::Manifest(format!(
            "unsupported manifest version {}",
            manifest.version
        )));
    }
    let mut load_issues = Vec::new();
    let guide_path = root.join(&manifest.guide_path);
    let guide = match fs::read_to_string(&guide_path) {
        Ok(text) => Some(text),
        Err(_) => {
            load_issues.push(LintIssue {
                severity: LintSeverity::Warning,
                code: LintCode::MissingGuide,
                collection: String::new(),
                doc_id: None,
                path: manifest.guide_path.clone(),
                message: format!("guide file `{}` is missing", manifest.guide_path),
            });
            None
        }
    };

    let mut documents = Vec::new();
    for spec in &manifest.collections {
        let base = root.join(&spec.path);
        let mut md_files = Vec::new();
        if base.is_file() {
            md_files.push(base.clone());
        } else if base.is_dir() {
            collect_md(&base, &mut md_files)?;
        }
        md_files.sort();

        let mut coll_docs = Vec::new();
        for file in md_files {
            if file.file_name().and_then(|n| n.to_str()) == Some("GUIDE.md") {
                continue;
            }
            let rel = file
                .strip_prefix(root)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            let text = fs::read_to_string(&file).map_err(|source| KnowledgeError::Io {
                path: rel.clone(),
                source,
            })?;
            let doc = parse_markdown_doc(spec, &rel, &text, &mut load_issues);
            coll_docs.push(doc);
        }

        for jsonl_rel in &spec.jsonl_catalogs {
            let jsonl_path = root.join(jsonl_rel);
            if jsonl_path.is_file() {
                let raw_jsonl =
                    fs::read_to_string(&jsonl_path).map_err(|source| KnowledgeError::Io {
                        path: jsonl_rel.clone(),
                        source,
                    })?;
                merge_jsonl_catalog(
                    spec,
                    jsonl_rel,
                    &raw_jsonl,
                    &mut coll_docs,
                    &mut load_issues,
                );
            }
        }
        documents.extend(coll_docs);
    }

    Ok(LoadedFolder {
        root: root.to_path_buf(),
        manifest,
        guide,
        documents,
        load_issues,
    })
}

fn collect_md(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), KnowledgeError> {
    let entries = fs::read_dir(dir).map_err(|source| KnowledgeError::Io {
        path: dir.display().to_string(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| KnowledgeError::Io {
            path: dir.display().to_string(),
            source,
        })?;
        let path = entry.path();
        if path.is_dir() {
            collect_md(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(path);
        }
    }
    Ok(())
}

/// Parses one Markdown file with YAML frontmatter into a `Document`.
pub fn parse_markdown_doc(
    spec: &CollectionSpec,
    rel_path: &str,
    raw: &str,
    issues: &mut Vec<LintIssue>,
) -> Document {
    let digest = sha256_hex(raw.as_bytes());
    let stem = Path::new(rel_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("doc");

    let (meta, body) = match split_frontmatter(rel_path, raw) {
        Ok(split) => match split.yaml {
            Some(y) if !y.trim().is_empty() => match parse_strict(rel_path, y) {
                Ok(Value::Object(map)) => (map, split.body.trim().to_owned()),
                Ok(_) => {
                    issues.push(LintIssue {
                        severity: LintSeverity::Error,
                        code: LintCode::InvalidYaml,
                        collection: spec.id.clone(),
                        doc_id: None,
                        path: rel_path.to_owned(),
                        message: "frontmatter root must be a YAML mapping".to_owned(),
                    });
                    (Map::new(), split.body.trim().to_owned())
                }
                Err(err) => {
                    issues.push(LintIssue {
                        severity: LintSeverity::Error,
                        code: LintCode::InvalidYaml,
                        collection: spec.id.clone(),
                        doc_id: None,
                        path: rel_path.to_owned(),
                        message: err.to_string(),
                    });
                    (Map::new(), split.body.trim().to_owned())
                }
            },
            _ => (Map::new(), split.body.trim().to_owned()),
        },
        Err(err) => {
            issues.push(LintIssue {
                severity: LintSeverity::Error,
                code: LintCode::InvalidYaml,
                collection: spec.id.clone(),
                doc_id: None,
                path: rel_path.to_owned(),
                message: err.to_string(),
            });
            (Map::new(), raw.trim().to_owned())
        }
    };

    let kind = str_field(&meta, "kind")
        .or_else(|| spec.kind_default.clone())
        .unwrap_or_else(|| infer_kind(rel_path));
    let raw_id = str_field(&meta, "id")
        .or_else(|| str_field(&meta, "slug"))
        .unwrap_or_else(|| stem.to_owned());
    let id = if raw_id.contains(':') {
        raw_id
    } else {
        format!("{kind}:{raw_id}")
    };
    let title = str_field(&meta, "title")
        .or_else(|| str_field(&meta, "name"))
        .or_else(|| first_heading(&body))
        .unwrap_or_else(|| stem.to_owned());
    let category = str_field(&meta, "category").unwrap_or_else(|| "general".to_owned());
    let summary = str_field(&meta, "summary")
        .or_else(|| str_field(&meta, "when_summary"))
        .unwrap_or_default();
    let status = str_field(&meta, "status").unwrap_or_else(|| "active".to_owned());
    let valid_from = str_field(&meta, "valid_from");
    let valid_until = str_field(&meta, "valid_until");
    let scope_key = match &spec.scope_policy {
        ScopePolicy::Required { field, .. } => field.as_str(),
        ScopePolicy::Unscoped => "scope",
    };
    let scope = str_field(&meta, scope_key).or_else(|| str_field(&meta, "scope"));
    let sku = str_field(&meta, "sku");
    let authority = str_field(&meta, "authority")
        .and_then(|s| AuthorityTier::parse(&s))
        .unwrap_or(spec.authority);
    let is_mirror = is_mirror_doc(authority, &category, &id);
    let authority = if is_mirror {
        AuthorityTier::Mirror
    } else {
        authority
    };

    let mut aliases = str_list(&meta, "aliases");
    aliases.extend(str_list(&meta, "keywords"));
    let mut relations = parse_relations(&meta);
    for key in [
        "shipping_policy",
        "return_policy",
        "default_shipping_policy",
        "default_return_policy",
    ] {
        if let Some(target) = str_field(&meta, key) {
            relations.policy_ref.push(target);
        }
    }
    extract_body_links(&body, &mut relations);

    Document {
        id,
        collection: spec.id.clone(),
        kind,
        category,
        title,
        summary,
        body,
        rel_path: rel_path.to_owned(),
        sha256: digest,
        status,
        valid_from,
        valid_until,
        scope,
        authority,
        is_mirror,
        aliases,
        sku,
        relations,
        extra: Value::Object(meta),
        revisions: Vec::new(),
        sync: None,
    }
}

fn merge_jsonl_catalog(
    spec: &CollectionSpec,
    rel_path: &str,
    raw: &str,
    docs: &mut Vec<Document>,
    issues: &mut Vec<LintIssue>,
) {
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
            issues.push(LintIssue {
                severity: LintSeverity::Error,
                code: LintCode::InvalidYaml,
                collection: spec.id.clone(),
                doc_id: None,
                path: format!("{rel_path}:{}", idx + 1),
                message: "invalid JSONL catalog record".to_owned(),
            });
            continue;
        };
        let kind = spec
            .kind_default
            .clone()
            .unwrap_or_else(|| "product".to_owned());
        let raw_id = str_field(&map, "id")
            .or_else(|| str_field(&map, "sku"))
            .unwrap_or_else(|| format!("row-{}", idx + 1));
        let doc_id = if raw_id.contains(':') {
            raw_id.clone()
        } else {
            format!("{kind}:{raw_id}")
        };
        let sku = str_field(&map, "sku").or_else(|| Some(raw_id.clone()));
        let sku_norm = sku.as_deref().map(compact_sku);

        if let Some(existing) = docs.iter_mut().find(|d| {
            d.id == doc_id
                || sku_norm
                    .as_deref()
                    .is_some_and(|s| d.sku.as_deref().map(compact_sku).as_deref() == Some(s))
        }) {
            existing.aliases.extend(str_list(&map, "aliases"));
            if existing.sku.is_none() {
                existing.sku = sku;
            }
            if let Some(s) = str_field(&map, "summary")
                && existing.summary.is_empty()
            {
                existing.summary = s;
            }
            continue;
        }
        let title = str_field(&map, "name")
            .or_else(|| str_field(&map, "title"))
            .unwrap_or_else(|| doc_id.clone());
        let summary = str_field(&map, "summary").unwrap_or_default();
        let body = serde_json::to_string_pretty(&Value::Object(map.clone())).unwrap_or_default();
        let category = str_field(&map, "category").unwrap_or_else(|| "general".to_owned());
        let scope = str_field(&map, "scope");
        docs.push(Document {
            id: doc_id.clone(),
            collection: spec.id.clone(),
            kind,
            category: category.clone(),
            title,
            summary,
            body,
            rel_path: format!("{rel_path}:{}", idx + 1),
            sha256: sha256_hex(trimmed.as_bytes()),
            status: str_field(&map, "status").unwrap_or_else(|| "active".to_owned()),
            valid_from: str_field(&map, "valid_from"),
            valid_until: str_field(&map, "valid_until"),
            scope,
            authority: spec.authority,
            is_mirror: is_mirror_doc(spec.authority, &category, &doc_id),
            aliases: str_list(&map, "aliases"),
            sku,
            relations: parse_relations(&map),
            extra: Value::Object(map),
            revisions: Vec::new(),
            sync: None,
        });
    }
}

fn infer_kind(rel_path: &str) -> String {
    let lower = rel_path.to_ascii_lowercase();
    if lower.contains("polic") {
        "policy".to_owned()
    } else if lower.contains("product") {
        "product".to_owned()
    } else if lower.contains("playbook") {
        "playbook".to_owned()
    } else if lower.contains("guide") {
        "guide".to_owned()
    } else {
        "doc".to_owned()
    }
}

fn first_heading(body: &str) -> Option<String> {
    body.lines()
        .find_map(|l| l.trim().strip_prefix("# ").map(|h| h.trim().to_owned()))
        .filter(|h| !h.is_empty())
}

fn str_field(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn str_list(map: &Map<String, Value>, key: &str) -> Vec<String> {
    match map.get(key) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(Value::String(s)) if !s.trim().is_empty() => vec![s.trim().to_owned()],
        _ => Vec::new(),
    }
}

fn parse_relations(map: &Map<String, Value>) -> DocRelations {
    let Some(Value::Object(rel)) = map.get("relations") else {
        return DocRelations::default();
    };
    DocRelations {
        overrides: str_list(rel, "overrides"),
        modifies: str_list(rel, "modifies"),
        modified_by: str_list(rel, "modified_by"),
        exceptions: str_list(rel, "exceptions"),
        applies_to: str_list(rel, "applies_to"),
        related: str_list(rel, "related"),
        policy_ref: str_list(rel, "policy_ref"),
    }
}

fn extract_body_links(body: &str, relations: &mut DocRelations) {
    for cap in wikilink_re().captures_iter(body) {
        if let Some(m) = cap.get(1) {
            let t = m.as_str().trim();
            if !t.is_empty() {
                relations.related.push(t.to_owned());
            }
        }
    }
    for cap in mdlink_re().captures_iter(body) {
        if let Some(m) = cap.get(1) {
            let stem = Path::new(m.as_str())
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .trim();
            if !stem.is_empty() {
                relations.related.push(stem.to_owned());
            }
        }
    }
}
