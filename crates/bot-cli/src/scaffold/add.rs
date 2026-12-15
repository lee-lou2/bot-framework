//! `bot add agent|skill` scaffolding for AGENT.md and SKILL.md without modifying profile.yaml caps.
use super::{files::Writer, templates};
use bot_core::id::is_name;
use bot_profile::{IndexedProfile, Limits, ProfileVersion};
use std::path::Path;

pub(super) const NAME_RULE: &str =
    "lowercase letters, digits, and hyphens starting with a lowercase letter, at most 63 chars";

pub(super) fn lineage(path: &str) -> Result<Vec<&str>, String> {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.iter().find(|part| !is_name(part)) {
        Some(bad) => Err(format!(
            "agent path segment {bad:?} in {path:?} violates naming rules ({NAME_RULE}) — e.g. main/cs"
        )),
        None => Ok(parts),
    }
}

pub(super) fn open(dir: &Path) -> Result<Writer, String> {
    let writer = Writer::new(dir)?;
    if !writer.file_exists(&["profile.yaml"])? {
        return Err(format!(
            "not a profile directory (missing profile.yaml): {} — run inside a profile directory or pass --dir <profile-dir>",
            dir.display()
        ));
    }
    Ok(writer)
}

pub(super) fn index_profile(writer: &Writer, dir: &Path) -> Result<IndexedProfile, String> {
    let folder = dir.file_name().and_then(|n| n.to_str());
    bot_profile::index_at(writer.root_fd(), folder, &Limits::default()).map_err(|issues| {
        issues
            .into_iter()
            .find(bot_profile::Issue::is_error)
            .map_or_else(
                || "profile could not be indexed".to_owned(),
                |i| format!("{} [{}]", i.message, i.code),
            )
    })
}

pub(super) fn dir_parts(dir: &str) -> Vec<&str> {
    dir.split('/').collect()
}

/// Writes one file; on failure removes only empty directories created by this call and reports any partial files.
pub(super) fn finish(mut writer: Writer, rel: &str, text: &str) -> Result<(), String> {
    writer.write(rel, text).map_err(|error| {
        let left = writer.undo();
        if left.is_empty() {
            error
        } else {
            format!(
                "{error}\npartially created files remain (inspect and remove manually): {}",
                left.join(", ")
            )
        }
    })
}

pub fn agent(dir: &Path, path: &str) -> Result<String, String> {
    let lineage = lineage(path)?;
    let max = Limits::default().max_agent_depth;
    if lineage.len() > max {
        return Err(format!(
            "agent lineage depth cannot exceed {max} (got {})",
            lineage.len()
        ));
    }
    let writer = open(dir)?;
    let indexed = index_profile(&writer, dir)?;
    let (leaf, parents) = lineage.split_last().ok_or("agent path is empty")?;
    let parent_id = (!parents.is_empty()).then(|| parents.join("/"));
    if indexed.agents.iter().any(|a| a.id.0 == path) {
        return Err(format!("agent {path} already exists"));
    }
    let (target_dir, parent_leaf) = match indexed.version {
        ProfileVersion::V1 => {
            if parents.is_empty() {
                let roots: Vec<&str> = indexed
                    .agents
                    .iter()
                    .filter(|a| a.parent.is_none())
                    .map(|a| a.id.0.as_str())
                    .collect();
                if !roots.is_empty() {
                    return Err(format!(
                        "only one root agent is allowed (existing: {}) — for a sub-agent use a path like {}/{leaf}",
                        roots.join(", "),
                        roots[0]
                    ));
                }
            } else if let Some(ref p) = parent_id
                && !indexed.agents.iter().any(|a| a.id.0 == *p)
            {
                return Err(format!(
                    "parent agent {p} does not exist — run `bot add agent {p}` first"
                ));
            }
            (bot_profile::agent_dir(ProfileVersion::V1, path), None)
        }
        ProfileVersion::V2 => {
            let parent_leaf = match &parent_id {
                None => None,
                Some(p) => {
                    if !indexed.agents.iter().any(|a| a.id.0 == *p) {
                        return Err(format!(
                            "parent agent {p} does not exist — run `bot add agent {p}` first"
                        ));
                    }
                    parents.last().copied()
                }
            };
            let folder = format!("agents/{leaf}");
            if let Some(existing) = indexed.agents.iter().find(|a| a.dir == folder) {
                return Err(format!(
                    "folder `{leaf}` is already agent `{}` — choose a distinct folder name",
                    existing.id.0
                ));
            }
            (folder, parent_leaf)
        }
    };
    let target = dir_parts(&target_dir);
    writer.require_absent(&target)?;
    let rel = format!("{target_dir}/AGENT.md");
    finish(writer, &rel, &templates::agent_md(leaf, parent_leaf))?;
    let (permission, next_routing) = if parents.is_empty() {
        let routing = if indexed.version == ProfileVersion::V2 {
            "  - Add a binding or trigger for this root agent in profile.yaml (v2 rejects `orphan-root`).\n"
        } else {
            ""
        };
        (
            "The root agent follows the `policy.scopes` cap in profile.yaml".to_owned(),
            routing,
        )
    } else {
        (
            format!(
                "This agent inherits its parent ({}) permission cap; narrow it in profile.yaml `policy.agents` (e.g. `{path}: [run]`)",
                parents.join("/")
            ),
            "  - Mention this agent in its parent's AGENT.md or skill so the parent knows when to delegate.\n",
        )
    };
    Ok(format!(
        "Created: {rel}\nNext:\n  - Fill in description and instructions in AGENT.md.\n  - Permissions were not changed. {permission}.\n{next_routing}  - Run `bot validate` to verify."
    ))
}

