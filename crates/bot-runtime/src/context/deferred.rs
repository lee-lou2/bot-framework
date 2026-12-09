//! Deferred tool discovery helpers: `tool.search` spec, summary section, and deterministic activation.

use crate::model::{CallEnd, Exchange, ToolKind, ToolSpec};
use bot_core::{
    builtin::{
        KNOWLEDGE_READ_DESCRIPTION, KNOWLEDGE_READ_SCHEMA, KNOWLEDGE_READ_TOOL,
        KNOWLEDGE_SEARCH_DESCRIPTION, KNOWLEDGE_SEARCH_SCHEMA, KNOWLEDGE_SEARCH_TOOL,
        TOOL_SEARCH_DESCRIPTION, TOOL_SEARCH_SCHEMA, TOOL_SEARCH_TOOL,
    },
    command::JsonPayload,
    id::ToolId,
    profile::Agent,
    state::Risk,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn search_tool() -> ToolSpec {
    ToolSpec {
        id: ToolId(TOOL_SEARCH_TOOL.into()),
        kind: ToolKind::Skill,
        class: Risk::Read,
        description: TOOL_SEARCH_DESCRIPTION.into(),
        input: JsonPayload(TOOL_SEARCH_SCHEMA.into()),
    }
}

/// Built-in `knowledge.search` and `knowledge.read` specs exposed when `KnowledgePort` is active.
pub(super) fn knowledge_tools() -> [ToolSpec; 2] {
    [
        ToolSpec {
            id: ToolId(KNOWLEDGE_SEARCH_TOOL.into()),
            kind: ToolKind::Skill,
            class: Risk::Read,
            description: KNOWLEDGE_SEARCH_DESCRIPTION.into(),
            input: JsonPayload(KNOWLEDGE_SEARCH_SCHEMA.into()),
        },
        ToolSpec {
            id: ToolId(KNOWLEDGE_READ_TOOL.into()),
            kind: ToolKind::Skill,
            class: Risk::Read,
            description: KNOWLEDGE_READ_DESCRIPTION.into(),
            input: JsonPayload(KNOWLEDGE_READ_SCHEMA.into()),
        },
    ]
}

/// Renders the static `## Deferred Tools` catalog summary when skill tools are deferred.
pub(super) fn section(agent: &Agent, visible: &[(String, ToolSpec)]) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for (owner, _) in visible {
        *counts.entry(owner.as_str()).or_default() += 1;
    }
    let lines: Vec<String> = counts
        .into_iter()
        .map(|(skill, n)| {
            let desc = agent
                .skills
                .get(skill)
                .and_then(|s| s.description.as_deref())
                .unwrap_or("")
                .trim();
            if desc.is_empty() {
                format!("- {skill}: {n} tools")
            } else {
                format!("- {skill} ({n} tools): {desc}")
            }
        })
        .collect();
    format!(
        "## Deferred Tools\nCall `{TOOL_SEARCH_TOOL}` with keywords to discover and activate tool schemas before invoking them:\n{}",
        lines.join("\n")
    )
}

/// Returns upfront tools plus any deferred tools whose IDs appeared in prior `tool.search` results.
pub(super) fn active_tools(
    upfront: &[ToolSpec],
    deferred: &[ToolSpec],
    exchanges: &[Exchange],
) -> Vec<ToolSpec> {
    if deferred.is_empty() || exchanges.is_empty() {
        return upfront.to_vec();
    }
    let mut discovered = BTreeSet::new();
    for exchange in exchanges {
        for call in &exchange.calls {
            if call.tool.0 != TOOL_SEARCH_TOOL {
                continue;
            }
            if let CallEnd::Done(payload) = &call.end
                && let Ok(val) = serde_json::from_str::<Value>(&payload.0)
                && let Some(matched) = val.get("matched").and_then(Value::as_array)
            {
                for entry in matched {
                    if let Some(id) = entry.get("id").and_then(Value::as_str) {
                        discovered.insert(id.to_owned());
                    }
                }
            }
        }
    }
    let mut out = upfront.to_vec();
    if discovered.is_empty() {
        return out;
    }
    let existing: BTreeSet<String> = out.iter().map(|t| t.id.0.clone()).collect();
    for spec in deferred {
        if discovered.contains(&spec.id.0) && !existing.contains(&spec.id.0) {
            out.push(spec.clone());
        }
    }
    out
}

#[cfg(test)]
#[path = "deferred_tests.rs"]
mod tests;
