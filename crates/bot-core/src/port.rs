//! Core cross-crate port traits for storage, secrets, broker, gateway, scheduling, delegation, effects, and audit.
//!
//! Implementers re-read and authorize state at each boundary. `Reply<'a, T>` is an async return alias, not a chat reply.
use crate::{
    command::*,
    id::*,
    intake::{RequestKey, RequestState, RunProgress},
    state::*,
};
use std::{future::Future, pin::Pin};

#[derive(Debug)]
pub enum Error {
    Invalid,
    Denied,
    Conflict,
    Stale,
    Missing,
    Unavailable,
    RateLimited,
}

pub type Reply<'a, T> = Pin<Box<dyn Future<Output = Result<T, Error>> + Send + 'a>>;

pub trait RunStore: Send + Sync {
    fn accept(&self, command: Accept) -> Reply<'_, RunId> {
        self.accept_with(command, AcceptExtras::default())
    }

    /// Persists adapter-verified extras (`AcceptExtras`) in the same commit as intake.
    ///
    /// Implementers must override `accept_with`.
    ///
    /// ```compile_fail,E0046
    /// # use bot_core::{command::*, id::*, intake::{RequestKey, RequestState, RunProgress}, port::{Reply, RunStore}, state::RunContext};
    /// # struct Store;
    /// impl RunStore for Store {
    ///     fn accept(&self, command: Accept) -> Reply<'_, RunId> { unimplemented!() }
    /// #   fn status(&self, _: RequestKey) -> Reply<'_, Option<RequestState>> { unimplemented!() }
    /// #   fn progress(&self, _: ProfileId, _: RunId) -> Reply<'_, Option<RunProgress>> { unimplemented!() }
    /// #   fn claim(&self) -> Reply<'_, Option<RunContext>> { unimplemented!() }
    /// #   fn release_for_shutdown(&self, _: Attempt) -> Reply<'_, ()> { unimplemented!() }
    /// #   fn renew(&self, _: Attempt) -> Reply<'_, Beat> { unimplemented!() }
    /// #   fn checkpoint_batch(&self, _: Attempt, _: Vec<Step>) -> Reply<'_, ()> { unimplemented!() }
    /// #   fn finish_with(&self, _: Attempt, _: Finish, _: RunOutcome) -> Reply<'_, Completion> { unimplemented!() }
    /// #   fn fail(&self, _: Attempt, _: Failure) -> Reply<'_, Retry> { unimplemented!() }
    /// #   fn history(&self, _: Attempt, _: u32) -> Reply<'_, Vec<Turn>> { unimplemented!() }
    /// }
    /// ```
    fn accept_with(&self, command: Accept, extras: AcceptExtras) -> Reply<'_, RunId>;
    fn status(&self, key: RequestKey) -> Reply<'_, Option<RequestState>>;
    fn progress(&self, profile: ProfileId, run: RunId) -> Reply<'_, Option<RunProgress>>;
    /// Claims a ready run and records the host active set in the same transaction.
    /// On lease-expiry handover, preserves attempt count only when previous and current active sets both exist and differ.
    /// Handover bumps generation and invalidates prior approvals; resuming from voluntary approval wait preserves generation.
    fn claim(&self) -> Reply<'_, Option<RunContext>>;
    /// Resolves when a run may have become claimable since the last call. Only a hint to `claim` sooner: it can be early,
    /// and work another process made ready never resolves it, so callers keep polling.
    fn ready(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(std::future::pending())
    }
    /// Called after shutdown grace once child processes and sessions for this claim are reaped.
    /// Returns a non-cancelled run to ready without spending an attempt if lease, generation, and `claim_epoch` still match;
    /// bumps generation and invalidates old approvals in one commit (next claim preserves generation), or returns `Stale`.
    fn release_for_shutdown(&self, attempt: Attempt) -> Reply<'_, ()>;
    /// Extends lease if owner, generation, and expiry still match; otherwise `Stale`.
    fn renew(&self, attempt: Attempt) -> Reply<'_, Beat>;
    fn checkpoint(&self, attempt: Attempt, step: Step) -> Reply<'_, ()> {
        self.checkpoint_batch(attempt, vec![step])
    }
    /// Atomically checkpoints steps for the current claim; idempotent on identical keys, rolls back all on content mismatch.
    fn checkpoint_batch(&self, attempt: Attempt, steps: Vec<Step>) -> Reply<'_, ()>;
    /// Atomically records result, reply outbox, parent wake, and execution metrics (`RunOutcome`); if already cancelled, drops replies and returns cancelled status.
    fn finish_with(
        &self,
        attempt: Attempt,
        done: Finish,
        outcome: RunOutcome,
    ) -> Reply<'_, Completion>;
    /// Retries transient failures with backoff; dead-letters permanent failures or exhausted attempts.
    fn fail(&self, attempt: Attempt, failure: Failure) -> Reply<'_, Retry>;
    /// Recent turns in the same conversation (oldest first), filtered to requester visibility.
    fn history(&self, attempt: Attempt, limit: u32) -> Reply<'_, Vec<Turn>>;
}

