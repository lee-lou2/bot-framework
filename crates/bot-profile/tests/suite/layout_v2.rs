//! Golden v1 compatibility fixtures and full v2 flat-layout, multi-root, inheritance, and rejection tests.

use crate::support::{Files, Temp, host};
use bot_core::id::{AgentId, ProfileId};
use bot_profile::{
    HostCatalog, Limits, ProfileSet, ProfileVersion, Report, from_bundle, index, load, read_bundle,
};
use std::path::PathBuf;

fn load_files(name: &str, files: &Files, catalog: &HostCatalog) -> Result<ProfileSet, Report> {
    let dir = Temp::new(name);
    for (rel, body) in files {
        dir.write(&format!("{name}/{rel}"), body);
    }
    load(dir.path(), catalog, &Limits::default())
}

fn v1_fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1")
}

fn agent(s: &str) -> AgentId {
    AgentId(s.to_owned())
}

#[test]
fn frozen_v1_fixtures_preserve_exact_revisions_bundles_and_inheritance() {
    let root = v1_fixtures_root();
    let limits = Limits::default();
    let set = load(&root, &HostCatalog::demo(), &limits)
        .unwrap_or_else(|r| panic!("v1 fixture failed validation:\n{r}"));

    let personal = set.profile(&ProfileId("personal".into())).unwrap();
    assert_eq!(
        personal.revision.0,
        "a046cbd11130bd396c366fcd3af18dd8f5e32bb72f923a6907cdd670516d68da"
    );
    assert_eq!(
        personal.policy_revision.0,
        "0a599f041e5b20079aa7a6651684407f54d58157bf04ab0b43221c8f21d70f4e"
    );
    assert_eq!(personal.roots(), vec![&agent("main")]);
    assert_eq!(personal.agents[&agent("main")].dir, "agents/main");
    assert_eq!(
        personal.agents[&agent("main/research")].dir,
        "agents/main/agents/research"
    );
    // v1 children keep full ancestor inheritance (instructions, env, skills).
    let research = &personal.agents[&agent("main/research")];
    assert!(
        research
            .instructions
            .contains("Check today's agenda and confirm the exact event before making changes."),
        "v1 child must inherit parent AGENT.md body"
    );
    assert!(research.skills.contains_key("agenda"));
    assert_eq!(research.env["AGENDA_VIEW"], "today");

    let team = set.profile(&ProfileId("team".into())).unwrap();
    assert_eq!(
        team.revision.0,
        "67d39399bf84ca824cba8086c13d45e04cea69cb49233b6fafb5b089e97e59e4"
    );
    assert_eq!(
        team.policy_revision.0,
        "d581b229b1fcdff3ab69eb3bf2b1edbb9486d316e9c84a4225d296d2ef0abe33"
    );
    assert!(
        team.agents[&agent("main/developer")]
            .instructions
            .contains("You are the team lead."),
        "v1 team child must inherit main/AGENT.md"
    );
    assert!(
        team.agents[&agent("main/developer")]
            .skills
            .contains_key("delegation")
    );
    assert_eq!(team.agents[&agent("main/developer")].knowledge.len(), 4);

    // Historical BOTPROFILE1 and BOTPROFILE2 restore round-trips identically.
    for name in ["personal", "team"] {
        let (pid, rev, bytes) = read_bundle(&root.join(name), &limits).unwrap();
        let restored = from_bundle(&bytes, &pid, &rev, &limits).unwrap();
        assert_eq!(restored.revision, set.profile(&pid).unwrap().revision);
        assert_eq!(
            restored.policy_revision,
            set.profile(&pid).unwrap().policy_revision
        );
        let mut legacy = b"BOTPROFILE1\n".to_vec();
        legacy.extend_from_slice(&bytes[b"BOTPROFILE2\n".len()..]);
        let legacy_rev = bot_profile::revision_of(&legacy);
        let restored_v1 = from_bundle(&legacy, &pid, &legacy_rev, &limits).unwrap();
        assert_eq!(restored_v1.policy_revision, restored.policy_revision);
    }
}

