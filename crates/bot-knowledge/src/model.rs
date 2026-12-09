//! Domain-neutral data model for declarative knowledge manifests, documents, relations, and query responses.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use thiserror::Error;

/// Default inline-to-indexed threshold in estimated tokens (`chars * 0.95`).
pub const DEFAULT_INLINE_TOKEN_LIMIT: usize = 25_000;
/// Default governing relation traversal depth (1..=2 hops).
pub const DEFAULT_RELATION_HOPS: u8 = 2;

#[derive(Debug, Error)]
pub enum KnowledgeError {
    #[error("io error at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("manifest error: {0}")]
    Manifest(String),
    #[error("yaml parse error at {path}: {message}")]
    Yaml { path: String, message: String },
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("boot rejected due to {count} knowledge lint errors")]
    BootRejected {
        count: usize,
        issues: Vec<LintIssue>,
    },
    #[error("inline pack stale at {as_of}; expired documents: {expired_ids:?}")]
    StaleInlinePack {
        as_of: String,
        expired_ids: Vec<String>,
    },
    #[error("scope denied for collection `{collection}`: {reason}")]
    ScopeDenied { collection: String, reason: String },
    #[error("optimistic lock conflict for `{doc_id}`: expected {expected}, remote {actual}")]
    SyncConflict {
        doc_id: String,
        expected: String,
        actual: String,
    },
    #[error("invalid argument: {0}")]
    Invalid(String),
}

/// Authority precedence for cross-collection conflict resolution (`Canonical > Policy > Faq > Mirror`).
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AuthorityTier {
    Mirror = 1,
    Faq = 2,
    #[default]
    Policy = 3,
    Canonical = 4,
}

impl AuthorityTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mirror => "mirror",
            Self::Faq => "faq",
            Self::Policy => "policy",
            Self::Canonical => "canonical",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mirror" | "reference-mirror" | "reference_mirror" => Some(Self::Mirror),
            "faq" | "qa" => Some(Self::Faq),
            "policy" | "curated" | "playbook" => Some(Self::Policy),
            "canonical" | "source_of_truth" | "sot" => Some(Self::Canonical),
            _ => None,
        }
    }
}

/// Configured retrieval strategy for a knowledge collection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    #[default]
    Auto,
    InlineCached,
    IndexedGraph,
    DecisionTree,
    SyncedSource,
}

/// Concrete resolved strategy after evaluating `Auto` against `inline_token_limit`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedStrategy {
    InlineCached,
    IndexedGraph,
    DecisionTree,
    SyncedSource,
}

/// Behavior when active documents have `valid_until < as_of_date`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpiredPolicy {
    #[default]
    Exclude,
    RejectBoot,
}

/// Scope isolation policy enforced uniformly across all four strategies.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ScopePolicy {
    #[default]
    Unscoped,
    Required {
        #[serde(default = "default_scope_field")]
        field: String,
        #[serde(default)]
        allowed: BTreeSet<String>,
    },
}

fn default_scope_field() -> String {
    "scope".to_owned()
}

fn default_inline_token_limit() -> usize {
    DEFAULT_INLINE_TOKEN_LIMIT
}

fn default_relation_hops() -> u8 {
    DEFAULT_RELATION_HOPS
}

fn default_guide_path() -> String {
    "GUIDE.md".to_owned()
}

/// One collection declared in `knowledge.yaml`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CollectionSpec {
    pub id: String,
    pub path: String,
    #[serde(default)]
    pub strategy: Strategy,
    #[serde(default)]
    pub authority: AuthorityTier,
    #[serde(default)]
    pub scope_policy: ScopePolicy,
    #[serde(default = "default_inline_token_limit")]
    pub inline_token_limit: usize,
    #[serde(default = "default_relation_hops")]
    pub relation_hops: u8,
    #[serde(default)]
    pub on_expired: ExpiredPolicy,
    #[serde(default)]
    pub jsonl_catalogs: Vec<String>,
    #[serde(default)]
    pub tree_nodes_path: Option<String>,
    #[serde(default)]
    pub tree_items_path: Option<String>,
    #[serde(default)]
    pub kind_default: Option<String>,
}

/// Root `knowledge.yaml` manifest governing a knowledge folder.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeManifest {
    pub version: u32,
    #[serde(default = "default_guide_path")]
    pub guide_path: String,
    #[serde(default)]
    pub collections: Vec<CollectionSpec>,
}

/// Typed authored relation edges on a knowledge document.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DocRelations {
    #[serde(default)]
    pub overrides: Vec<String>,
    #[serde(default)]
    pub modifies: Vec<String>,
    #[serde(default)]
    pub modified_by: Vec<String>,
    #[serde(default)]
    pub exceptions: Vec<String>,
    #[serde(default)]
    pub applies_to: Vec<String>,
    #[serde(default)]
    pub related: Vec<String>,
    #[serde(default)]
    pub policy_ref: Vec<String>,
}