/// Operator controls; all actions are audited.
pub trait RunAdmin: Send + Sync {
    /// Requests cancellation for the run and its children; stops active runs before the next external effect.
    fn cancel(
        &self,
        profile: ProfileId,
        run: RunId,
        actor: PrincipalId,
        reason: String,
    ) -> Reply<'_, ()>;
    /// What `principal` means by "stop" here: their unfinished requests of this conversation, or when they have none in
    /// a channel's thread, of that whole channel, or else those of others in this conversation. A request older than an
    /// answered one of the same person is left out: "stop" may mean what that answer did.
    fn open_requests(
        &self,
        profile: ProfileId,
        conversation: Conversation,
        principal: PrincipalId,
    ) -> Reply<'_, Vec<OpenRequest>>;
}

/// An unfinished chat request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenRequest {
    pub run: RunId,
    pub principal: PrincipalId,
    pub text: String,
    /// Tools that already changed something for it. Stopping does not undo them.
    pub done: Vec<ToolId>,
}

/// Reads atomically record `private_memory_read` on the request tree before returning data to the model.
pub trait MemoryStore: Send + Sync {
    /// Ranks visible entries by words and, when the query carries one, by embedding with anti-false-taint gating;
    /// an empty query lists them newest first.
    fn search_hybrid(
        &self,
        attempt: Attempt,
        query: crate::memory::MemoryQuery,
    ) -> Reply<'_, Vec<MemoryHit>>;
    /// The requester's own private `core` entries (standing preferences), newest first and capped; empty outside
    /// their DM or CLI.
    fn preferences(&self, _attempt: Attempt) -> Reply<'_, Vec<MemoryHit>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// Fetches one entry under `search_hybrid` visibility rules, recording `private_memory_read` before returning private content.
    fn preview(&self, attempt: Attempt, id: MemoryId) -> Reply<'_, MemoryPreview>;
    /// Atomically verifies approval, owner, quota, and idempotency, then persists (or deduplicates/supersedes)
    /// a private memory entry, completes the call, and audits in one commit.
    fn save(
        &self,
        _start: crate::ledger::StartCall,
        _spec: crate::memory::MemorySave,
    ) -> Reply<'_, crate::memory::MemorySaved> {
        Box::pin(async { Err(Error::Unavailable) })
    }
    /// Atomically verifies approval and owner, soft-deletes a memory entry, completes the call, and audits.
    fn forget(&self, _start: crate::ledger::StartCall, _id: MemoryId) -> Reply<'_, MemoryId> {
        Box::pin(async { Err(Error::Unavailable) })
    }
    /// Lists up to `limit` active rows in `profile` whose stored embedding does not match `(model, dim)`.
    fn unembedded(
        &self,
        _profile: ProfileId,
        _model: String,
        _dim: u32,
        _limit: u32,
    ) -> Reply<'_, Vec<crate::memory::UnembeddedMemory>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// Stores a freshly computed embedding if the row's body digest still matches `body_sha256`.
    fn store_embedding(
        &self,
        _profile: ProfileId,
        _id: MemoryId,
        _body_sha256: [u8; 32],
        _embedding: crate::memory::MemoryEmbedding,
    ) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    /// Host-owned automatic private memory save (fenced to live attempt & active revision; skips if model already saved/forgot in this run).
    fn auto_save(
        &self,
        _attempt: Attempt,
        _checked_revision: Revision,
        _spec: crate::memory::MemorySave,
    ) -> Reply<'_, Option<crate::memory::MemorySaved>> {
        Box::pin(async { Ok(None) })
    }
    /// Host-owned automatic private memory forget (private owner-only rows; skips if model already saved/forgot in this run).
    fn auto_forget(
        &self,
        _attempt: Attempt,
        _checked_revision: Revision,
        _id: MemoryId,
    ) -> Reply<'_, bool> {
        Box::pin(async { Ok(false) })
    }
    /// Atomically verifies approval, owner, and content digest, then consumes approval, shares, completes the call, and audits;
    /// digest mismatch returns `Conflict` and retries of completed calls do not alter visibility.
    fn share(&self, start: crate::ledger::StartCall, id: MemoryId) -> Reply<'_, MemoryId>;
}