#[test]
fn v2_supports_multi_root_flat_agents_and_isolated_inheritance() {
    let files: Files = vec![
        (
            "profile.yaml".into(),
            r#"version: 2
id: cs
model: assistant
roles:
  connector: [run, enduser.read, drafts.read]
members:
  - {identity: "local:owner", roles: [connector]}
  - {identity: "http:cs-drafts/app", roles: [connector]}
bindings:
  - {id: desk, adapter: cli, account: owner, agent: enduser}
  - {id: drafts-hook, adapter: http, endpoint: cs-drafts, agent: drafts}
policy:
  scopes: [run, enduser.read, drafts.read]
  agents:
    enduser: [run, enduser.read]
    drafts: [run, drafts.read]
  approve: []
"#
            .into(),
        ),
        ("rules.md".into(), "Shared profile rules.\n".into()),
        (
            "env.yaml".into(),
            "SHARED_KEY: from-profile\nOVERRIDE_KEY: profile\n".into(),
        ),
        ("knowledge/shared.md".into(), "Shared knowledge.\n".into()),
        (
            "skills/common/SKILL.md".into(),
            "Shared skill instructions.\n".into(),
        ),
        (
            "agents/enduser/AGENT.md".into(),
            "---\ndescription: End-user chat\n---\nEnduser prompt.\n".into(),
        ),
        (
            "agents/enduser/env.yaml".into(),
            "OVERRIDE_KEY: enduser\n".into(),
        ),
        (
            "agents/enduser/skills/cs-bridge/SKILL.md".into(),
            "Enduser bridge.\n".into(),
        ),
        (
            "agents/drafts/AGENT.md".into(),
            "---\ndescription: Draft writer\nmodel: fast\n---\nDrafts prompt.\n".into(),
        ),
        (
            "agents/drafts/skills/cs-bridge/SKILL.md".into(),
            "Drafts bridge (same skill name allowed across independent roots).\n".into(),
        ),
    ];
    let mut catalog = host();
    catalog.models.insert(
        "cs".into(),
        ["assistant".into(), "fast".into()].into_iter().collect(),
    );
    catalog.http_endpoints.insert("cs-drafts".into());
    let set =
        load_files("cs", &files, &catalog).unwrap_or_else(|r| panic!("multi-root v2 failed:\n{r}"));
    let snap = set.profile(&ProfileId("cs".into())).unwrap();
    assert_eq!(snap.roots(), vec![&agent("drafts"), &agent("enduser")]);
    assert_eq!(snap.agents[&agent("enduser")].dir, "agents/enduser");
    assert_eq!(snap.agents[&agent("drafts")].dir, "agents/drafts");
    assert_eq!(
        snap.agent_by_dir("agents/drafts").unwrap().0,
        &agent("drafts")
    );

    let enduser = &snap.agents[&agent("enduser")];
    let drafts = &snap.agents[&agent("drafts")];
    assert_eq!(enduser.env["SHARED_KEY"], "from-profile");
    assert_eq!(enduser.env["OVERRIDE_KEY"], "enduser");
    assert_eq!(drafts.env["SHARED_KEY"], "from-profile");
    assert_eq!(drafts.env["OVERRIDE_KEY"], "profile");
    assert_eq!(enduser.model, "assistant");
    assert_eq!(drafts.model, "fast");
    assert!(enduser.skills.contains_key("common") && enduser.skills.contains_key("cs-bridge"));
    assert!(drafts.skills.contains_key("common") && drafts.skills.contains_key("cs-bridge"));
}

