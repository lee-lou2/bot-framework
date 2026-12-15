//! Single-profile build pipeline from scanned file tree to immutable snapshot and bundle.
use crate::{
    assemble, convert,
    issue::Issues,
    layout,
    limits::Limits,
    model::{Built, ProfileVersion},
    parse, resolve,
    scan::Tree,
    snapshot, topology,
};
use bot_core::profile::Snapshot;

pub struct Output {
    pub snapshot: Snapshot,
    /// Validated canonical `BOTPROFILE2` bundle bytes whose SHA-256 is `snapshot.revision`.
    pub bundle: Vec<u8>,
}

/// Validates a profile under strict rules and encodes a canonical `BOTPROFILE2` bundle.
pub fn build(
    tree: &Tree,
    folder: Option<&str>,
    limits: &Limits,
    issues: &mut Issues,
) -> Option<Output> {
    let profile = parse::parse_profile(tree, folder, limits, issues)?;
    let layout = layout::discover(tree, profile.version, limits, issues);
    if issues.has_errors() {
        return None;
    }
    let mut parsed = parse::parse_all(tree, &layout, profile, limits, issues)?;
    if parsed.profile.version == ProfileVersion::V2 {
        topology::link(&mut parsed.agents, limits, issues);
        if issues.has_errors() {
            return None;
        }
    }
    let built = assemble::assemble(parsed, issues)?;
    check_assembled(&built, limits, issues);
    resolve::resolve(&built, issues);
    if issues.has_errors() {
        return None;
    }
    let bundle = snapshot::encode(tree);
    let (revision, policy) = (
        snapshot::revision_of(&bundle),
        snapshot::policy_revision(&built),
    );
    Some(Output {
        snapshot: convert::to_core(built, revision, policy),
        bundle,
    })
}

/// Caps total inherited bytes across agents and per-agent visible skill bytes.
fn check_assembled(built: &Built, limits: &Limits, issues: &mut Issues) {
    let total: u64 = built
        .agents
        .values()
        .map(|a| {
            let skills: usize = a
                .skills
                .iter()
                .map(|s| {
                    s.instructions.text.len()
                        + s.tools.iter().map(|t| t.input.0.len()).sum::<usize>()
                })
                .sum();
            a.parts.iter().map(String::len).sum::<usize>()
                + a.env.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>()
                + a.knowledge.iter().map(|d| d.text.len()).sum::<usize>()
                + a.memory
                    .iter()
                    .map(|m| m.document.text.len())
                    .sum::<usize>()
                + skills
        })
        .map(|n| n as u64)
        .sum();
    if total > limits.max_assembled_bytes {
        issues.error(
            "assembled-too-large",
            "",
            format!(
                "inherited agent copies total {total} bytes, exceeding the limit ({}); move knowledge or skills to narrower agents",
                limits.max_assembled_bytes
            ),
        );
    }
    let skill_bytes = |a: &crate::model::Agent| -> usize {
        a.skills.iter().map(|s| s.instructions.text.len()).sum()
    };
    for agent in built.agents.values() {
        let bytes = skill_bytes(agent);
        if bytes > limits.max_skill_bytes {
            // Skip duplicate report when a v1 parent already exceeds the limit with the same byte total.
            let inherited_same = built.parts.version == ProfileVersion::V1
                && agent
                    .parent
                    .as_ref()
                    .and_then(|p| built.agents.get(p))
                    .is_some_and(|parent| skill_bytes(parent) == bytes);
            if inherited_same {
                continue;
            }
            issues.error(
                "skill-too-large",
                &agent.dir,
                format!(
                    "visible skill instructions for agent {} total {bytes} bytes, exceeding the limit ({} bytes); trim SKILL.md or move skills to a narrower child agent",
                    agent.id.0, limits.max_skill_bytes
                ),
            );
        }
    }
}