/// Profile-scoped secret handle; callers never pass paths or profile IDs.
pub trait ProfileSecrets: Send + Sync {
    fn resolve(&self, name: SecretName) -> Reply<'_, SecretValue>;
}

/// Deliberately omits `Debug` and `Display` to prevent secret leakage in diagnostics.
pub struct SecretValue(pub Vec<u8>);

pub trait SecretStore: Send + Sync {
    fn for_profile(&self, profile: ProfileId) -> Reply<'_, Box<dyn ProfileSecrets>>;
}

/// Result of a model-planned call, or a pre-execution refusal verified against ledger, inputs, and limits.
pub enum ModelCall {
    Returned(CallResult),
    Refused(crate::cli::CliRefusal),
}

pub trait Broker: Send + Sync {
    fn call(&self, call: ToolCall) -> Reply<'_, CallResult>;
    /// Executes a validated model-planned call; non-refusal failures return outer `Err`.
    /// Decide-only implementations must not start execution.
    fn call_for_model(&self, _: ToolCall) -> Reply<'_, ModelCall> {
        Box::pin(async { Err(Error::Unavailable) })
    }
    fn decide(&self, nonce: ApprovalId, actor: PrincipalId, allow: bool) -> Reply<'_, ()>;
}

pub trait Gateway: Send + Sync {
    fn deliver(&self, run: RunId, profile: ProfileId) -> Reply<'_, ()>;
}

pub trait ScheduleStore: Send + Sync {
    /// Atomically commits occurrence intake and cursor advance; duplicate `(profile, agent, trigger, scheduled_at)` returns the existing run.
    fn accept_occurrence(&self, occurrence: Occurrence, command: Accept) -> Reply<'_, RunId>;
    fn snapshot(&self) -> Reply<'_, ScheduleSnapshot>;
}

pub trait DelegationStore: Send + Sync {
    /// Reads a completed child result matching current claim, revision, target, instruction, and scopes;
    /// returns `None` without creating a delegation or waiting.
    fn result(&self, command: Delegate) -> Reply<'_, Option<JsonPayload>>;
    fn delegate(&self, command: Delegate) -> Reply<'_, RunId>;
}

pub trait EffectJournal: Send + Sync {
    /// Returns `send=true` only for a new step or the first claim after an operator `NotExecuted` resolution (consumed in the same commit).
    fn request(&self, request: EffectRequest) -> Reply<'_, EffectPermit>;
    /// Validates tool binding, attempt, call, and args digest without writing state or granting send;
    /// returns `Conflict` on digest mismatch and leaves unconsumed operator resolutions intact.
    fn lookup(&self, request: EffectRequest, tool: ToolId) -> Reply<'_, Option<EffectStatus>>;
    fn status(&self, attempt: Attempt, call: CallId, effect: EffectId) -> Reply<'_, EffectStatus>;
    fn unresolved(&self, attempt: Attempt, call: CallId) -> Reply<'_, Vec<EffectStatus>>;
    fn record(&self, attempt: Attempt, call: CallId, status: EffectStatus) -> Reply<'_, ()>;
}

pub struct EffectPermit {
    pub status: EffectStatus,
    pub send: bool,
}

pub trait AuditLog: Send + Sync {
    /// Appends standalone audit rows (such as denials); state transitions write their own audit entries in-transaction.
    fn append(&self, entry: AuditEntry) -> Reply<'_, u64>;
    /// Verifies the full audit chain on the trusted host; user-facing entrypoints must enforce operator authorization.
    fn verify(&self) -> Reply<'_, ChainReport>;
}
