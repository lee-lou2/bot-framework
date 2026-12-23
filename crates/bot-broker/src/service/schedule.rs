//! Built-in `schedule.create`, `schedule.list`, and `schedule.cancel` broker handlers, and `request.stop`, which shares
//! their owner-only flow and commits through the call ledger.
//!
//! Only authenticated human principals may manage schedules, and explicit destinations must match
//! the profile's host route registry and receive owner approval. Mutating calls commit approval
//! consumption, schedule mutation, and call completion atomically through `UserSchedules`;
//! `schedule.deliver` is host-only and hidden from model callers (`Missing`).

use super::{
    BrokerService,
    call::{Flow, Note},
    gate::Gate,
    route::Route,
};
use crate::{approver::approver_for, classify::classify, resolve::Resolved};
use bot_core::{
    cli::CliRefusal,
    command::{CallResult, JsonPayload, ToolCall},
    id::*,
    ledger::{CallPhase, Outcome, StartCall},
    port::Error,
    profile::{Scopes, Snapshot, Tool},
    schedule::{DeliveryTarget, ScheduleSpec},
    scope::authorize,
    state::{ConversationKind, Risk, RunContext},
};

mod args;
use args::{Create, Reject, parse_cancel, parse_list, render_list};

pub use bot_core::builtin::{
    CANCEL_TOOL, CREATE_TOOL, DELIVER_TOOL, LIST_TOOL, REVISION, STOP_TOOL,
};

/// Checks whether built-in schedule arguments are deterministically invalid before execution
/// (including `at` timestamps already in the past, which stay invalid as time advances).
pub(super) fn judged(
    tool: &str,
    args: &JsonPayload,
    default_timezone: &str,
    now: std::time::SystemTime,
) -> Option<CliRefusal> {
    let invalid = match tool {
        CREATE_TOOL => match Create::parse(args, default_timezone) {
            Ok(create) => create.spec(now).is_err(),
            Err(_) => true,
        },
        CANCEL_TOOL => parse_cancel(args).is_err(),
        LIST_TOOL | STOP_TOOL => parse_list(args).is_err(),
        _ => false,
    };
    invalid.then_some(CliRefusal::Invalid)
}

pub fn is_builtin(tool: &str) -> bool {
    matches!(
        tool,
        CREATE_TOOL | LIST_TOOL | CANCEL_TOOL | DELIVER_TOOL | STOP_TOOL
    )
}

pub fn create_tool() -> Tool {
    bot_core::builtin::CREATE.declaration()
}

pub fn list_tool() -> Tool {
    bot_core::builtin::LIST.declaration()
}

/// Explicit-destination creation is always irreversible and external, requiring owner approval
/// (and adding `private_recall` if private memory was read).
pub fn create_tool_to() -> Tool {
    Tool {
        class: Risk::Irreversible,
        external: true,
        ..create_tool()
    }
}

pub fn cancel_tool() -> Tool {
    bot_core::builtin::CANCEL.declaration()
}

pub fn mutating_tool(id: &str) -> Option<Tool> {
    match id {
        CREATE_TOOL => Some(create_tool()),
        CANCEL_TOOL => Some(cancel_tool()),
        STOP_TOOL => Some(bot_core::builtin::STOP.declaration()),
        _ => None,
    }
}

pub(super) struct Gatekeep {
    pub(super) ctx: RunContext,
    pub(super) current: std::sync::Arc<Snapshot>,
    pub(super) pinned: std::sync::Arc<Snapshot>,
}

enum Plan {
    Create(Box<Create>),
    Cancel(ScheduleId),
    List,
    Stop,
}

enum Work {
    Create(ScheduleSpec),
    Cancel(ScheduleId),
    List,
    Stop,
}

impl BrokerService {
    pub(super) async fn refuse_schedule(
        &self,
        attempt: &Attempt,
        ctx: &RunContext,
        tool: &ToolId,
        word: &'static str,
    ) -> Result<CallResult, Error> {
        let _ = self
            .note(
                &attempt.profile,
                &ctx.principal,
                "schedule.refuse",
                tool,
                None,
                word,
            )
            .await;
        Err(Error::Denied)
    }

