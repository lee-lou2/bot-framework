use super::*;
use bot_core::profile::{Agent, Policy};
use bot_profile::{HostCatalog, Limits};

struct OneProfile(BTreeMap<ProfileId, Arc<Snapshot>>);
impl ProfileCatalog for OneProfile {
    fn active(&self) -> Arc<BTreeMap<ProfileId, Arc<Snapshot>>> {
        Arc::new(self.0.clone())
    }
    fn current(&self, id: &ProfileId) -> Option<Arc<Snapshot>> {
        self.0.get(id).cloned()
    }
    fn lookup(&self, id: &ProfileId, rev: &Revision) -> Option<Arc<Snapshot>> {
        self.0.get(id).filter(|s| &s.revision == rev).cloned()
    }
}

fn single_agent_snapshot(id: &str, rev: &str, guard_yaml: &str) -> Snapshot {
    Snapshot {
        id: ProfileId(id.into()),
        revision: Revision(rev.into()),
        policy_revision: Revision("p1".into()),
        timezone: "UTC".into(),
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
        guard_yaml: Some(guard_yaml.to_owned()),
    }
}

#[test]
fn loads_guard_yaml_blocks_ungrounded_currency_and_allows_verified_facts() {
    let snap = Arc::new(single_agent_snapshot(
        "support",
        "r1",
        r#"strip_mild_markdown: true
fallback_message: "Checking with our team shortly."
facts:
  check_currency: true
leaks:
  tool_names:
    - knowledge.search
"#,
    ));
    let catalog = Arc::new(OneProfile(BTreeMap::from([(
        ProfileId("support".into()),
        snap.clone(),
    )])));
    let guard = HostGuard::from_catalog_and_snapshots(catalog, &[snap]).unwrap();
    let (pid, rev, aid) = (
        ProfileId("support".into()),
        Revision("r1".into()),
        AgentId("main".into()),
    );
    assert!(guard.enabled(&pid, &rev, &aid));

    let evidence = GuardEvidence {
        trusted_docs: vec!["배송비는 3,000원입니다.".into()],
        ..Default::default()
    };
    assert!(matches!(
        guard.check_pre_send(&pid, &rev, &aid, "배송비는 3,000원이에요.", &evidence),
        GuardVerdict::Allow(_)
    ));
    let blocked = guard.check_pre_send(
        &pid,
        &rev,
        &aid,
        "knowledge.search 결과 배송비는 5,000원입니다.",
        &evidence,
    );
    match blocked {
        GuardVerdict::Block {
            fallback,
            violation_codes,
        } => {
            assert_eq!(fallback, "Checking with our team shortly.");
            assert!(violation_codes.iter().any(|c| c == "ungrounded_currency"));
            assert!(violation_codes.iter().any(|c| c == "internal_leak_tool"));
        }
        GuardVerdict::Allow(other) => panic!("expected block, got allow: {other}"),
    }
}

#[test]
fn scrub_preserves_bubbles_and_enforces_max_bubbles() {
    let snap = Arc::new(single_agent_snapshot(
        "chat",
        "r1",
        "strip_mild_markdown: true\nstructure:\n  max_bubbles: 2\n",
    ));
    let catalog = Arc::new(OneProfile(BTreeMap::from([(
        ProfileId("chat".into()),
        snap.clone(),
    )])));
    let guard = HostGuard::from_catalog_and_snapshots(catalog, &[snap]).unwrap();
    let (pid, rev, aid) = (
        ProfileId("chat".into()),
        Revision("r1".into()),
        AgentId("main".into()),
    );
    let ev = GuardEvidence::default();

    let scrubbed = guard.scrub(&pid, &rev, &aid, "**확인**했어요.\n\n오늘 출고 예정이에요.");
    assert_eq!(scrubbed.text, "확인했어요.\n\n오늘 출고 예정이에요.");
    assert!(guard.check_draft(&pid, &rev, &aid, &scrubbed.text, &ev).ok);

    let too_many = guard.check_draft(&pid, &rev, &aid, "첫째.\n\n둘째.\n\n셋째.", &ev);
    assert!(!too_many.ok);
    assert!(
        too_many
            .violation_codes
            .iter()
            .any(|c| c == "too_many_bubbles")
    );
}

