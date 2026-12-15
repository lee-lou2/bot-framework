//! Validates disk edits, stores bundles, CAS-commits active revision, and swaps live state.
use super::{LiveManager, yaml_edit::DiskTxn};
use crate::{
    host, install,
    load::check_entrances,
    serve::{Publication, guard_port::HostGuard, restore, seed},
};
use bot_core::{
    builtin,
    id::{AgentId, ProfileId, Revision},
    manage::ManageError,
    port::Error,
    profile::{ActiveRevisions, Scopes, Snapshot},
    scope::{RUN_SCOPE, agent_ceiling},
};
use bot_profile::Limits;
use std::collections::BTreeSet;

const COMMIT_ATTEMPTS: usize = 4;

fn reject(code: &'static str, message: impl Into<String>) -> ManageError {
    ManageError::Rejected {
        code,
        message: message.into(),
    }
}

impl LiveManager {
    /// Validates staged disk changes and activates them immediately; dropping `txn` on error rolls back disk edits.
    pub(super) async fn activate_disk(
        &self,
        profile: &ProfileId,
        txn: DiskTxn,
    ) -> Result<Revision, ManageError> {
        self.activate_disk_checked(profile, txn, |_| Ok(())).await
    }

    /// Validates staged disk changes, runs `check` on the candidate profile snapshot, and activates on success.
    pub(super) async fn activate_disk_checked(
        &self,
        profile: &ProfileId,
        txn: DiskTxn,
        check: impl FnOnce(&Snapshot) -> Result<(), ManageError>,
    ) -> Result<Revision, ManageError> {
        let next_host = match &self.host_path {
            Some(path) => {
                let mut parsed =
                    host::load(path).map_err(|e| reject("invalid_host", e.to_string()))?;
                parsed.pin_uids().map_err(|e| reject("invalid_host", e))?;
                parsed
            }
            None => {
                let mut demo = host::demo(self.uid);
                demo.attach_demo_server(Some(&self.profiles_root));
                demo.pin_uids().map_err(|e| reject("invalid_host", e))?;
                demo
            }
        };

        let limits = Limits::default();
        let next_set = bot_profile::load(&self.profiles_root, &next_host.catalog, &limits)
            .map_err(|report| reject("validation_failed", report.to_string()))?;
        let next_snapshot = next_set
            .profile(profile)
            .ok_or_else(|| reject("unknown_profile", "profile disappeared during validation"))?;
        check(next_snapshot)?;
        HostGuard::validate_set(&next_set, &next_host.catalog.models)
            .map_err(|e| reject("invalid_guard", e))?;
        let new_profile_rev = next_snapshot.revision.clone();

        check_entrances(next_set.active().clone(), &next_host)
            .map_err(|e| reject("invalid_entrances", e))?;
        let seed_problems: Vec<String> = next_set
            .active()
            .values()
            .flat_map(|snap| seed::problems(snap))
            .collect();
        if !seed_problems.is_empty() {
            return Err(reject("invalid_seeds", seed_problems.join("\n")));
        }
        let revisions = install::measure_all(&next_host.servers, &next_host.remote_servers)
            .map_err(|e| reject("server_measure_failed", e))?;
        let publication = Publication::of(&next_set, &next_host, &revisions)
            .map_err(|e| reject("publication_failed", e))?;

        let prepared_runner = self
            .live_runner
            .prepare_update(&next_host, &self.settings, self.uid)
            .await
            .map_err(|e| reject("runner_prepare_failed", e))?;

        let mut prepared = restore::prepare(
            self.raw_store.as_ref(),
            self.registry.as_ref(),
            &next_set,
            &publication.profiles,
            &limits,
        )
        .await
        .map_err(|_| ManageError::Unavailable("bundle_store_failed"))?;

        let expected = self
            .live_revision
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let mut committed = false;
        for attempt in 1..=COMMIT_ATTEMPTS {
            match self
                .raw_store
                .replace_live(
                    Some(expected.clone()),
                    publication.revision.clone(),
                    publication.profiles.clone(),
                    publication.seeds.clone(),
                    publication.schedules.clone(),
                    prepared.covered().clone(),
                )
                .await
            {
                Ok(()) => {
                    committed = true;
                    break;
                }
                Err(Error::Stale) if attempt < COMMIT_ATTEMPTS => {
                    restore::refresh(
                        self.raw_store.as_ref(),
                        self.registry.as_ref(),
                        &next_set,
                        &publication.profiles,
                        &limits,
                        &mut prepared,
                    )
                    .await
                    .map_err(|_| ManageError::Unavailable("bundle_refresh_failed"))?;
                }
                Err(Error::Conflict) => return Err(ManageError::Conflict),
                Err(_) => return Err(ManageError::Unavailable("active_replace_failed")),
            }
        }
        if !committed {
            return Err(ManageError::Unavailable("active_replace_stale"));
        }

        // After DB commit, finalize disk and swap all in-process state atomically with no await points.
        txn.commit();
        let (_applied, displaced) = self.registry.apply(next_set);
        {
            let mut held = self
                .held_snapshots
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            held.extend(displaced);
        }
        {
            let mut held_restored = self.held_restored.lock().unwrap_or_else(|e| e.into_inner());
            held_restored.push(prepared);
        }
        *self
            .live_revision
            .write()
            .unwrap_or_else(|e| e.into_inner()) = publication.revision;
        self.live_installed.update(&revisions);
        self.live_runner.apply(prepared_runner);
        *self.host.lock().unwrap_or_else(|e| e.into_inner()) = next_host;

        tracing::info!(
            profile = %profile.0,
            revision = %new_profile_rev.0,
            "activated live skill/MCP changes"
        );
        Ok(new_profile_rev)
    }
}

