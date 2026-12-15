//! Flat v2 agent topology resolution: validates `parent` references, cycles, depth, and assigns path `AgentId`s.
use crate::{
    hint,
    issue::Issues,
    limits::Limits,
    model::{Built, ProfileVersion},
    parse::ParsedAgent,
};
use bot_core::id::AgentId;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct Node {
    pub leaf: String,
    pub dir: String,
    pub parent_name: Option<String>,
    pub id: AgentId,
    pub parent: Option<AgentId>,
}

/// Resolves v2 `parent:` declarations into path `AgentId`s and sorts agents parent-before-child.
pub(crate) fn link(agents: &mut Vec<ParsedAgent>, limits: &Limits, issues: &mut Issues) {
    let mut nodes: Vec<Node> = agents
        .iter()
        .map(|a| Node {
            leaf: a.id.0.clone(),
            dir: a.dir.clone(),
            parent_name: a.parent_name.clone(),
            id: a.id.clone(),
            parent: None,
        })
        .collect();
    let keep = resolve_nodes(&mut nodes, limits, issues);
    let mut kept = Vec::with_capacity(agents.len());
    for ((mut agent, node), ok) in agents.drain(..).zip(nodes).zip(keep) {
        if ok {
            agent.id = node.id;
            agent.parent = node.parent;
            kept.push(agent);
        }
    }
    kept.sort_by(|a, b| a.id.0.split('/').cmp(b.id.0.split('/')));
    *agents = kept;
}

/// Shared v2 topology resolver used by both full builds (`link`) and lightweight indexing (`locate::index`).
pub(crate) fn resolve_nodes(nodes: &mut [Node], limits: &Limits, issues: &mut Issues) -> Vec<bool> {
    let by_name: BTreeMap<String, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.leaf.clone(), i))
        .collect();
    let mut broken = vec![false; nodes.len()];

    for (i, node) in nodes.iter().enumerate() {
        let Some(parent) = node.parent_name.as_deref() else {
            continue;
        };
        if !by_name.contains_key(parent) {
            let suggestion = hint::nearest(parent, by_name.keys().map(String::as_str))
                .map(|m| format!(" (did you mean `{m}`?)"))
                .unwrap_or_default();
            issues.error_at(
                "unknown-parent",
                &format!("{}/AGENT.md", node.dir),
                "front matter /parent",
                format!("Parent agent `{parent}` does not exist under `agents/`{suggestion}"),
            );
            broken[i] = true;
        }
    }

    let mut reported_cycles: BTreeSet<String> = BTreeSet::new();
    for start in 0..nodes.len() {
        if broken[start] {
            continue;
        }
        let mut walk: Vec<usize> = Vec::new();
        let mut cur = start;
        loop {
            if let Some(pos) = walk.iter().position(|&idx| idx == cur) {
                let cycle = &walk[pos..];
                let min_pos = cycle
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, idx)| nodes[**idx].leaf.as_str())
                    .map_or(0, |(idx, _)| idx);
                let anchor = cycle[min_pos];
                if reported_cycles.insert(nodes[anchor].leaf.clone()) {
                    // Display parent edges forward (`a -> b -> a`) starting at the lexicographically smallest member.
                    let mut chain: Vec<&str> = cycle[min_pos..]
                        .iter()
                        .chain(&cycle[..min_pos])
                        .map(|&idx| nodes[idx].leaf.as_str())
                        .collect();
                    chain.push(nodes[anchor].leaf.as_str());
                    issues.error_at(
                        "parent-cycle",
                        &format!("{}/AGENT.md", nodes[anchor].dir),
                        "front matter /parent",
                        format!("Agent parent cycle detected: {}", chain.join(" -> ")),
                    );
                }
                for &idx in &walk {
                    broken[idx] = true;
                }
                break;
            }
            walk.push(cur);
            let Some(parent) = nodes[cur].parent_name.as_deref() else {
                break;
            };
            let Some(&next) = by_name.get(parent) else {
                for &idx in &walk {
                    broken[idx] = true;
                }
                break;
            };
            if broken[next] {
                for &idx in &walk {
                    broken[idx] = true;
                }
                break;
            }
            cur = next;
        }
    }

    for i in 0..nodes.len() {
        if broken[i] {
            continue;
        }
        let mut rev_chain = Vec::new();
        let mut cur = i;
        loop {
            rev_chain.push(nodes[cur].leaf.as_str());
            let Some(parent) = nodes[cur].parent_name.as_deref() else {
                break;
            };
            cur = by_name[parent];
        }
        rev_chain.reverse();
        if rev_chain.len() > limits.max_agent_depth {
            issues.error(
                "too-deep",
                &nodes[i].dir,
                format!(
                    "Agent hierarchy is too deep (max {} levels)",
                    limits.max_agent_depth
                ),
            );
            broken[i] = true;
            continue;
        }
        let full_id = rev_chain.join("/");
        let parent_id =
            (rev_chain.len() > 1).then(|| AgentId(rev_chain[..rev_chain.len() - 1].join("/")));
        nodes[i].id = AgentId(full_id);
        nodes[i].parent = parent_id;
    }

    broken.into_iter().map(|b| !b).collect()
}