#[test]
fn v2_parent_derives_path_ids_narrows_ceilings_and_does_not_inherit_parent_content() {
    let files: Files = vec![
        (
            "profile.yaml".into(),
            r#"version: 2
id: org
model: assistant
roles:
  owner: [run, a.read, b.read]
members:
  - {identity: "local:owner", roles: [owner]}
bindings:
  - {id: desk, adapter: cli, account: owner, agent: main}
policy:
  scopes: [run, a.read, b.read]
  agents:
    main/product: [run, a.read]
    main/product/engineer: [run, a.read, b.read]
  approve: []
"#
            .into(),
        ),
        ("rules.md".into(), "Rules for all.\n".into()),
        ("env.yaml".into(), "SHARED: yes\n".into()),
        (
            "agents/main/AGENT.md".into(),
            "---\nmodel: fast\n---\nMAIN_ONLY_PROMPT\n".into(),
        ),
        ("agents/main/env.yaml".into(), "MAIN_ONLY: \"1\"\n".into()),
        (
            "agents/main/skills/main-only/SKILL.md".into(),
            "Main only skill.\n".into(),
        ),
        (
            "agents/main/knowledge/main.md".into(),
            "Main only knowledge.\n".into(),
        ),
        (
            "agents/product/AGENT.md".into(),
            "---\nparent: main\n---\nPRODUCT_PROMPT\n".into(),
        ),
        (
            "agents/engineer/AGENT.md".into(),
            "---\nparent: product\n---\nENGINEER_PROMPT\n".into(),
        ),
    ];
    let mut catalog = host();
    catalog.models.insert(
        "org".into(),
        ["assistant".into(), "fast".into()].into_iter().collect(),
    );
    let set = load_files("org", &files, &catalog)
        .unwrap_or_else(|r| panic!("hierarchical v2 failed:\n{r}"));
    let snap = set.profile(&ProfileId("org".into())).unwrap();
    let ids: Vec<&str> = snap.agents.keys().map(|id| id.0.as_str()).collect();
    assert_eq!(ids, ["main", "main/product", "main/product/engineer"]);

    let eng = &snap.agents[&agent("main/product/engineer")];
    assert_eq!(eng.dir, "agents/engineer");
    assert_eq!(eng.parent, Some(agent("main/product")));
    assert_eq!(
        eng.model, "assistant",
        "v2 model uses own || profile, never parent"
    );
    assert!(
        eng.instructions.contains("Rules for all.") && eng.instructions.contains("ENGINEER_PROMPT")
    );
    assert!(!eng.instructions.contains("MAIN_ONLY_PROMPT"));
    assert!(!eng.instructions.contains("PRODUCT_PROMPT"));
    assert!(!eng.skills.contains_key("main-only"));
    assert!(!eng.env.contains_key("MAIN_ONLY"));
    assert_eq!(eng.env["SHARED"], "yes");
    assert!(eng.knowledge.is_empty());
    // Ceiling narrows monotonically: `b.read` was stripped by `main/product`, so engineer cannot regain it.
    assert_eq!(
        eng.scopes.iter().map(String::as_str).collect::<Vec<_>>(),
        ["a.read", "run"]
    );
}

