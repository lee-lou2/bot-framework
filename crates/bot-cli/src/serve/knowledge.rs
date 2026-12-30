//! Host adapter compiling profile/agent `knowledge/knowledge.yaml` folders into `bot_knowledge::KnowledgeEngine`s.

use bot_core::{
    id::{AgentId, ProfileId},
    knowledge::{KnowledgeContext, KnowledgePort, KnowledgeReadReq, KnowledgeSearchReq},
    port::Error,
    profile::ProfileCatalog,
};
use bot_knowledge::{KnowledgeEngine, QueryRequest, ResolvedStrategy};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

/// Compiled knowledge engines keyed by `(profile_id, optional_agent_id)`.
pub struct HostKnowledge {
    engines: BTreeMap<(String, Option<String>), Arc<KnowledgeEngine>>,
}

impl HostKnowledge {
    /// Discovers and compiles `knowledge/knowledge.yaml` manifests across all loaded profiles.
    ///
    /// Places read-only SQLite sidecar indexes under `cache_root` so profile source directories stay clean.
    pub fn load(
        profiles_root: &Path,
        cache_root: &Path,
        catalog: &dyn ProfileCatalog,
    ) -> Result<Option<Self>, String> {
        let now = SystemTime::now();
        let mut engines = BTreeMap::new();
        let mut created_cache = false;

        for (profile_id, snapshot) in catalog.active().iter() {
            let today = local_date(now, &snapshot.timezone);
            let profile_dir = profiles_root.join(&profile_id.0);
            let root_kb = profile_dir.join("knowledge");
            if root_kb.join("knowledge.yaml").is_file() {
                if !created_cache {
                    fs::create_dir_all(cache_root).map_err(|e| {
                        format!("knowledge cache dir `{}`: {e}", cache_root.display())
                    })?;
                    created_cache = true;
                }
                let db = cache_root.join(format!("{}.knowledge.index.db", profile_id.0));
                let engine = KnowledgeEngine::from_folder(&root_kb, &db, &today, None)
                    .map_err(|e| format!("profile `{}` knowledge failed: {e}", profile_id.0))?;
                engines.insert((profile_id.0.clone(), None), Arc::new(engine));
            }
            for (agent_id, agent) in &snapshot.agents {
                let agent_kb = profile_dir.join(&agent.dir).join("knowledge");
                if agent_kb.join("knowledge.yaml").is_file() {
                    if !created_cache {
                        fs::create_dir_all(cache_root).map_err(|e| {
                            format!("knowledge cache dir `{}`: {e}", cache_root.display())
                        })?;
                        created_cache = true;
                    }
                    let safe_agent = agent_id.0.replace('/', "_");
                    let db = cache_root
                        .join(format!("{}.{safe_agent}.knowledge.index.db", profile_id.0));
                    let engine = KnowledgeEngine::from_folder(&agent_kb, &db, &today, None)
                        .map_err(|e| {
                            format!(
                                "profile `{}` agent `{}` knowledge failed: {e}",
                                profile_id.0, agent_id.0
                            )
                        })?;
                    engines.insert(
                        (profile_id.0.clone(), Some(agent_id.0.clone())),
                        Arc::new(engine),
                    );
                }
            }
        }
        Ok((!engines.is_empty()).then_some(Self { engines }))
    }

    /// Validates all profile/agent `knowledge/knowledge.yaml` folders offline without writing SQLite sidecars.
    pub fn validate(profiles_root: &Path, catalog: &dyn ProfileCatalog) -> Vec<String> {
        let now = SystemTime::now();
        let mut problems = Vec::new();
        for (profile_id, snapshot) in catalog.active().iter() {
            let today = local_date(now, &snapshot.timezone);
            let profile_dir = profiles_root.join(&profile_id.0);
            let root_kb = profile_dir.join("knowledge");
            if root_kb.join("knowledge.yaml").is_file()
                && let Err(e) = validate_folder(&root_kb, &today)
            {
                problems.push(format!(
                    "{}: knowledge validation failed: {e}",
                    profile_id.0
                ));
            }
            for (agent_id, agent) in &snapshot.agents {
                let agent_kb = profile_dir.join(&agent.dir).join("knowledge");
                if agent_kb.join("knowledge.yaml").is_file()
                    && let Err(e) = validate_folder(&agent_kb, &today)
                {
                    problems.push(format!(
                        "{}: agent {} knowledge validation failed: {e}",
                        profile_id.0, agent_id.0
                    ));
                }
            }
        }
        problems
    }

    fn resolve(&self, profile: &ProfileId, agent: &AgentId) -> Option<&Arc<KnowledgeEngine>> {
        self.engines
            .get(&(profile.0.clone(), Some(agent.0.clone())))
            .or_else(|| self.engines.get(&(profile.0.clone(), None)))
    }
}

fn validate_folder(root: &Path, as_of_date: &str) -> Result<(), bot_knowledge::KnowledgeError> {
    let loaded = bot_knowledge::loader::load_folder(root)?;
    let issues = bot_knowledge::lint::lint_corpus(
        &loaded.manifest,
        &loaded.documents,
        &loaded.load_issues,
        as_of_date,
    );
    bot_knowledge::lint::enforce_boot(&issues)
}

