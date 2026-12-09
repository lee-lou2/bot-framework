//! Port trait bridging declarative folder-and-guide knowledge engines into worker context assembly and broker tools.

use crate::{
    id::{AgentId, ProfileId},
    port::Error,
};
use serde::{Deserialize, Serialize};

/// Prompt-ready static knowledge snapshot compiled for one `(profile, agent, scope, as_of_date)`.
#[derive(Clone, Debug, Default)]
pub struct KnowledgeContext {
    /// Human+model structural guide (`GUIDE.md`), if present.
    pub guide: Option<String>,
    /// Pre-compiled prompt-cached inline knowledge sections (active & scope-filtered only).
    pub inline_sections: Vec<String>,
    /// True when the profile exposes searchable indexed/tree/synced collections via `knowledge.search`/`knowledge.read`.
    pub searchable: bool,
    /// Trusted document bodies embedded in `inline_sections` for L1 fact grounding.
    pub trusted_texts: Vec<String>,
}

/// Request arguments for built-in `knowledge.search`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KnowledgeSearchReq {
    pub query: String,
    pub scope: Option<String>,
    pub as_of_date: String,
    pub kind: Option<String>,
    pub category: Option<String>,
    pub limit: usize,
}

/// Request arguments for built-in `knowledge.read`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KnowledgeReadReq {
    pub doc_id: String,
    pub collection: Option<String>,
    pub scope: Option<String>,
    pub as_of_date: String,
}

/// Read-only port implemented by host adapters (e.g. `bot-knowledge` in `bot-cli`) without middle-crate coupling.
pub trait KnowledgePort: Send + Sync {
    /// Returns prompt-ready `GUIDE.md` + inline packs for `(profile, agent)` at `as_of_date`, or `None` if unconfigured.
    fn context_for(
        &self,
        profile: &ProfileId,
        agent: &AgentId,
        scope: Option<&str>,
        as_of_date: &str,
    ) -> Result<Option<KnowledgeContext>, Error>;

    /// Executes a scope-isolated knowledge search and returns structured JSON payload for the model.
    fn search(
        &self,
        profile: &ProfileId,
        agent: &AgentId,
        req: KnowledgeSearchReq,
    ) -> Result<String, Error>;

    /// Executes a bi-temporal document read and returns structured JSON payload (or `None` if not found/unauthorized).
    fn read_doc(
        &self,
        profile: &ProfileId,
        agent: &AgentId,
        req: KnowledgeReadReq,
    ) -> Result<Option<String>, Error>;
}