#[test]
fn pinned_v1_run_keeps_agent_guard_after_v2_flat_rename() {
    let v1_dir = tempfile::tempdir().unwrap();
    let v1_prof = v1_dir.path().join("cs");
    std::fs::create_dir_all(v1_prof.join("agents/main/agents/enduser")).unwrap();
    std::fs::write(
        v1_prof.join("profile.yaml"),
        "version: 1\nid: cs\ntimezone: UTC\nmodel: assistant\n\
         roles:\n  owner: [run]\nmembers:\n  - {identity: 'local:owner', roles: [owner]}\n\
         bindings:\n  - {id: enduser, adapter: cli, account: owner, agent: main/enduser}\n\
         policy:\n  scopes: [run]\n  approve: []\n",
    )
    .unwrap();
    std::fs::write(v1_prof.join("agents/main/AGENT.md"), "Dummy.\n").unwrap();
    std::fs::write(
        v1_prof.join("agents/main/agents/enduser/AGENT.md"),
        "Enduser v1.\n",
    )
    .unwrap();
    std::fs::write(
        v1_prof.join("agents/main/agents/enduser/guard.yaml"),
        "fallback_message: \"V1_BLOCKED\"\nleaks:\n  tool_names:\n    - secret_tool\n",
    )
    .unwrap();
    let (pid, v1_rev, v1_bundle) = bot_profile::read_bundle(&v1_prof, &Limits::default()).unwrap();

    let v2_dir = tempfile::tempdir().unwrap();
    let v2_prof = v2_dir.path().join("cs");
    std::fs::create_dir_all(v2_prof.join("agents/enduser")).unwrap();
    std::fs::write(
        v2_prof.join("profile.yaml"),
        "version: 2\nid: cs\ntimezone: UTC\nmodel: assistant\n\
         roles:\n  owner: [run]\nmembers:\n  - {identity: 'local:owner', roles: [owner]}\n\
         bindings:\n  - {id: enduser, adapter: cli, account: owner, agent: enduser}\n\
         policy:\n  scopes: [run]\n  approve: []\n",
    )
    .unwrap();
    std::fs::write(v2_prof.join("agents/enduser/AGENT.md"), "Enduser v2.\n").unwrap();
    std::fs::write(
        v2_prof.join("agents/enduser/guard.yaml"),
        "fallback_message: \"V2_BLOCKED\"\nleaks:\n  tool_names:\n    - secret_tool\n",
    )
    .unwrap();

    let mut host = HostCatalog::default();
    host.cli_accounts.insert("owner".into());
    host.models
        .insert("cs".into(), ["assistant".into()].into_iter().collect());
    let set = bot_profile::load(v2_dir.path(), &host, &Limits::default()).unwrap();
    let v2_rev = set.profile(&pid).unwrap().revision.clone();
    let registry = Arc::new(Registry::new());
    let _ = registry.apply(set);

    // Construct HostGuard BEFORE adopting v1 (covers both startup restore and post-startup refresh).
    let guard = HostGuard::load(registry.clone()).unwrap();
    let v1_snap =
        Arc::new(bot_profile::from_bundle(&v1_bundle, &pid, &v1_rev, &Limits::default()).unwrap());
    registry.adopt(&v1_snap);

    let ev = GuardEvidence::default();
    let old_agent = AgentId("main/enduser".into());
    assert!(guard.enabled(&pid, &v1_rev, &old_agent));
    match guard.check_pre_send(&pid, &v1_rev, &old_agent, "via secret_tool", &ev) {
        GuardVerdict::Block { fallback, .. } => assert_eq!(fallback, "V1_BLOCKED"),
        GuardVerdict::Allow(raw) => panic!("historical v1 run bypassed guard: {raw}"),
    }

    let new_agent = AgentId("enduser".into());
    assert!(guard.enabled(&pid, &v2_rev, &new_agent));
    match guard.check_pre_send(&pid, &v2_rev, &new_agent, "via secret_tool", &ev) {
        GuardVerdict::Block { fallback, .. } => assert_eq!(fallback, "V2_BLOCKED"),
        GuardVerdict::Allow(raw) => panic!("active v2 run bypassed guard: {raw}"),
    }
}