fn local_date(now: SystemTime, zone: &str) -> String {
    let tz: Tz = zone.parse().unwrap_or(chrono_tz::UTC);
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    DateTime::<Utc>::from_timestamp(secs, 0)
        .unwrap_or_default()
        .with_timezone(&tz)
        .format("%Y-%m-%d")
        .to_string()
}

impl KnowledgePort for HostKnowledge {
    fn context_for(
        &self,
        profile: &ProfileId,
        agent: &AgentId,
        scope: Option<&str>,
        as_of_date: &str,
    ) -> Result<Option<KnowledgeContext>, Error> {
        let Some(engine) = self.resolve(profile, agent) else {
            return Ok(None);
        };
        let mut inline_sections = Vec::new();
        let mut trusted_texts = Vec::new();
        let mut searchable = false;

        for spec in &engine.manifest().collections {
            match engine.resolved_strategy(&spec.id) {
                Some(ResolvedStrategy::InlineCached) => {
                    let pack = engine
                        .inline_pack(&spec.id, scope, as_of_date, true)
                        .map_err(map_err)?;
                    if !pack.rendered.trim().is_empty() {
                        trusted_texts.push(pack.rendered.clone());
                        inline_sections.push(pack.rendered);
                    }
                }
                Some(
                    ResolvedStrategy::IndexedGraph
                    | ResolvedStrategy::DecisionTree
                    | ResolvedStrategy::SyncedSource,
                ) => {
                    searchable = true;
                }
                None => {}
            }
        }
        Ok(Some(KnowledgeContext {
            guide: engine.guide().map(str::to_owned),
            inline_sections,
            searchable,
            trusted_texts,
        }))
    }

    fn search(
        &self,
        profile: &ProfileId,
        agent: &AgentId,
        req: KnowledgeSearchReq,
    ) -> Result<String, Error> {
        let engine = self.resolve(profile, agent).ok_or(Error::Unavailable)?;
        let mut q = QueryRequest::new(req.query, req.as_of_date).with_limit(req.limit);
        q.scope = req.scope;
        q.kind = req.kind;
        q.category = req.category;
        let resp = engine.query(&q).map_err(map_err)?;
        serde_json::to_string(&resp).map_err(|_| Error::Unavailable)
    }

    fn read_doc(
        &self,
        profile: &ProfileId,
        agent: &AgentId,
        req: KnowledgeReadReq,
    ) -> Result<Option<String>, Error> {
        let engine = self.resolve(profile, agent).ok_or(Error::Unavailable)?;
        let collections: Vec<&str> = match req.collection.as_deref() {
            Some(c) => vec![c],
            None => engine
                .manifest()
                .collections
                .iter()
                .map(|c| c.id.as_str())
                .collect(),
        };
        for col in collections {
            if let Some(doc) = engine
                .read_doc(col, &req.doc_id, req.scope.as_deref(), &req.as_of_date)
                .map_err(map_err)?
            {
                let json = serde_json::to_string(&doc).map_err(|_| Error::Unavailable)?;
                return Ok(Some(json));
            }
        }
        Ok(None)
    }
}

