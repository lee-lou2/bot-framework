//! Profile directory layout validation; rejects unknown entries so typos are never silently ignored.
use crate::{issue::Issues, limits::Limits, model::ProfileVersion, names, scan::Tree};

#[derive(Debug, Default)]
pub struct SkillFiles {
    pub name: String,
    pub dir: String,
    pub skill_md: Option<String>,
    pub tools: Option<String>,
    pub lock: Option<String>,
}

#[derive(Debug, Default)]
pub struct AgentFiles {
    pub id: String,
    pub dir: String,
    pub parent: Option<String>,
    pub agent_md: String,
    pub env: Option<String>,
    pub triggers: Option<String>,
    pub guard: Option<String>,
    pub memory: Vec<String>,
    pub knowledge: Vec<String>,
    pub skills: Vec<SkillFiles>,
}

#[derive(Debug, Default)]
pub struct Layout {
    pub rules: Option<String>,
    pub env: Option<String>,
    pub guard: Option<String>,
    pub knowledge: Vec<String>,
    pub skills: Vec<SkillFiles>,
    /// Ordered parent-before-child in v1; sorted by folder name in v2 before `topology::link`.
    pub agents: Vec<AgentFiles>,
}

pub fn agent_dir(version: ProfileVersion, id: &str) -> String {
    match version {
        ProfileVersion::V1 => format!("agents/{}", id.replace('/', "/agents/")),
        ProfileVersion::V2 => format!("agents/{}", id.rsplit('/').next().unwrap_or(id)),
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

pub fn discover(
    tree: &Tree,
    version: ProfileVersion,
    limits: &Limits,
    issues: &mut Issues,
) -> Layout {
    let mut layout = Layout::default();
    for file in tree.child_files("") {
        match file {
            "profile.yaml" => {}
            "guard.yaml" => layout.guard = Some(file.to_owned()),
            "rules.md" => layout.rules = Some(file.to_owned()),
            "env.yaml" if version == ProfileVersion::V2 => layout.env = Some(file.to_owned()),
            _ => unknown(
                issues,
                "unknown-file",
                file,
                if version == ProfileVersion::V2 {
                    "Profile root may only contain profile.yaml, rules.md, env.yaml, and guard.yaml"
                } else {
                    "Profile root may only contain profile.yaml, rules.md, and guard.yaml"
                },
            ),
        }
    }
    if tree.file("profile.yaml").is_none() {
        issues.error("missing-file", "profile.yaml", "profile.yaml is required");
    }
    for dir in tree.child_dirs("") {
        if !matches!(dir, "agents" | "knowledge" | "skills") {
            unknown(
                issues,
                "unknown-dir",
                dir,
                "Profile root may only contain agents, knowledge, and skills directories",
            );
        }
    }
    layout.knowledge = knowledge_documents(tree, "knowledge", issues);
    layout.skills = skills(tree, "skills", limits, issues);
    match version {
        ProfileVersion::V1 => agents_v1(tree, limits, issues, &mut layout),
        ProfileVersion::V2 => agents_v2(tree, limits, issues, &mut layout),
    }
    layout
}

fn unknown(issues: &mut Issues, code: &'static str, path: &str, hint: &str) {
    issues.error(code, path, format!("Unknown entry. {hint}"));
}

fn knowledge_documents(tree: &Tree, dir: &str, issues: &mut Issues) -> Vec<String> {
    if tree.file(&join(dir, "knowledge.yaml")).is_some() {
        // Declarative knowledge folder (`knowledge.yaml` + `GUIDE.md` + collections): validated & loaded by `HostKnowledge`.
        let _ = documents(
            tree,
            dir,
            &["md", "txt", "yaml", "yml", "json", "jsonl"],
            issues,
        );
        return Vec::new();
    }
    documents(tree, dir, &["md", "txt"], issues)
}

fn documents(tree: &Tree, dir: &str, exts: &[&str], issues: &mut Issues) -> Vec<String> {
    let mut found = Vec::new();
    for path in tree.files_under(dir) {
        let ext = path.rsplit_once('.').map(|(_, e)| e);
        if ext.is_some_and(|e| exts.contains(&e)) {
            found.push(path.to_owned());
        } else {
            let allowed = exts
                .iter()
                .map(|e| format!(".{e}"))
                .collect::<Vec<_>>()
                .join(", ");
            issues.error(
                "bad-document",
                path,
                format!("Only {allowed} files are allowed in this directory"),
            );
        }
    }
    found
}

fn skills(tree: &Tree, dir: &str, limits: &Limits, issues: &mut Issues) -> Vec<SkillFiles> {
    for file in tree.child_files(dir) {
        unknown(
            issues,
            "unknown-file",
            &join(dir, file),
            "Skills must be subdirectories (`skills/<name>/SKILL.md`)",
        );
    }
    let names = tree.child_dirs(dir);
    if names.len() > limits.max_skills {
        issues.error(
            "too-many",
            dir,
            format!("Too many skills (max {})", limits.max_skills),
        );
    }
    let mut out = Vec::new();
    for name in names {
        let path = join(dir, name);
        if !names::is_name(name) {
            issues.error(
                "bad-name",
                &path,
                "Skill name must start with a lowercase letter and use only lowercase letters, digits, and `-` (max 63 chars)",
            );
            continue;
        }
        let mut skill = SkillFiles {
            name: name.to_owned(),
            dir: path.clone(),
            ..SkillFiles::default()
        };
        for file in tree.child_files(&path) {
            match file {
                "SKILL.md" => skill.skill_md = Some(join(&path, file)),
                "tools.yaml" => skill.tools = Some(join(&path, file)),
                crate::lock::FILE => skill.lock = Some(join(&path, file)),
                _ => unknown(
                    issues,
                    "unknown-file",
                    &join(&path, file),
                    "Skill directory may only contain SKILL.md, tools.yaml, and tools.lock.yaml",
                ),
            }
        }
        for sub in tree.child_dirs(&path) {
            unknown(
                issues,
                "unknown-dir",
                &join(&path, sub),
                "Skill directory cannot contain subdirectories",
            );
        }
        if skill.skill_md.is_none() {
            issues.error(
                "missing-file",
                &join(&path, "SKILL.md"),
                "Skill requires SKILL.md",
            );
        }
        out.push(skill);
    }
    out
}

fn agents_v1(tree: &Tree, limits: &Limits, issues: &mut Issues, layout: &mut Layout) {
    for file in tree.child_files("agents") {
        unknown(
            issues,
            "unknown-file",
            &join("agents", file),
            "agents directory may only contain agent subdirectories",
        );
    }
    let roots = tree.child_dirs("agents");
    match roots.len() {
        0 => issues.error(
            "no-root-agent",
            "agents",
            "agents directory must contain one root agent subdirectory",
        ),
        1 => {}
        _ => issues.error(
            "multiple-root-agents",
            "agents",
            format!(
                "Only one root agent is allowed (found {}: {})",
                roots.len(),
                roots.join(", ")
            ),
        ),
    }
    let mut stack: Vec<(String, String, Option<String>, usize)> = roots
        .iter()
        .rev()
        .map(|r| (join("agents", r), (*r).to_owned(), None, 1))
        .collect();
    while let Some((dir, id, parent, depth)) = stack.pop() {
        let leaf = id.rsplit('/').next().unwrap_or_default();
        if !names::is_name(leaf) {
            issues.error(
                "bad-name",
                &dir,
                "Agent name must start with a lowercase letter and use only lowercase letters, digits, and `-` (max 63 chars)",
            );
            continue;
        }
        if depth > limits.max_agent_depth {
            issues.error(
                "too-deep",
                &dir,
                format!(
                    "Agent hierarchy is too deep (max {} levels)",
                    limits.max_agent_depth
                ),
            );
            continue;
        }
        if layout.agents.len() >= limits.max_agents {
            issues.error(
                "too-many",
                &dir,
                format!("Too many agents (max {})", limits.max_agents),
            );
            return;
        }
        let mut agent = AgentFiles {
            id: id.clone(),
            dir: dir.clone(),
            parent,
            ..AgentFiles::default()
        };
        agent_entries(tree, &dir, ProfileVersion::V1, &mut agent, issues);
        agent.memory = documents(tree, &join(&dir, "memory"), &["md"], issues);
        agent.knowledge = knowledge_documents(tree, &join(&dir, "knowledge"), issues);
        agent.skills = skills(tree, &join(&dir, "skills"), limits, issues);
        let children = join(&dir, "agents");
        for file in tree.child_files(&children) {
            unknown(
                issues,
                "unknown-file",
                &join(&children, file),
                "agents directory may only contain agent subdirectories",
            );
        }
        for child in tree.child_dirs(&children).into_iter().rev() {
            stack.push((
                join(&children, child),
                format!("{id}/{child}"),
                Some(id.clone()),
                depth + 1,
            ));
        }
        layout.agents.push(agent);
    }
}

fn agents_v2(tree: &Tree, limits: &Limits, issues: &mut Issues, layout: &mut Layout) {
    for file in tree.child_files("agents") {
        unknown(
            issues,
            "unknown-file",
            &join("agents", file),
            "agents directory may only contain agent subdirectories",
        );
    }
    let folders = tree.child_dirs("agents");
    if folders.is_empty() {
        issues.error(
            "no-root-agent",
            "agents",
            "agents directory must contain at least one agent subdirectory",
        );
        return;
    }
    for name in folders {
        let dir = join("agents", name);
        if !names::is_name(name) {
            issues.error(
                "bad-name",
                &dir,
                "Agent name must start with a lowercase letter and use only lowercase letters, digits, and `-` (max 63 chars)",
            );
            continue;
        }
        if layout.agents.len() >= limits.max_agents {
            issues.error(
                "too-many",
                &dir,
                format!("Too many agents (max {})", limits.max_agents),
            );
            return;
        }
        let mut agent = AgentFiles {
            id: name.to_owned(),
            dir: dir.clone(),
            parent: None,
            ..AgentFiles::default()
        };
        agent_entries(tree, &dir, ProfileVersion::V2, &mut agent, issues);
        agent.memory = documents(tree, &join(&dir, "memory"), &["md"], issues);
        agent.knowledge = knowledge_documents(tree, &join(&dir, "knowledge"), issues);
        agent.skills = skills(tree, &join(&dir, "skills"), limits, issues);
        layout.agents.push(agent);
    }
}

fn agent_entries(
    tree: &Tree,
    dir: &str,
    version: ProfileVersion,
    agent: &mut AgentFiles,
    issues: &mut Issues,
) {
    for file in tree.child_files(dir) {
        let path = join(dir, file);
        match file {
            "AGENT.md" => agent.agent_md = path,
            "env.yaml" => agent.env = Some(path),
            "triggers.yaml" => agent.triggers = Some(path),
            "guard.yaml" => agent.guard = Some(path),
            _ => unknown(
                issues,
                "unknown-file",
                &path,
                "Agent directory may only contain AGENT.md, env.yaml, triggers.yaml, and guard.yaml",
            ),
        }
    }
    if agent.agent_md.is_empty() {
        issues.error(
            "missing-file",
            &join(dir, "AGENT.md"),
            "Agent requires AGENT.md",
        );
    }
    for sub in tree.child_dirs(dir) {
        if version == ProfileVersion::V2 && sub == "agents" {
            issues.error(
                "nested-agents",
                &join(dir, sub),
                "Nested `agents/` directories are not allowed in profile version 2; place agents directly under `agents/<name>/` and declare `parent:` in AGENT.md front matter",
            );
        } else if !matches!(sub, "memory" | "knowledge" | "skills")
            && !(version == ProfileVersion::V1 && sub == "agents")
        {
            unknown(
                issues,
                "unknown-dir",
                &join(dir, sub),
                if version == ProfileVersion::V2 {
                    "Agent directory may only contain memory, knowledge, and skills subdirectories"
                } else {
                    "Agent directory may only contain memory, knowledge, skills, and agents subdirectories"
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(paths: &[&str]) -> Tree {
        Tree::from_files(paths.iter().map(|p| (*p, b"x".to_vec())))
    }

    fn run(paths: &[&str]) -> (Layout, Vec<&'static str>) {
        run_version(paths, ProfileVersion::V1)
    }

    fn run_version(paths: &[&str], version: ProfileVersion) -> (Layout, Vec<&'static str>) {
        let mut issues = Issues::new(100);
        let layout = discover(&tree(paths), version, &Limits::default(), &mut issues);
        let codes = issues.items().iter().map(|i| i.code).collect();
        (layout, codes)
    }

    #[test]
    fn agent_dirs() {
        assert_eq!(agent_dir(ProfileVersion::V1, "main"), "agents/main");
        assert_eq!(
            agent_dir(ProfileVersion::V1, "main/research/deep"),
            "agents/main/agents/research/agents/deep"
        );
        assert_eq!(agent_dir(ProfileVersion::V2, "enduser"), "agents/enduser");
        assert_eq!(
            agent_dir(ProfileVersion::V2, "main/research/deep"),
            "agents/deep"
        );
    }

    #[test]
    fn v2_allows_multi_root_and_root_env_while_rejecting_nested_agents() {
        let (layout, codes) = run_version(
            &[
                "profile.yaml",
                "env.yaml",
                "agents/enduser/AGENT.md",
                "agents/drafts/AGENT.md",
            ],
            ProfileVersion::V2,
        );
        assert!(codes.is_empty(), "{codes:?}");
        assert_eq!(layout.env.as_deref(), Some("env.yaml"));
        assert_eq!(layout.agents.len(), 2);
        assert_eq!(layout.agents[0].dir, "agents/drafts");
        assert_eq!(layout.agents[1].dir, "agents/enduser");

        let (_, bad) = run_version(
            &[
                "profile.yaml",
                "agents/main/AGENT.md",
                "agents/main/agents/child/AGENT.md",
            ],
            ProfileVersion::V2,
        );
        assert_eq!(bad, ["nested-agents"]);

        let (_, v1_env) = run(&["profile.yaml", "env.yaml", "agents/main/AGENT.md"]);
        assert_eq!(v1_env, ["unknown-file"]);
    }

    #[test]
    fn finds_nested_agents_parent_first() {
        let (layout, codes) = run(&[
            "profile.yaml",
            "agents/main/AGENT.md",
            "agents/main/agents/research/AGENT.md",
            "agents/main/agents/research/agents/deep/AGENT.md",
            "agents/main/agents/notes/AGENT.md",
        ]);
        assert!(codes.is_empty(), "{codes:?}");
        let ids: Vec<_> = layout.agents.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(
            ids,
            ["main", "main/notes", "main/research", "main/research/deep"]
        );
        assert_eq!(layout.agents[3].parent.as_deref(), Some("main/research"));
    }

    #[test]
    fn rejects_unknown_names_and_missing_pieces() {
        let (_, codes) = run(&[
            "profile.yaml",
            "agents/main/AGENT.md",
            "agents/main/trigger.yaml",
        ]);
        assert_eq!(codes, ["unknown-file"]);
        let (_, codes) = run(&[
            "profile.yaml",
            "agents/main/AGENT.md",
            "agents/main/skills/x/tools.yaml",
        ]);
        assert_eq!(codes, ["missing-file"]);
        let (_, codes) = run(&["agents/main/AGENT.md", "extra.txt", "secrets/key"]);
        assert!(
            codes.contains(&"missing-file")
                && codes.contains(&"unknown-file")
                && codes.contains(&"unknown-dir")
        );
        let (_, codes) = run(&["profile.yaml", "agents/main/agents/x/memory/a.md"]);
        assert!(codes.contains(&"missing-file"), "{codes:?}");
    }

    #[test]
    fn exactly_one_root_agent() {
        assert_eq!(run(&["profile.yaml"]).1, ["no-root-agent"]);
        let (_, codes) = run(&["profile.yaml", "agents/a/AGENT.md", "agents/b/AGENT.md"]);
        assert_eq!(codes, ["multiple-root-agents"]);
    }

    #[test]
    fn documents_have_fixed_extensions() {
        let (layout, codes) = run(&[
            "profile.yaml",
            "agents/main/AGENT.md",
            "knowledge/guide.md",
            "knowledge/sub/meeting notes.txt",
            "knowledge/data.csv",
            "agents/main/memory/a.md",
            "agents/main/memory/b.txt",
        ]);
        assert_eq!(codes, ["bad-document", "bad-document"]);
        assert_eq!(
            layout.knowledge,
            ["knowledge/guide.md", "knowledge/sub/meeting notes.txt"]
        );
        assert_eq!(layout.agents[0].memory, ["agents/main/memory/a.md"]);
    }

    #[test]
    fn allows_declarative_knowledge_and_guard_yaml_while_rejecting_unknown_extensions() {
        let (layout, codes) = run(&[
            "profile.yaml",
            "guard.yaml",
            "knowledge/knowledge.yaml",
            "knowledge/GUIDE.md",
            "knowledge/policies/shipping.md",
            "knowledge/catalog/items.jsonl",
            "knowledge/trees/faq.json",
            "agents/main/AGENT.md",
            "agents/main/guard.yaml",
            "agents/main/knowledge/knowledge.yaml",
            "agents/main/knowledge/notes.txt",
        ]);
        assert!(codes.is_empty(), "{codes:?}");
        // Declarative knowledge folders bypass legacy Snapshot.knowledge loading.
        assert!(layout.knowledge.is_empty());
        assert!(layout.agents[0].knowledge.is_empty());

        // Unknown file extensions inside a declarative knowledge folder still fail closed.
        let (_, bad_codes) = run(&[
            "profile.yaml",
            "knowledge/knowledge.yaml",
            "knowledge/dump.csv",
            "agents/main/AGENT.md",
        ]);
        assert_eq!(bad_codes, ["bad-document"]);
    }

    #[test]
    fn bad_names_and_depth() {
        let (_, codes) = run(&["profile.yaml", "agents/Main/AGENT.md"]);
        assert_eq!(codes, ["bad-name"]);
        let mut paths = vec!["profile.yaml".to_owned(), "agents/a/AGENT.md".to_owned()];
        let mut dir = "agents/a".to_owned();
        for level in 0..9 {
            dir = format!("{dir}/agents/n{level}");
            paths.push(format!("{dir}/AGENT.md"));
        }
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        assert!(run(&refs).1.contains(&"too-deep"));
    }
}
