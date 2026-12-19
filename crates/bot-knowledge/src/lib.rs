//! Declarative folder-and-guide knowledge kernel supporting inline cached, indexed graph, decision-tree, and synced-source retrieval.

pub mod engine;
pub mod index;
pub mod inline;
pub mod lint;
pub mod loader;
pub mod model;
pub mod relations;
pub mod reload;
pub mod sync;
pub mod tokens;
pub mod tree;
pub mod yaml;

pub use engine::KnowledgeEngine;
pub use index::KnowledgeIndex;
pub use inline::InlinePack;
pub use model::{
    AbstainReason, AuthorityTier, CollectionSpec, ConflictResolution, DocRelations, DocRevision,
    Document, ExpiredPolicy, KnowledgeError, KnowledgeManifest, LintCode, LintIssue, LintSeverity,
    QueryRequest, QueryResponse, ReadDocResult, RelationExcerpt, ResolvedStrategy, ScopePolicy,
    SearchHit, Strategy, SyncMetadata, ValidityStatus,
};
pub use reload::{FolderFingerprint, KnowledgeSnapshot, ReloadOutcome, ReloadableKnowledge};
pub use sync::{RemoteRecord, SyncDiff, SyncEntry, SyncState};
pub use tree::{
    ChoiceOutcome, DecisionOracle, DecisionTreeCorpus, ItemScore, OracleError, TreeItem, TreeNode,
    TreeSearchResult,
};

#[cfg(test)]
mod reload_tests;
#[cfg(test)]
mod tests;
