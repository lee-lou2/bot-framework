//! Built-in `math.eval` broker handler for deterministic scaled-decimal arithmetic.
//!
//! Enforces dual-revision scope authorization, records an audited read call in the ledger,
//! and executes pure arithmetic in-process with zero external side effects.

use super::{BrokerService, call::Note};
use bot_core::{
    builtin::{MATH_EVAL, MATH_EVAL_TOOL, REVISION},
    canon::{canonicalize, sha256},
    cli::CliRefusal,
    command::{CallResult, JsonPayload, ToolCall},
    id::*,
    ledger::{CallPhase, FinishCall, Outcome, StartCall},
    math::{self, RoundMode},
    port::Error,
    scope::authorize,
    state::Risk,
};
use serde_json::{Value, json};

struct MathArgs {
    expression: String,
    round: RoundMode,
    sha256: [u8; 32],
}

pub(in crate::service) fn judged(args: &JsonPayload) -> Option<CliRefusal> {
    parse_args(args).is_err().then_some(CliRefusal::Invalid)
}

fn parse_args(raw: &JsonPayload) -> Result<MathArgs, Error> {
    let value = bot_core::json::parse(&raw.0).ok_or(Error::Invalid)?;
    let obj = value.as_object().ok_or(Error::Invalid)?;
    if !obj
        .keys()
        .all(|k| matches!(k.as_str(), "expression" | "round"))
    {
        return Err(Error::Invalid);
    }
    let expression = obj
        .get("expression")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|e| !e.is_empty() && e.len() <= 256 && !e.contains('\0'))
        .ok_or(Error::Invalid)?
        .to_owned();
    let round_str = match obj.get("round") {
        None => None,
        Some(v) => Some(v.as_str().ok_or(Error::Invalid)?),
    };
    let round = RoundMode::parse(round_str).map_err(|_| Error::Invalid)?;
    let round_name = match round {
        RoundMode::None => "none",
        RoundMode::Floor => "floor",
        RoundMode::Ceil => "ceil",
        RoundMode::HalfUp => "round",
    };
    let canonical = canonicalize(&json!({ "expression": expression, "round": round_name }))
        .ok_or(Error::Invalid)?;
    Ok(MathArgs {
        expression,
        round,
        sha256: sha256(&canonical),
    })
}

impl BrokerService {
    pub(super) async fn math_eval_flow(
        &self,
        req: ToolCall,
        note: &mut Note,
    ) -> Result<CallResult, Error> {
        let ToolCall {
            attempt,
            call,
            tool,
            args,
        } = req;
        note.risk = Some(Risk::Read);
        note.revision = Some(REVISION.to_owned());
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
        let decl = MATH_EVAL.declaration();
        if let Err(denial) = authorize(&decl.scopes, &ctx, &current, &pinned) {
            let _ = self
                .note(
                    &attempt.profile,
                    &ctx.principal,
                    "call.deny",
                    &tool,
                    None,
                    denial.code(),
                )
                .await;
            return Err(Error::Denied);
        }
        let parsed = match parse_args(&args) {
            Ok(parsed) => parsed,
            Err(error) => {
                let _ = self
                    .note(
                        &attempt.profile,
                        &ctx.principal,
                        "call.invalid",
                        &tool,
                        None,
                        "args",
                    )
                    .await;
                return Err(error);
            }
        };
        if let Some(record) = self
            .parts
            .ledger
            .lookup(attempt.clone(), call.clone())
            .await?
        {
            if record.tool != tool || record.args_sha256 != parsed.sha256 {
                return Err(Error::Conflict);
            }
            if let CallPhase::Done(result) = record.phase {
                self.revision_current(&attempt, &current).await?;
                return Ok(CallResult::Done(result));
            }
        }
        let record = self
            .parts
            .ledger
            .begin(attempt.clone(), call.clone(), tool.clone(), parsed.sha256)
            .await?;
        match &record.phase {
            CallPhase::Done(result) => {
                self.revision_current(&attempt, &current).await?;
                return Ok(CallResult::Done(result.clone()));
            }
            CallPhase::Denied => return Err(Error::Denied),
            CallPhase::Open { .. } => {}
            CallPhase::Started { .. } | CallPhase::Held { .. } => {
                return Ok(CallResult::Held(call));
            }
        }
        let _slot = self
            .limiter
            .admit(&attempt.profile, &ctx.principal)
            .map_err(|_| Error::RateLimited)?;
        let start = StartCall {
            checked_revision: current.revision.clone(),
            risk: Risk::Read,
            tool_revision: Revision(REVISION.into()),
            attempt: attempt.clone(),
            call: call.clone(),
            approval: None,
            private_recall: ctx.private_memory_read,
            owner: format!("math.{}.{}.{}", attempt.run.0, attempt.generation.0, call.0),
        };
        self.parts.ledger.start(start).await?;
        let payload = match math::eval(&parsed.expression, parsed.round) {
            Ok(res) => JsonPayload(
                json!({
                    "result": res.result,
                    "formatted": res.formatted,
                })
                .to_string(),
            ),
            Err(code) => JsonPayload(
                json!({
                    "isError": true,
                    "error": code,
                })
                .to_string(),
            ),
        };
        self.parts
            .ledger
            .finish(FinishCall {
                attempt: attempt.clone(),
                call: call.clone(),
                outcome: Outcome::Done(payload.clone()),
            })
            .await?;
        self.revision_current(&attempt, &current).await?;
        let _ = self
            .note(
                &attempt.profile,
                &ctx.principal,
                "call.done",
                &ToolId(MATH_EVAL_TOOL.into()),
                None,
                "ok",
            )
            .await;
        Ok(CallResult::Done(payload))
    }
}