    pub(super) async fn gatekeep(
        &self,
        attempt: &Attempt,
        spec: &Tool,
    ) -> Result<Result<Gatekeep, &'static str>, Error> {
        let ctx = self.parts.ledger.context(attempt.clone()).await?;
        let current = self
            .parts
            .catalog
            .current(&attempt.profile)
            .ok_or(Error::Denied)?;
        let pinned = self
            .parts
            .catalog
            .lookup(&attempt.profile, &ctx.work.revision)
            .ok_or(Error::Missing)?;
        if !ctx.principal.is_human() {
            return Ok(Err("not_human"));
        }
        let scopes: &Scopes = &spec.scopes;
        if authorize(scopes, &ctx, &current, &pinned).is_err() {
            return Ok(Err("scope_missing"));
        }
        Ok(Ok(Gatekeep {
            ctx,
            current,
            pinned,
        }))
    }

    pub(super) async fn schedule_flow(
        &self,
        req: ToolCall,
        note: &mut Note,
    ) -> Result<CallResult, Error> {
        match req.tool.0.as_str() {
            LIST_TOOL | CREATE_TOOL | CANCEL_TOOL | STOP_TOOL => {
                self.schedule_call(req, note).await
            }
            _ => Err(Error::Missing),
        }
    }

    /// Replays a completed receipt after re-verifying claim and active revision.
    async fn replayed_schedule(
        &self,
        attempt: &Attempt,
        call: &CallId,
        tool: &ToolId,
        sha256: [u8; 32],
        current: &Snapshot,
    ) -> Result<Option<JsonPayload>, Error> {
        let Some(record) = self
            .parts
            .ledger
            .lookup(attempt.clone(), call.clone())
            .await?
        else {
            return Ok(None);
        };
        if record.tool != *tool || record.args_sha256 != sha256 {
            return Err(Error::Conflict);
        }
        let CallPhase::Done(result) = record.phase else {
            return Ok(None);
        };
        self.revision_current(attempt, current).await?;
        Ok(Some(result))
    }

    /// Reads the store-recorded completion receipt so initial responses and retries stay identical.
    pub(super) async fn recorded_receipt(&self, flow: &Flow) -> Result<JsonPayload, Error> {
        let record = self
            .parts
            .ledger
            .lookup(flow.attempt.clone(), flow.call.clone())
            .await?;
        match record.map(|record| record.phase) {
            Some(CallPhase::Done(result)) => Ok(result),
            _ => Err(Error::Unavailable),
        }
    }

    /// Why an explicit destination of a `schedule.create` by someone who may schedule cannot be used.
    pub(super) async fn refused_destination(
        &self,
        attempt: &Attempt,
        args: &JsonPayload,
    ) -> Result<Option<CliRefusal>, Error> {
        let Ok(gate) = self.gatekeep(attempt, &create_tool()).await? else {
            return Ok(None);
        };
        let Ok(create) = Create::parse(args, &gate.pinned.timezone) else {
            return Ok(None);
        };
        let Some(requested) = create.requested() else {
            return Ok(None);
        };
        let checked = self.canonical_destination(&attempt.profile, &gate.ctx, requested);
        Ok(checked?.err())
    }

    /// The registry's form of `requested`, or the refusal that stops it.
    fn canonical_destination(
        &self,
        profile: &ProfileId,
        ctx: &RunContext,
        requested: &DeliveryTarget,
    ) -> Result<Result<DeliveryTarget, CliRefusal>, Error> {
        if !matches!(
            ctx.conversation.kind,
            ConversationKind::Direct | ConversationKind::Channel
        ) {
            return Ok(Err(CliRefusal::DestinationUnsupported));
        }
        match self.route(profile, requested) {
            Ok(target) => Ok(Ok(target)),
            Err(Error::Missing) => Ok(Err(CliRefusal::DestinationUnsupported)),
            Err(Error::Denied) => Ok(Err(CliRefusal::DestinationUnregistered)),
            Err(error) => Err(error),
        }
    }

    async fn resolve_destination(
        &self,
        attempt: &Attempt,
        ctx: &RunContext,
        tool: &ToolId,
        requested: Option<&DeliveryTarget>,
    ) -> Result<Option<DeliveryTarget>, Error> {
        let Some(requested) = requested else {
            return Ok(None);
        };
        match self.canonical_destination(&attempt.profile, ctx, requested) {
            Ok(Ok(target)) => Ok(Some(target)),
            Ok(Err(refusal)) => self
                .refuse_schedule(attempt, ctx, tool, refusal.word())
                .await
                .map(|_| None),
            Err(Error::Invalid) => {
                self.note_invalid(attempt, ctx, tool).await;
                Err(Error::Invalid)
            }
            Err(error) => Err(error),
        }
    }

    async fn note_invalid(&self, attempt: &Attempt, ctx: &RunContext, tool: &ToolId) {
        let _ = self
            .note(
                &attempt.profile,
                &ctx.principal,
                "call.invalid",
                tool,
                None,
                "args",
            )
            .await;
    }

    async fn schedule_call(&self, req: ToolCall, note: &mut Note) -> Result<CallResult, Error> {
        let ToolCall {
            attempt,
            call,
            tool,
            args,
        } = req;
        let spec = match tool.0.as_str() {
            CREATE_TOOL => create_tool(),
            CANCEL_TOOL => cancel_tool(),
            STOP_TOOL => bot_core::builtin::STOP.declaration(),
            _ => list_tool(),
        };
        note.risk = Some(spec.class);
        note.revision = Some(REVISION.to_owned());
        let gate = match self.gatekeep(&attempt, &spec).await? {
            Ok(gate) => gate,
            Err(word) => {
                let ctx = self.parts.ledger.context(attempt.clone()).await?;
                return self.refuse_schedule(&attempt, &ctx, &tool, word).await;
            }
        };
        let Gatekeep {
            ctx,
            current,
            pinned,
        } = gate;
        // Fill default timezone from the pinned snapshot and resolve explicit destinations before sealing
        // so card display, approval hash, and persisted spec agree.
        let parsed = match tool.0.as_str() {
            CREATE_TOOL => match Create::parse(&args, &pinned.timezone) {
                Ok(mut create) => {
                    let resolved = self
                        .resolve_destination(&attempt, &ctx, &tool, create.requested())
                        .await?;
                    let spec = if resolved.is_some() {
                        create_tool_to()
                    } else {
                        spec
                    };
                    create
                        .seal(resolved)
                        .map(|sealed| (Plan::Create(Box::new(create)), sealed, spec))
                }
                Err(reject) => Err(reject),
            },
            CANCEL_TOOL => parse_cancel(&args).map(|(id, sealed)| (Plan::Cancel(id), sealed, spec)),
            STOP_TOOL => parse_list(&args).map(|sealed| (Plan::Stop, sealed, spec)),
            _ => parse_list(&args).map(|sealed| (Plan::List, sealed, spec)),
        };
        let (plan, sealed, spec) = match parsed {
            Ok(parts) => parts,
            Err(Reject::Invalid) => {
                self.note_invalid(&attempt, &ctx, &tool).await;
                return Err(Error::Invalid);
            }
        };
        // Check completed replay before time-dependent validation so late redeliveries still return their receipt.
        if let Some(done) = self
            .replayed_schedule(&attempt, &call, &tool, sealed.sha256, &current)
            .await?
        {
            return Ok(CallResult::Done(done));
        }
        let work = match plan {
            Plan::Create(create) => match create.spec(self.parts.clock.now()) {
                Ok(spec) => Work::Create(spec),
                Err(error) => {
                    self.note_invalid(&attempt, &ctx, &tool).await;
                    return Err(error);
                }
            },
            Plan::Cancel(id) => Work::Cancel(id),
            Plan::List => Work::List,
            Plan::Stop => Work::Stop,
        };
        let record = self
            .parts
            .ledger
            .begin(attempt.clone(), call.clone(), tool.clone(), sealed.sha256)
            .await?;
        let route = match &work {
            Work::Create(spec) => spec.destination.clone(),
            _ => None,
        };
        let flow = Flow {
            // Owner-only built-in: never routes through OpenAI delegated approval paths.
            origin: None,
            attempt,
            call,
            approver: approver_for(&ctx, &current),
            resolved: Resolved::new(tool.clone(), spec.clone()).ok_or(Error::Invalid)?,
            tool,
            ctx,
            snapshot: current,
            pinned,
            sealed,
            env: Vec::new(),
            memory: None,
            delivery: None,
            route,
            card_args: None,
        };
        let pointer = match &record.phase {
            CallPhase::Done(result) => {
                self.still_current(&flow).await?;
                return Ok(CallResult::Done(result.clone()));
            }
            CallPhase::Denied => return Err(Error::Denied),
            CallPhase::Open { approval } => approval.clone(),
            CallPhase::Started { .. } | CallPhase::Held { .. } => {
                return Ok(CallResult::Held(flow.call.clone()));
            }
        };
        let _slot = self
            .limiter
            .admit(&flow.attempt.profile, &flow.ctx.principal)
            .map_err(|_| Error::RateLimited)?;
        let class = classify(
            &spec,
            &flow.snapshot.policy.approve,
            flow.ctx.private_memory_read,
        );
        let approval = match self.gate(&flow, &class, pointer, None).await? {
            Gate::Go(approval) => approval,
            Gate::Return(result) => return Ok(result),
        };
        self.still_current_local(&flow)?;
        // Re-check explicit destination right before consuming approval so a removed route neither consumes nor creates.
        if let Some(target) = &flow.route {
            match self.route_state(&flow.attempt.profile, target) {
                Route::Same => {}
                Route::Gone => return self.route_gone(&flow, target).await,
                Route::Unsure => return Err(Error::Unavailable),
            }
        }
        let start = StartCall {
            checked_revision: flow.snapshot.revision.clone(),
            risk: class.risk,
            tool_revision: Revision(REVISION.into()),
            attempt: flow.attempt.clone(),
            call: flow.call.clone(),
            approval: approval.map(|boxed| *boxed),
            private_recall: flow.ctx.private_memory_read,
            owner: format!(
                "schedule.{}.{}.{}",
                flow.attempt.run.0, flow.attempt.generation.0, flow.call.0
            ),
        };
        let result = match work {
            Work::Create(spec) => {
                self.schedules.create(start, spec).await?;
                self.recorded_receipt(&flow).await?
            }
            Work::Cancel(id) => {
                self.schedules.cancel(start, id).await?;
                self.recorded_receipt(&flow).await?
            }
            Work::Stop => {
                self.parts.ledger.stop_requests(start).await?;
                self.recorded_receipt(&flow).await?
            }
            Work::List => {
                self.parts.ledger.start(start).await?;
                let listed = self
                    .schedules
                    .list(flow.attempt.clone(), flow.snapshot.revision.clone())
                    .await
                    .and_then(|list| {
                        render_list(&list, &flow.snapshot.timezone).ok_or(Error::Unavailable)
                    });
                match listed {
                    Ok(payload) => {
                        self.finish(&flow, Outcome::Done(payload.clone())).await?;
                        payload
                    }
                    Err(error) => {
                        let _ = self.finish(&flow, Outcome::Released).await;
                        return Err(error);
                    }
                }
            }
        };
        self.still_current(&flow).await?;
        Ok(CallResult::Done(result))
    }
}

mod unavailable;
pub(super) use unavailable::NoSchedules;

#[cfg(test)]
mod tests;