/// Enforces structural invariants after assembly: every agent's declared `parent` must equal `id.parent()`,
/// and v2 root agents must be reachable via at least one binding or trigger (`orphan-root`).
pub(crate) fn verify(built: &Built, issues: &mut Issues) {
    for (id, agent) in &built.agents {
        if agent.parent != id.parent() {
            issues.error(
                "invalid-lineage",
                &agent.dir,
                format!(
                    "agent `{}` parent {:?} does not match path lineage {:?}",
                    id.0,
                    agent.parent.as_ref().map(|p| p.0.as_str()),
                    id.parent().map(|p| p.0)
                ),
            );
        }
    }
    if built.parts.version == ProfileVersion::V2 {
        for (id, agent) in &built.agents {
            if agent.parent.is_some() {
                continue;
            }
            let bound = built.parts.bindings.values().any(|b| b.agent == *id);
            if !bound && agent.triggers.is_empty() {
                issues.error(
                    "orphan-root",
                    &format!("{}/AGENT.md", agent.dir),
                    format!(
                        "Root agent `{}` has no binding or trigger; add a binding/trigger or declare `parent:` in AGENT.md",
                        id.0
                    ),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(leaf: &str, parent: Option<&str>) -> Node {
        Node {
            leaf: leaf.to_owned(),
            dir: format!("agents/{leaf}"),
            parent_name: parent.map(str::to_owned),
            id: AgentId(leaf.to_owned()),
            parent: None,
        }
    }

    #[test]
    fn links_multi_root_and_nested_chains() {
        let mut nodes = vec![
            node("engineer", Some("product")),
            node("enduser", None),
            node("product", Some("main")),
            node("main", None),
        ];
        let mut issues = Issues::new(100);
        let keep = resolve_nodes(&mut nodes, &Limits::default(), &mut issues);
        assert!(issues.items().is_empty(), "{:?}", issues.items());
        assert_eq!(keep, [true, true, true, true]);
        assert_eq!(nodes[0].id.0, "main/product/engineer");
        assert_eq!(nodes[0].parent, Some(AgentId("main/product".into())));
        assert_eq!(nodes[1].id.0, "enduser");
        assert_eq!(nodes[1].parent, None);
    }

    #[test]
    fn reports_each_cycle_once_and_rejects_unknown_parent_and_excess_depth() {
        let mut nodes = vec![
            node("b", Some("a")),
            node("a", Some("b")),
            node("selfie", Some("selfie")),
            node("orphan", Some("missing")),
        ];
        let mut issues = Issues::new(100);
        let keep = resolve_nodes(&mut nodes, &Limits::default(), &mut issues);
        assert_eq!(keep, [false, false, false, false]);
        let codes: Vec<_> = issues.items().iter().map(|i| i.code).collect();
        assert_eq!(codes, ["unknown-parent", "parent-cycle", "parent-cycle"]);
        assert_eq!(issues.items()[1].path, "agents/a/AGENT.md");
        assert_eq!(issues.items()[2].path, "agents/selfie/AGENT.md");
    }
}