#[test]
fn host_guard_wires_reviewer_on_error_envelope_and_foreign_scripts() {
    let snap = Arc::new(single_agent_snapshot(
        "support",
        "r1",
        r#"fallback_message: "Safe fallback."
envelope_namespace: "acme"
structure:
  target_script: hangul
  forbid_foreign_scripts: true
reviewer:
  mode: always
  model: reviewer_alias
  on_error: fail_closed
"#,
    ));
    let catalog = Arc::new(OneProfile(BTreeMap::from([(
        ProfileId("support".into()),
        snap.clone(),
    )])));
    let guard = HostGuard::from_catalog_and_snapshots(catalog, &[snap]).unwrap();
    let (pid, rev, aid) = (
        ProfileId("support".into()),
        Revision("r1".into()),
        AgentId("main".into()),
    );
    assert_eq!(
        guard.envelope_namespace(&pid, &rev, &aid).as_deref(),
        Some("acme")
    );
    assert_eq!(
        guard.fallback_message(&pid, &rev, &aid).as_deref(),
        Some("Safe fallback.")
    );
    let raw = "<acme-internal-a1b2c3d4>secret</acme-internal-a1b2c3d4>\n<acme-customer-a1b2c3d4>정상 안내 문구입니다.</acme-customer-a1b2c3d4>";
    assert_eq!(
        guard
            .extract_envelope(&pid, &rev, &aid, raw, "a1b2c3d4")
            .unwrap(),
        "정상 안내 문구입니다."
    );
    assert_eq!(
        guard.extract_envelope(&pid, &rev, &aid, raw, "00000000"),
        Err("envelope_invalid")
    );
    let ev = GuardEvidence::default();
    let plan = guard
        .reviewer_plan(&pid, &rev, &aid, "정상 안내 문구입니다.", &ev, false)
        .expect("reviewer plan");
    assert_eq!(plan.on_error, ReviewerOnError::FailClosed);
    let leak_check = guard.check_draft(
        &pid,
        &rev,
        &aid,
        "주문 취소 절차 取消 안내해 드립니다.",
        &ev,
    );
    assert!(
        !leak_check.ok
            && leak_check
                .violation_codes
                .iter()
                .any(|c| c == "foreign_script_leak")
    );
}

#[test]
fn host_guard_check_duplicates_false_keeps_prose_mode_without_structured_output() {
    let snap = Arc::new(single_agent_snapshot(
        "prose",
        "r1",
        r#"strip_mild_markdown: false
structured_output: false
structure:
  check_duplicates: false
leaks:
  tool_names:
    - secret.tool
"#,
    ));
    let catalog = Arc::new(OneProfile(BTreeMap::from([(
        ProfileId("prose".into()),
        snap.clone(),
    )])));
    let guard = HostGuard::from_catalog_and_snapshots(catalog, &[snap]).unwrap();
    let (pid, rev, aid) = (
        ProfileId("prose".into()),
        Revision("r1".into()),
        AgentId("main".into()),
    );
    assert!(!guard.structured_output(&pid, &rev, &aid));

    let repeated = "안내드립니다.\n안내드립니다.";
    let scrubbed = guard.scrub(&pid, &rev, &aid, repeated);
    assert_eq!(scrubbed.text, repeated);
    let ev = GuardEvidence {
        recent_bot_turns: vec![repeated.to_owned()],
        ..Default::default()
    };
    assert!(guard.check_draft(&pid, &rev, &aid, &scrubbed.text, &ev).ok);

    let bad = guard.check_draft(&pid, &rev, &aid, "secret.tool 결과입니다.", &ev);
    assert!(!bad.ok);
    assert!(!bad.repair_prompt.contains("ONLY valid JSON"));
}
