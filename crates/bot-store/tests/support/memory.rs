//! Shared test helpers for active-set publication, ledger-fenced memory save/forget, and dead-letter resume.
#![allow(dead_code)]

use super::{NEXT, TestDb, calls, memories};
use bot_core::{
    admin::{AdminAct, RunAction, RunCommand, RunCommandOutcome},
    builtin::{MEMORY_FORGET_TOOL, MEMORY_SAVE_TOOL},
    command::{MemorySeed, TriggerSpec},
    grant::GrantPlan,
    id::*,
    ledger::StartCall,
    memory::{MemoryKind, MemorySave, MemorySaved, forget_seal, save_seal},
    port::Error,
    profile::{ActiveRevisions, ProfileBundles},
    state::RunState,
};
use bot_store::Store;
use std::{collections::BTreeMap, sync::atomic::Ordering};

/// Publishes an active set via `replace_granted` with all currently pinned revisions covered.
pub async fn replace_active(
    store: &Store,
    expected: Option<Revision>,
    next: Revision,
    profiles: BTreeMap<ProfileId, Revision>,
    seeds: Vec<MemorySeed>,
    schedules: BTreeMap<ProfileId, Vec<TriggerSpec>>,
) -> Result<(), Error> {
    let prepared = store.pinned_revisions(&profiles).await?;
    store
        .replace_granted(
            expected,
            next,
            profiles,
            seeds,
            schedules,
            GrantPlan {
                prepared,
                grants: Vec::new(),
            },
        )
        .await
        .map(|_| ())
}

async fn active_revision(db: &TestDb, profile: &ProfileId) -> Revision {
    let rev: Option<String> =
        sqlx::query_scalar("select revision from bot_active_profiles where profile = $1")
            .bind(&profile.0)
            .fetch_optional(db.store.pool())
            .await
            .unwrap();
    Revision(rev.unwrap_or_else(|| "r1".into()))
}

fn mem_start(attempt: &Attempt, call_id: CallId, checked: Revision) -> StartCall {
    StartCall {
        attempt: attempt.clone(),
        call: call_id,
        owner: "worker-test".into(),
        checked_revision: checked,
        approval: None,
        private_recall: true,
        tool_revision: Revision("builtin-1".into()),
        risk: bot_core::state::Risk::Write,
    }
}

pub async fn save_memory(
    db: &TestDb,
    attempt: &Attempt,
    text: &str,
    supersedes: Option<MemoryId>,
) -> Result<MemorySaved, Error> {
    save_memory_as(db, attempt, text, MemoryKind::Fact, supersedes).await
}

pub async fn save_memory_as(
    db: &TestDb,
    attempt: &Attempt,
    text: &str,
    kind: MemoryKind,
    supersedes: Option<MemoryId>,
) -> Result<MemorySaved, Error> {
    let (_, sha) = save_seal(text, kind, supersedes.as_ref()).ok_or(Error::Invalid)?;
    let call_id = CallId(format!("mem-save-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
    calls(db)
        .begin(
            attempt.clone(),
            call_id.clone(),
            ToolId(MEMORY_SAVE_TOOL.into()),
            sha,
        )
        .await?;
    let checked = active_revision(db, &attempt.profile).await;
    memories(db)
        .save(
            mem_start(attempt, call_id, checked),
            MemorySave {
                text: text.into(),
                kind,
                supersedes,
                embedding: None,
            },
        )
        .await
}

pub async fn forget_memory(
    db: &TestDb,
    attempt: &Attempt,
    id: MemoryId,
) -> Result<MemoryId, Error> {
    let (_, sha) = forget_seal(&id).ok_or(Error::Invalid)?;
    let call_id = CallId(format!(
        "mem-forget-{}",
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    calls(db)
        .begin(
            attempt.clone(),
            call_id.clone(),
            ToolId(MEMORY_FORGET_TOOL.into()),
            sha,
        )
        .await?;
    let checked = active_revision(db, &attempt.profile).await;
    memories(db)
        .forget(mem_start(attempt, call_id, checked), id)
        .await
}

/// Resumes a dead-letter root run through `AdminAct::control_run`, reading its current generation/claim epoch.
pub async fn resume_dead(
    store: &Store,
    db: &TestDb,
    profile: ProfileId,
    run: RunId,
    actor: PrincipalId,
) -> Result<RunCommandOutcome, Error> {
    let observed: Option<(i64, i64)> = sqlx::query_as(
        "select generation, claim_epoch from bot_runs where profile = $1 and id = $2",
    )
    .bind(&profile.0)
    .bind(&run.0)
    .fetch_optional(db.store.pool())
    .await
    .unwrap();
    let (generation, claim_epoch) = observed.unwrap_or((1, 1));
    let cmd = RunCommand {
        id: format!("resume-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
        profile,
        run,
        action: RunAction::Resume,
        state: RunState::Dead,
        generation: Generation(generation as u64),
        claim_epoch: ClaimEpoch(claim_epoch as u64),
    };
    store.control_run(actor, cmd).await
}