fn role_can_use(snap: &Snapshot, role: &str, agent_id: &AgentId, required: &Scopes) -> bool {
    if required.is_empty() {
        return false;
    }
    let Some(role_scopes) = snap.roles.get(role) else {
        return false;
    };
    let Some(agent) = snap.agents.get(agent_id) else {
        return false;
    };
    let ceiling = agent_ceiling(&snap.policy.agents, agent_id);
    required.iter().all(|scope| {
        role_scopes.contains(scope)
            && snap.policy.scopes.contains(scope)
            && agent.scopes.contains(scope)
            && ceiling.as_ref().is_none_or(|upper| upper.contains(scope))
    })
}

/// Rejects an `mcp.add` edit if widening profile roles or ceilings would grant any role access
/// to a pre-existing tool or built-in capability that it could not previously invoke.
pub(super) fn verify_mcp_isolation(
    old: &Snapshot,
    new: &Snapshot,
    target: &str,
) -> Result<(), ManageError> {
    for (agent_id, old_agent) in &old.agents {
        for (skill_name, old_skill) in &old_agent.skills {
            for (tool_id, old_tool) in &old_skill.tools {
                for role in new.roles.keys() {
                    if !role_can_use(old, role, agent_id, &old_tool.scopes)
                        && role_can_use(new, role, agent_id, &old_tool.scopes)
                    {
                        return Err(reject(
                            "scope_collision",
                            format!(
                                "adding MCP scopes for agent `{target}` would grant role `{role}` access to existing tool `{}` (skill `{skill_name}`) on agent `{}` — choose a distinct `skill` name or cap `{}` in `policy.agents`",
                                tool_id.0, agent_id.0, agent_id.0
                            ),
                        ));
                    }
                }
            }
        }
        for scope in &new.policy.scopes {
            if !builtin::reserved(scope) && scope != RUN_SCOPE {
                continue;
            }
            let single = BTreeSet::from([scope.clone()]);
            for role in new.roles.keys() {
                if !role_can_use(old, role, agent_id, &single)
                    && role_can_use(new, role, agent_id, &single)
                {
                    return Err(reject(
                        "scope_collision",
                        format!(
                            "adding MCP scopes for agent `{target}` would grant role `{role}` built-in scope `{scope}` on agent `{}`",
                            agent_id.0
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_profile::{HostCatalog, Limits};

    fn build_two_root(policy_yaml: &str, roles_yaml: &str, extra_alpha_skill: bool) -> Snapshot {
        let dir = tempfile::tempdir().unwrap();
        let prof = dir.path().join("org");
        std::fs::create_dir_all(prof.join("agents/alpha")).unwrap();
        std::fs::create_dir_all(prof.join("agents/beta/skills/ops")).unwrap();
        std::fs::write(
            prof.join("profile.yaml"),
            format!(
                "version: 2\nid: org\ntimezone: UTC\nmodel: assistant\n\
                 roles:\n{roles_yaml}\
                 members:\n  - {{identity: 'local:owner', roles: [admin]}}\n\
                 bindings:\n  - {{id: a, adapter: cli, account: owner, agent: alpha}}\n  - {{id: b, adapter: cli, account: team, agent: beta}}\n\
                 policy:\n{policy_yaml}"
            ),
        )
        .unwrap();
        std::fs::write(prof.join("agents/alpha/AGENT.md"), "Alpha.\n").unwrap();
        std::fs::write(prof.join("agents/beta/AGENT.md"), "Beta.\n").unwrap();
        std::fs::write(
            prof.join("agents/beta/skills/ops/SKILL.md"),
            "---\nname: ops\ndescription: Ops\n---\nOps.\n",
        )
        .unwrap();
        std::fs::write(
            prof.join("agents/beta/skills/ops/tools.yaml"),
            "version: 1\nserver: demo\ntools:\n  - id: read\n    class: read\n    scopes: [ops.read]\n    input:\n      type: object\n      properties: {}\n",
        )
        .unwrap();
        if extra_alpha_skill {
            std::fs::create_dir_all(prof.join("agents/alpha/skills/ops")).unwrap();
            std::fs::write(
                prof.join("agents/alpha/skills/ops/SKILL.md"),
                "---\nname: ops\ndescription: Ops\n---\nAlpha ops.\n",
            )
            .unwrap();
            std::fs::write(
                prof.join("agents/alpha/skills/ops/tools.yaml"),
                "version: 1\nserver: demo\ntools:\n  - id: read\n    class: read\n    scopes: [ops.read]\n    input:\n      type: object\n      properties: {}\n",
            )
            .unwrap();
        }
        let mut host = HostCatalog::default();
        host.cli_accounts.insert("owner".into());
        host.cli_accounts.insert("team".into());
        host.servers.insert("demo".into());
        host.models
            .insert("org".into(), ["assistant".into()].into_iter().collect());
        bot_profile::load(dir.path(), &host, &Limits::default())
            .unwrap()
            .profile(&ProfileId("org".into()))
            .unwrap()
            .as_ref()
            .clone()
    }

    #[test]
    fn rejects_uncapped_sibling_root_overlapping_scope_expansion() {
        // Before: beta is uncapped, policy.scopes has only [run], member has [run, ops.read] -> member CANNOT call beta's ops.read.
        let old = build_two_root(
            "  scopes: [run]\n  approve: []\n",
            "  admin: [run]\n  member: [run, ops.read]\n",
            false,
        );
        // After mcp.add(agent: "alpha", skill: "ops", tool: "read", roles: ["member"]):
        // policy.scopes widens to [run, ops.read], so uncapped beta's existing ops.read becomes callable by member.
        let new = build_two_root(
            "  scopes: [run, ops.read]\n  approve: []\n",
            "  admin: [run]\n  member: [run, ops.read]\n",
            true,
        );
        let err = verify_mcp_isolation(&old, &new, "alpha").unwrap_err();
        assert!(
            matches!(
                err,
                ManageError::Rejected {
                    code: "scope_collision",
                    ..
                }
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn rejects_role_widening_into_existing_sibling_tool_even_when_ceiling_unchanged() {
        let old = build_two_root(
            "  scopes: [run, ops.read]\n  approve: []\n",
            "  admin: [run, ops.read]\n  member: [run]\n",
            false,
        );
        let new = build_two_root(
            "  scopes: [run, ops.read]\n  approve: []\n",
            "  admin: [run, ops.read]\n  member: [run, ops.read]\n",
            true,
        );
        let err = verify_mcp_isolation(&old, &new, "alpha").unwrap_err();
        assert!(
            matches!(
                err,
                ManageError::Rejected {
                    code: "scope_collision",
                    ..
                }
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn allows_disjoint_scopes_on_multi_root_profile() {
        let old = build_two_root(
            "  scopes: [run, ops.read]\n  approve: []\n",
            "  admin: [run, ops.read]\n  member: [run]\n",
            false,
        );
        let new = build_two_root(
            "  scopes: [run, ops.read, github.list]\n  approve: []\n",
            "  admin: [run, ops.read]\n  member: [run, github.list]\n",
            false,
        );
        verify_mcp_isolation(&old, &new, "alpha").unwrap();
    }
}