/// Historical transaction-time revision of a document (`tx_from`..`tx_to`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DocRevision {
    pub version_no: u32,
    pub tx_from: String,
    pub tx_to: Option<String>,
    pub title: String,
    pub summary: String,
    pub body: String,
    pub status: String,
    pub valid_from: Option<String>,
    pub valid_until: Option<String>,
    #[serde(default)]
    pub relations: DocRelations,
    pub sha256: String,
}

/// External sync provenance and optimistic-lock metadata for `synced_source` documents.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SyncMetadata {
    pub source_system: String,
    pub remote_id: String,
    pub remote_hash: String,
    pub etag: Option<String>,
    pub synced_at: String,
}

/// Compiled knowledge document loaded from Markdown, JSONL, or synced sources.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Document {
    pub id: String,
    pub collection: String,
    pub kind: String,
    pub category: String,
    pub title: String,
    pub summary: String,
    pub body: String,
    pub rel_path: String,
    pub sha256: String,
    pub status: String,
    pub valid_from: Option<String>,
    pub valid_until: Option<String>,
    pub scope: Option<String>,
    pub authority: AuthorityTier,
    pub is_mirror: bool,
    pub aliases: Vec<String>,
    pub sku: Option<String>,
    pub relations: DocRelations,
    pub extra: Value,
    pub revisions: Vec<DocRevision>,
    pub sync: Option<SyncMetadata>,
}

/// Effective validity of a document at a specific calendar date (`YYYY-MM-DD`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidityStatus {
    Active,
    Draft,
    Deprecated,
    Upcoming,
    Expired,
}

impl ValidityStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Draft => "draft",
            Self::Deprecated => "deprecated",
            Self::Upcoming => "upcoming",
            Self::Expired => "expired",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LintSeverity {
    Error,
    Warning,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LintCode {
    InvalidYaml,
    BrokenLinkRef,
    ExpiredLinkRef,
    DuplicateDocId,
    MissingScope,
    InvalidScope,
    CrossCollectionConflict,
    StrategyTransitionCliff,
    ExpiredActiveDoc,
    MissingGuide,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LintIssue {
    pub severity: LintSeverity,
    pub code: LintCode,
    pub collection: String,
    pub doc_id: Option<String>,
    pub path: String,
    pub message: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RelationExcerpt {
    pub rel: String,
    pub target_id: String,
    pub title: String,
    pub hop: u8,
    pub validity: ValidityStatus,
    pub excerpt: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchHit {
    pub doc_id: String,
    pub collection: String,
    pub kind: String,
    pub category: String,
    pub title: String,
    pub summary: String,
    pub snippet: String,
    pub score: f64,
    pub authority: AuthorityTier,
    pub validity: ValidityStatus,
    pub match_kind: String,
    pub scope: Option<String>,
    pub governing: Vec<RelationExcerpt>,
    pub superseded_by: Option<String>,
    pub authority_note: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AbstainReason {
    LowConfidence,
    OracleUnavailable,
    ScopeDenied,
    NoResults,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConflictResolution {
    pub key: String,
    pub winner_id: String,
    pub winner_authority: AuthorityTier,
    pub loser_id: String,
    pub loser_authority: AuthorityTier,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueryRequest {
    pub query: String,
    pub scope: Option<String>,
    pub as_of_date: String,
    pub kind: Option<String>,
    pub category: Option<String>,
    pub collections: Vec<String>,
    pub limit: usize,
    pub relation_hops: Option<u8>,
}

impl QueryRequest {
    pub fn new(query: impl Into<String>, as_of_date: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            scope: None,
            as_of_date: as_of_date.into(),
            kind: None,
            category: None,
            collections: Vec::new(),
            limit: 8,
            relation_hops: None,
        }
    }

    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = Some(scope.into());
        self
    }

    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit.clamp(1, 50);
        self
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueryResponse {
    pub hits: Vec<SearchHit>,
    pub abstained: bool,
    pub abstain_reason: Option<AbstainReason>,
    pub conflicts: Vec<ConflictResolution>,
    pub strategies_used: Vec<(String, ResolvedStrategy)>,
}

/// Result of bi-temporal `read_doc` lookup at `as_of_date`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadDocResult {
    pub doc_id: String,
    pub collection: String,
    pub version_no: u32,
    pub title: String,
    pub summary: String,
    pub body: String,
    pub validity: ValidityStatus,
    pub authority: AuthorityTier,
    pub is_mirror: bool,
    pub coverage_gap: bool,
    pub scope: Option<String>,
    pub governing: Vec<RelationExcerpt>,
    pub related: Vec<RelationExcerpt>,
    pub authority_note: Option<String>,
}