#[test]
fn v2_rejects_nested_agents_cycles_unknown_parent_slash_parent_orphan_root_and_too_deep() {
    let base_v2 = |extra_agents: &[(&str, &str)]| -> Files {
        let mut files: Files = vec![
            (
                "profile.yaml".into(),
                r#"version: 2
id: p
model: assistant
roles: {owner: [run]}
members: [{identity: "local:owner", roles: [owner]}]
bindings: [{id: desk, adapter: cli, account: owner, agent: main}]
"#
                .into(),
            ),
            ("agents/main/AGENT.md".into(), "Main.\n".into()),
        ];
        for (path, text) in extra_agents {
            files.push(((*path).into(), (*text).into()));
        }
        files
    };
    let mut catalog = host();
    catalog
        .models
        .insert("p".into(), ["assistant".into()].into_iter().collect());

    // 1. Nested agents/ dir rejected in v2.
    let err = load_files(
        "p",
        &base_v2(&[("agents/main/agents/sub/AGENT.md", "Sub.\n")]),
        &catalog,
    )
    .unwrap_err();
    assert!(err.has("nested-agents"), "{err}");

    // 2. Unknown parent (with nearest suggestion).
    let err = load_files(
        "p",
        &base_v2(&[("agents/sub/AGENT.md", "---\nparent: mian\n---\nSub.\n")]),
        &catalog,
    )
    .unwrap_err();
    assert!(err.has("unknown-parent"), "{err}");
    assert!(err.to_string().contains("main"), "{err}");

    // 3. Slash in parent fails schema with folder-name hint.
    let err = load_files(
        "p",
        &base_v2(&[("agents/sub/AGENT.md", "---\nparent: main/prod\n---\nSub.\n")]),
        &catalog,
    )
    .unwrap_err();
    assert!(err.has("schema"), "{err}");
    assert!(err.to_string().contains("folder name"), "{err}");

    // 4. Cycles (self + 2-cycle reported once each at lex-smallest member).
    let err = load_files(
        "p",
        &base_v2(&[
            ("agents/b/AGENT.md", "---\nparent: a\n---\nB.\n"),
            ("agents/a/AGENT.md", "---\nparent: b\n---\nA.\n"),
            ("agents/selfie/AGENT.md", "---\nparent: selfie\n---\nS.\n"),
        ]),
        &catalog,
    )
    .unwrap_err();
    let cycle_count = err
        .issues
        .iter()
        .filter(|i| i.code == "parent-cycle")
        .count();
    assert_eq!(cycle_count, 2, "{err}");

    // 5. Orphan root (forgotten parent or dummy root) rejected in v2.
    let err = load_files(
        "p",
        &base_v2(&[("agents/forgotten/AGENT.md", "Forgot parent.\n")]),
        &catalog,
    )
    .unwrap_err();
    assert!(err.has("orphan-root"), "{err}");

    // 6. Dummy unreachable main with only child bound is also rejected by orphan-root.
    let dummy_files: Files = vec![
        (
            "profile.yaml".into(),
            r#"version: 2
id: p
model: assistant
roles: {owner: [run]}
members: [{identity: "local:owner", roles: [owner]}]
bindings: [{id: desk, adapter: cli, account: owner, agent: main/sub}]
"#
            .into(),
        ),
        ("agents/main/AGENT.md".into(), "Dummy.\n".into()),
        (
            "agents/sub/AGENT.md".into(),
            "---\nparent: main\n---\nSub.\n".into(),
        ),
    ];
    let err = load_files("p", &dummy_files, &catalog).unwrap_err();
    assert!(err.has("orphan-root"), "{err}");

    // 7. Root with a cron trigger (no binding) is reachable and accepted.
    let cron_files: Files = vec![
        (
            "profile.yaml".into(),
            r#"version: 2
id: p
model: assistant
roles: {owner: [run]}
members:
  - {identity: "local:owner", roles: [owner]}
  - {identity: "service:bot", roles: [owner]}
bindings: [{id: desk, adapter: cli, account: owner, agent: main}]
"#
            .into(),
        ),
        ("agents/main/AGENT.md".into(), "Main.\n".into()),
        ("agents/worker/AGENT.md".into(), "Cron root.\n".into()),
        (
            "agents/worker/triggers.yaml".into(),
            "version: 1\ntriggers:\n  - id: tick\n    \"on\": {cron: \"0 9 * * *\"}\n    principal: \"service:bot\"\n    target: {instruction: \"hi\"}\n"
                .into(),
        ),
    ];
    load_files("p", &cron_files, &catalog).unwrap_or_else(|e| panic!("cron root failed: {e}"));

    // 8. v1 rejects `parent:` in AGENT.md.
    let v1_parent: Files = vec![
        (
            "profile.yaml".into(),
            r#"version: 1
id: p
model: assistant
roles: {owner: [run]}
members: [{identity: "local:owner", roles: [owner]}]
bindings: [{id: desk, adapter: cli, account: owner, agent: main}]
"#
            .into(),
        ),
        (
            "agents/main/AGENT.md".into(),
            "---\nparent: other\n---\nMain.\n".into(),
        ),
    ];
    let err = load_files("p", &v1_parent, &catalog).unwrap_err();
    assert!(err.has("parent-requires-v2"), "{err}");

    // 9. Depth > 8 rejected with `too-deep`.
    let mut deep: Vec<(String, String)> = Vec::new();
    let mut prev = "main".to_owned();
    for i in 1..=8 {
        let name = format!("n{i}");
        deep.push((
            format!("agents/{name}/AGENT.md"),
            format!("---\nparent: {prev}\n---\nLevel {i}.\n"),
        ));
        prev = name;
    }
    let refs: Vec<(&str, &str)> = deep.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let err = load_files("p", &base_v2(&refs), &catalog).unwrap_err();
    assert!(err.has("too-deep"), "{err}");
}

#[test]
fn index_works_for_both_v1_fixtures_and_v2_examples() {
    let limits = Limits::default();
    let v1 = index(&v1_fixtures_root().join("team"), &limits).unwrap();
    assert_eq!(v1.version, ProfileVersion::V1);
    assert_eq!(
        v1.agents
            .iter()
            .map(|a| (a.id.0.as_str(), a.dir.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("main", "agents/main"),
            ("main/designer", "agents/main/agents/designer"),
            ("main/developer", "agents/main/agents/developer"),
            ("main/ops", "agents/main/agents/ops"),
            ("main/pm", "agents/main/agents/pm"),
        ]
    );

    let v2_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/profiles/team");
    let v2 = index(&v2_dir, &limits).unwrap();
    assert_eq!(v2.version, ProfileVersion::V2);
    assert_eq!(
        v2.agents
            .iter()
            .map(|a| (a.id.0.as_str(), a.dir.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("main", "agents/main"),
            ("main/designer", "agents/designer"),
            ("main/developer", "agents/developer"),
            ("main/ops", "agents/ops"),
            ("main/pm", "agents/pm"),
        ]
    );
}