/// Checks whether a skill with the same name is already visible to any affected agent.
fn skill_conflict(
    writer: &Writer,
    indexed: &IndexedProfile,
    agent_id: Option<&str>,
    name: &str,
) -> Option<String> {
    let exists = |parts: &[&str]| writer.exists(parts).unwrap_or(false);
    if agent_id.is_some() && exists(&["skills", name]) {
        return Some(format!("skills/{name}"));
    }
    let target_segs: Vec<&str> = agent_id.map_or_else(Vec::new, |id| id.split('/').collect());
    for entry in &indexed.agents {
        let conflicts = match (indexed.version, agent_id) {
            (_, None) => true,
            (ProfileVersion::V2, Some(_)) => entry.id.0 == agent_id.unwrap_or_default(),
            (ProfileVersion::V1, Some(_)) => {
                let segs: Vec<&str> = entry.id.0.split('/').collect();
                let common = segs.len().min(target_segs.len());
                segs[..common] == target_segs[..common]
            }
        };
        if !conflicts {
            continue;
        }
        let mut parts = dir_parts(&entry.dir);
        parts.extend(["skills", name]);
        if exists(&parts) {
            return Some(parts.join("/"));
        }
    }
    None
}

pub fn skill(dir: &Path, name: &str, agent: Option<&str>) -> Result<String, String> {
    if !is_name(name) {
        return Err(format!(
            "skill name {name:?} violates naming rules ({NAME_RULE}) — e.g. triage"
        ));
    }
    if let Some(a) = agent {
        let _ = lineage(a)?;
    }
    let writer = open(dir)?;
    let indexed = index_profile(&writer, dir)?;
    let base_dir = match agent {
        None => None,
        Some(a) => {
            let entry = indexed.agents.iter().find(|e| e.id.0 == a).ok_or_else(|| {
                format!("agent {a} does not exist — run `bot add agent {a}` first")
            })?;
            Some(entry.dir.clone())
        }
    };
    let mut target: Vec<&str> = base_dir.as_deref().map_or_else(Vec::new, dir_parts);
    target.extend(["skills", name]);
    writer.require_absent(&target)?;
    if let Some(found) = skill_conflict(&writer, &indexed, agent, name) {
        return Err(format!(
            "a skill with the same name is already visible at {found} — validation rejects duplicate names; choose another name or edit the existing skill"
        ));
    }
    let rel = format!("{}/SKILL.md", target.join("/"));
    finish(writer, &rel, &templates::skill_md(name))?;
    if name == "skill-creator" {
        return Ok(format!(
            "Created: {rel}\nNext:\n  - Populated the super-admin live skill/MCP management skill.\n  - Add super-admin identities to `super_admins` in profile.yaml and allow scopes `skill.inspect`, `skill.create`, `skill.update`, `skill.delete`, `mcp.add`, and `mcp.remove` in roles and policy.\n  - Run `bot validate` to verify."
        ));
    }
    Ok(format!(
        "Created: {rel}\nNext:\n  - Fill in description and instructions in SKILL.md (top `---` front matter is validated as metadata; only the body is sent to the model).\n  - No tools.yaml or permissions were changed. Use `bot add tool {name}.<tool>` to declare tools, then grant required scopes manually in profile.yaml roles and policy.\n  - Run `bot validate` to verify."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_profile::HostCatalog;
    use std::fs;

    #[test]
    fn add_agent_quotes_yaml_keyword_parents_and_validates() {
        let work = tempfile::tempdir().unwrap();
        let prof = work.path().join("org");
        fs::create_dir_all(prof.join("agents/main")).unwrap();
        fs::write(
            prof.join("profile.yaml"),
            "version: 2\nid: org\ntimezone: UTC\nmodel: assistant\n\
             roles:\n  owner: [run]\nmembers:\n  - {identity: 'local:owner', roles: [owner]}\n\
             bindings:\n  - {id: desk, adapter: cli, account: owner, agent: main}\n\
             policy:\n  scopes: [run]\n  approve: []\n",
        )
        .unwrap();
        fs::write(prof.join("agents/main/AGENT.md"), "Main.\n").unwrap();

        for kw in ["true", "false", "null"] {
            agent(&prof, &format!("main/{kw}")).unwrap();
            agent(&prof, &format!("main/{kw}/sub-{kw}")).unwrap();
        }
        let indexed = bot_profile::index(&prof, &Limits::default()).unwrap();
        assert!(
            indexed
                .agents
                .iter()
                .any(|a| a.id.0 == "main/true/sub-true")
        );
        assert!(
            indexed
                .agents
                .iter()
                .any(|a| a.id.0 == "main/false/sub-false")
        );
        assert!(
            indexed
                .agents
                .iter()
                .any(|a| a.id.0 == "main/null/sub-null")
        );

        let mut host = HostCatalog::default();
        host.cli_accounts.insert("owner".into());
        host.models
            .insert("org".into(), ["assistant".into()].into_iter().collect());
        let set = bot_profile::load(work.path(), &host, &Limits::default())
            .unwrap_or_else(|r| panic!("validation failed for keyword parents:\n{r}"));
        let snap = set.profile(&bot_core::id::ProfileId("org".into())).unwrap();
        assert_eq!(snap.agents.len(), 7);
    }
}