fn map_err(err: bot_knowledge::KnowledgeError) -> Error {
    match err {
        bot_knowledge::KnowledgeError::ScopeDenied { .. } => Error::Denied,
        bot_knowledge::KnowledgeError::Invalid(_) => Error::Invalid,
        _ => Error::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::{
        id::Revision,
        profile::{Agent, Policy, Snapshot},
    };
    use std::collections::BTreeSet;

    struct OneProfile(BTreeMap<ProfileId, Arc<Snapshot>>);
    impl ProfileCatalog for OneProfile {
        fn active(&self) -> Arc<BTreeMap<ProfileId, Arc<Snapshot>>> {
            Arc::new(self.0.clone())
        }
        fn current(&self, id: &ProfileId) -> Option<Arc<Snapshot>> {
            self.0.get(id).cloned()
        }
        fn lookup(&self, id: &ProfileId, _: &Revision) -> Option<Arc<Snapshot>> {
            self.0.get(id).cloned()
        }
    }

    fn catalog_for(id: &str) -> OneProfile {
        let snap = Snapshot {
            id: ProfileId(id.into()),
            revision: Revision("r1".into()),
            policy_revision: Revision("p1".into()),
            timezone: "Asia/Seoul".into(),
            model: "assistant".into(),
            agents: BTreeMap::from([(
                AgentId("main".into()),
                Agent {
                    dir: "agents/main".into(),
                    description: String::new(),
                    parent: None,
                    model: "assistant".into(),
                    instructions: String::new(),
                    env: BTreeMap::new(),
                    scopes: BTreeSet::new(),
                    builtin: BTreeSet::new(),
                    skills: BTreeMap::new(),
                    knowledge: vec![],
                    memory_seeds: vec![],
                    triggers: vec![],
                    tool_exposure: Default::default(),
                    context: Default::default(),
                    reply_split: false,
                    parallel_reads: false,
                    guard_yaml: None,
                },
            )]),
            bindings: BTreeMap::new(),
            roles: BTreeMap::new(),
            members: BTreeMap::new(),
            features: Default::default(),
            levels: Default::default(),
            member_names: Default::default(),
            super_admins: BTreeSet::new(),
            policy: Policy {
                scopes: BTreeSet::new(),
                agents: BTreeMap::new(),
                approve: BTreeSet::new(),
            },
            secrets: vec![],
            guard_yaml: None,
        };
        OneProfile(BTreeMap::from([(ProfileId(id.into()), Arc::new(snap))]))
    }

    #[test]
    fn loads_inline_and_indexed_collections_with_sidecar_and_scope_enforcement() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        let cache = dir.path().join("cache");
        let kb_dir = profiles.join("shop/knowledge");
        fs::create_dir_all(kb_dir.join("policies")).unwrap();
        fs::create_dir_all(kb_dir.join("catalog")).unwrap();
        fs::write(
            kb_dir.join("GUIDE.md"),
            "Always search catalog before quoting prices.",
        )
        .unwrap();
        fs::write(
            kb_dir.join("knowledge.yaml"),
            r#"version: 1
guide_path: GUIDE.md
collections:
  - id: policies
    path: policies
    strategy: inline_cached
    authority: policy
    scope_policy:
      mode: required
  - id: catalog
    path: catalog
    strategy: indexed_graph
    authority: faq
    scope_policy:
      mode: required
"#,
        )
        .unwrap();
        fs::write(
            kb_dir.join("policies/shipping.md"),
            r#"---
id: policy/shipping
title: Standard Shipping Policy
scope: tenant-a
status: active
---
Standard shipping fee is 3000 KRW.
"#,
        )
        .unwrap();
        fs::write(
            kb_dir.join("catalog/item-a.md"),
            r#"---
id: catalog/item-a
title: Canvas Tote Bag
scope: tenant-a
status: active
---
Price is 29000 KRW.
"#,
        )
        .unwrap();
        fs::write(
            kb_dir.join("catalog/item-b.md"),
            r#"---
id: catalog/item-b
title: Secret Tenant B Item
scope: tenant-b
status: active
---
Price is 99000 KRW.
"#,
        )
        .unwrap();

        let catalog = catalog_for("shop");
        assert!(HostKnowledge::validate(&profiles, &catalog).is_empty());

        let host = HostKnowledge::load(&profiles, &cache, &catalog)
            .unwrap()
            .expect("host knowledge loaded");
        assert!(cache.join("shop.knowledge.index.db").is_file());

        let pid = ProfileId("shop".into());
        let aid = AgentId("main".into());
        let ctx = host
            .context_for(&pid, &aid, Some("tenant-a"), "2026-12-09")
            .unwrap()
            .unwrap();
        assert!(ctx.searchable);
        assert!(ctx.guide.as_deref().unwrap().contains("search catalog"));
        assert!(ctx.inline_sections[0].contains("3000 KRW"));

        // Missing scope on required collection fails closed.
        assert!(matches!(
            host.context_for(&pid, &aid, None, "2026-12-09"),
            Err(Error::Denied)
        ));

        // Scoped search finds tenant-a and never leaks tenant-b.
        let hit_a = host
            .search(
                &pid,
                &aid,
                KnowledgeSearchReq {
                    query: "Canvas Tote".into(),
                    scope: Some("tenant-a".into()),
                    as_of_date: "2026-12-09".into(),
                    kind: None,
                    category: None,
                    limit: 5,
                },
            )
            .unwrap();
        assert!(hit_a.contains("catalog/item-a"));
        assert!(!hit_a.contains("catalog/item-b"));

        let leak_check = host
            .read_doc(
                &pid,
                &aid,
                KnowledgeReadReq {
                    doc_id: "catalog/item-b".into(),
                    collection: Some("catalog".into()),
                    scope: Some("tenant-a".into()),
                    as_of_date: "2026-12-09".into(),
                },
            )
            .unwrap();
        assert!(leak_check.is_none());
    }

    #[test]
    fn pure_inline_collection_leaves_searchable_false() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        let cache = dir.path().join("cache");
        let kb_dir = profiles.join("small/knowledge");
        fs::create_dir_all(kb_dir.join("docs")).unwrap();
        fs::write(
            kb_dir.join("knowledge.yaml"),
            r#"version: 1
collections:
  - id: docs
    path: docs
    strategy: inline_cached
    authority: policy
"#,
        )
        .unwrap();
        fs::write(
            kb_dir.join("docs/hours.md"),
            "---\nid: hours\ntitle: Business Hours\nstatus: active\n---\nOpen 09:00-18:00.\n",
        )
        .unwrap();

        let catalog = catalog_for("small");
        let host = HostKnowledge::load(&profiles, &cache, &catalog)
            .unwrap()
            .unwrap();
        let ctx = host
            .context_for(
                &ProfileId("small".into()),
                &AgentId("main".into()),
                None,
                "2026-12-09",
            )
            .unwrap()
            .unwrap();
        assert!(!ctx.searchable);
        assert!(ctx.inline_sections[0].contains("09:00-18:00"));
    }
}
