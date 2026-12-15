//! Logical IDs (stable across retries), ownership generations, and claim epochs.
macro_rules! identifiers {
    ($($name:ident),+ $(,)?) => {
        $(
            #[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
            pub struct $name(pub String);
        )+
    };
}

identifiers!(
    ProfileId,
    AgentId,
    PrincipalId,
    BindingId,
    RequestId,
    RunId,
    CallId,
    ToolId,
    EffectId,
    HoldId,
    ApprovalId,
    Revision,
    MemoryId,
    ScheduleId,
);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Generation(pub u64);

/// Monotonic per-run fence issued on every claim, including normal wake-up.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClaimEpoch(pub u64);

impl AgentId {
    /// Final segment of a lineage path (e.g. `research` for `main/research`).
    pub fn leaf(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }

    /// Direct parent path (e.g. `Some("main")` for `main/research`, `None` for `main`).
    pub fn parent(&self) -> Option<Self> {
        self.0.rsplit_once('/').map(|(p, _)| Self(p.to_owned()))
    }

    /// Inclusive ancestor prefixes from root to self (e.g. `["main", "main/research"]`).
    pub fn lineage(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut end = 0;
        for part in self.0.split('/') {
            end += part.len() + usize::from(end > 0);
            out.push(self.0[..end].to_owned());
        }
        out
    }

    /// Returns true if `self` is a direct child path of `parent` (e.g. `main/research` of `main`).
    pub fn is_direct_child_of(&self, parent: &Self) -> bool {
        self.0
            .strip_prefix(&parent.0)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|name| !name.is_empty() && !name.contains('/'))
    }
}

impl CallId {
    /// Identifies a CLI tool slot by the turn's first session record sequence and position.
    pub fn cli(turn: u64, slot: u32) -> Self {
        Self(format!("cli-{turn}-{slot}"))
    }
}

impl ToolId {
    /// Maps `skill.tool` to its reversible model-relay MCP name.
    pub fn mcp_name(&self) -> String {
        self.0.replacen('.', "_", 1)
    }

    pub fn from_mcp_name(name: &str) -> Option<Self> {
        let (skill, tool) = name.split_once('_')?;
        (is_name(skill) && is_name(tool)).then(|| Self(format!("{skill}.{tool}")))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Attempt {
    pub profile: ProfileId,
    pub run: RunId,
    pub generation: Generation,
    /// None is identity-only (approval, UI, trace); it cannot authorize worker operations.
    pub claim: Option<ClaimEpoch>,
}

/// Valid single-segment ASCII kebab-case identifier (<= 63 bytes).
pub fn is_name(name: &str) -> bool {
    matches!(name.as_bytes().first(), Some(b'a'..=b'z'))
        && name.len() <= 63
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// Single-segment vault-relative name; forbids separators, paths, and arbitrary namespaces.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SecretName(String);

impl SecretName {
    pub fn parse(name: &str) -> Option<Self> {
        is_name(name).then(|| Self(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Attempt {
    pub fn same_generation(&self, other: &Self) -> bool {
        self.profile == other.profile
            && self.run == other.run
            && self.generation == other.generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_id_lineage_helpers() {
        let root = AgentId("main".into());
        let child = AgentId("main/research".into());
        let grand = AgentId("main/research/deep".into());
        assert_eq!(root.leaf(), "main");
        assert_eq!(root.parent(), None);
        assert_eq!(root.lineage(), vec!["main"]);
        assert_eq!(child.leaf(), "research");
        assert_eq!(child.parent(), Some(root.clone()));
        assert_eq!(child.lineage(), vec!["main", "main/research"]);
        assert_eq!(grand.leaf(), "deep");
        assert_eq!(grand.parent(), Some(child.clone()));
        assert_eq!(
            grand.lineage(),
            vec!["main", "main/research", "main/research/deep"]
        );
        assert!(child.is_direct_child_of(&root));
        assert!(grand.is_direct_child_of(&child));
        assert!(!grand.is_direct_child_of(&root));
        assert!(!root.is_direct_child_of(&root));
        assert!(!AgentId("main/".into()).is_direct_child_of(&root));
        assert!(!AgentId("main2/research".into()).is_direct_child_of(&root));
    }

    #[test]
    fn skill_tools_have_one_reversible_relay_name() {
        for id in ["my-skill.do-it", "memory.share", "a.b-2"] {
            let tool = ToolId(id.into());
            assert_eq!(ToolId::from_mcp_name(&tool.mcp_name()), Some(tool));
        }
        for name in [
            "delegate",
            "a_b_c",
            "a.b_c",
            "_read",
            "a_b--c",
            "mcp__other__a_b",
        ] {
            assert!(ToolId::from_mcp_name(name).is_none(), "{name}");
        }
    }
}
