//! Deterministic pre-execution refusal checks shared by the CLI front and stepped worker.
//!
//! Distinguishes true `UnknownTool`/`Invalid` against the pinned revision from store errors
//! that surface as `Missing`/`Invalid` through `Broker::call`. Returns `Err` when the revision
//! or claim cannot be verified.

use super::{
    BrokerService, memory, schedule,
    share::{self, SHARE_TOOL},
};
use crate::resolve::find_tool;
use bot_core::{
    cli::CliRefusal,
    command::{JsonPayload, ToolCall},
    id::{Attempt, ToolId},
    ledger::CallLedger,
    port::{Error, Reply},
};

/// Built-in delegation tool name exposed over MCP; validated directly by the front.
pub use bot_core::builtin::DELEGATE_TOOL;

pub(crate) fn expected(error: &Error) -> Option<CliRefusal> {
    Some(match error {
        Error::Missing => CliRefusal::UnknownTool,
        Error::Invalid => CliRefusal::Invalid,
        Error::Denied => CliRefusal::Denied,
        Error::Conflict => CliRefusal::Conflict,
        Error::Stale => CliRefusal::Stale,
        Error::RateLimited => CliRefusal::RateLimited,
        Error::Unavailable => return None,
    })
}

/// The refusal to record for this slot, or `None` when the ledger or the pinned revision say otherwise. Ledger state
/// takes precedence over preflight; `UnknownTool`/`Invalid` must match the pinned revision.
pub(crate) async fn confirm(
    ledger: &dyn CallLedger,
    judge: Option<&dyn Preflight>,
    call: ToolCall,
    expected: CliRefusal,
) -> Result<Option<CliRefusal>, Error> {
    let known = ledger.lookup(call.attempt.clone(), call.call).await?;
    if !CliRefusal::can_replay(known.as_ref()) {
        return Ok(None);
    }
    Ok(match expected {
        CliRefusal::UnknownTool | CliRefusal::Invalid => {
            let Some(judge) = judge else { return Ok(None) };
            (judge.refusal(call.attempt, call.tool, call.args).await? == Some(expected))
                .then_some(expected)
        }
        CliRefusal::Denied => Some(match judge {
            Some(judge) => judge
                .denial_reason(call.attempt, call.tool, call.args)
                .await?
                .unwrap_or(expected),
            None => expected,
        }),
        CliRefusal::Conflict
        | CliRefusal::Stale
        | CliRefusal::RateLimited
        | CliRefusal::DestinationUnregistered
        | CliRefusal::DestinationUnsupported => Some(expected),
    })
}

pub trait Preflight: Send + Sync {
    /// Checks whether a call is deterministically refused before execution for the current claim.
    fn refusal(
        &self,
        attempt: Attempt,
        tool: ToolId,
        args: JsonPayload,
    ) -> Reply<'_, Option<CliRefusal>>;

    /// A more specific word for a denied call, when the reason is safe to tell the model.
    fn denial_reason(
        &self,
        _: Attempt,
        _: ToolId,
        _: JsonPayload,
    ) -> Reply<'_, Option<CliRefusal>> {
        Box::pin(async { Ok(None) })
    }
}

impl Preflight for BrokerService {
    fn denial_reason(
        &self,
        attempt: Attempt,
        tool: ToolId,
        args: JsonPayload,
    ) -> Reply<'_, Option<CliRefusal>> {
        Box::pin(async move {
            // A brief agent is told nothing about the destinations the host registers.
            if tool.0 != schedule::CREATE_TOOL || self.brief_run(&attempt).await?.is_some() {
                return Ok(None);
            }
            self.refused_destination(&attempt, &args).await
        })
    }

    fn refusal(
        &self,
        attempt: Attempt,
        tool: ToolId,
        args: JsonPayload,
    ) -> Reply<'_, Option<CliRefusal>> {
        Box::pin(async move {
            let ctx = self.parts.ledger.context(attempt.clone()).await?;
            // Host-reserved tool: always `UnknownTool` to models.
            if tool.0 == schedule::DELIVER_TOOL {
                return Ok(Some(CliRefusal::UnknownTool));
            }
            // Delegation is validated directly by the front, not the catalog.
            if tool.0 == DELEGATE_TOOL {
                return Ok(None);
            }
            let pinned = self
                .parts
                .catalog
                .lookup(&attempt.profile, &ctx.work.revision)
                .ok_or(Error::Unavailable)?;
            // Built-in tools are outside the catalog; only argument validation is deterministic here.
            if tool.0 == SHARE_TOOL {
                return Ok(share::judged(&args));
            }
            if tool.0 == bot_core::builtin::TOOL_SEARCH_TOOL {
                return Ok(super::tool_search::judged(&args));
            }
            if tool.0 == bot_core::builtin::MATH_EVAL_TOOL {
                return Ok(super::math::judged(&args));
            }
            if super::knowledge::is_builtin(&tool.0) {
                return Ok(super::knowledge::judged(&tool.0, &args));
            }
            if memory::is_builtin(&tool.0) {
                return Ok(memory::judged(&tool.0, &args));
            }
            if schedule::is_builtin(&tool.0) {
                return Ok(schedule::judged(
                    &tool.0,
                    &args,
                    &pinned.timezone,
                    self.parts.clock.now(),
                ));
            }
            let builtin = bot_core::builtin::manage_tool(&tool.0)
                .or_else(|| bot_core::builtin::access_tool(&tool.0));
            if let Some(spec) = builtin {
                let decl = spec.declaration();
                return match self.parts.sealer.seal(&decl, &args) {
                    Ok(_) => Ok(None),
                    Err(Error::Invalid) => Ok(Some(CliRefusal::Invalid)),
                    Err(error) => Err(error),
                };
            }
            let Some(declared) = find_tool(&pinned, &ctx.agent, &tool) else {
                return Ok(Some(CliRefusal::UnknownTool));
            };
            match self.parts.sealer.seal(declared, &args) {
                Ok(_) => Ok(None),
                Err(Error::Invalid) => Ok(Some(CliRefusal::Invalid)),
                Err(error) => Err(error),
            }
        })
    }
}
