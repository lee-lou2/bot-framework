//! Agent-target run execution: context assembly, `Loop` and checkpointed `Step` model turns, and answer packing.

use super::{
    Flow, Worker,
    calls::Ran,
    checkpoint::{self, Planned, TurnUsage},
    compact::{compacted_request, has_children, model_error, step_usage},
    control::Control,
    interrupted,
    session::RunSession,
    span::RunSpan,
};
use crate::{
    context::{self, Assembled, ContextError, ContextInput},
    model::{DoneCall, Exchange, Limits, ModelError, ModelMeta, ModelRunner, ModelStep, Session},
};
use bot_core::{
    attachments,
    command::{Failure, Finish, JsonPayload, RunOutcome, Step},
    guard::GuardResultMeta,
    id::{AgentId, Generation},
    port::Error,
    profile::{DEFAULT_TOOL_CALL_SECS, MAX_TOOL_CALL_SECS, Snapshot},
    state::{ConversationKind, RunContext},
    trace::{SpanKind, key, now_nano},
};
use serde_json::json;
use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, SystemTime},
};

const MAX_ANSWER_CHARS: usize = 12_000;
/// Leaves room for the primary reply within the store's 16-answer cap.
const MAX_ATTACHMENT_ANSWERS: usize = 15;
const MAX_STATE_BYTES: usize = 256 * 1024;

/// Only root push conversations (Slack channel/DM) split inline `<attachment>` blocks; child runs and CLI/HTTP preserve raw text.
fn splits_attachments(ctx: &RunContext) -> bool {
    ctx.root == ctx.attempt.run
        && matches!(
            ctx.conversation.kind,
            ConversationKind::Channel | ConversationKind::Direct
        )
}

fn answer(
    ctx: &RunContext,
    text: &str,
    mut outcome: RunOutcome,
    usage_whole: bool,
    guard_meta: Option<GuardResultMeta>,
) -> Flow {
    let text = text.trim();
    if text.is_empty() {
        return Flow::Fail(Failure::Permanent("empty_answer"));
    }
    let (body, files) = if splits_attachments(ctx) {
        attachments::split(text)
    } else {
        (text.to_owned(), Vec::new())
    };
    let body = body.trim();
    if body.is_empty() {
        return Flow::Fail(Failure::Permanent("empty_answer"));
    }
    let clipped: String = body.chars().take(MAX_ANSWER_CHARS).collect();
    outcome.truncated |= clipped.len() < body.len();
    let (extra, extra_truncated) = attachments::pack_answers(&files, MAX_ATTACHMENT_ANSWERS);
    outcome.truncated |= extra_truncated;
    if !usage_whole {
        outcome.usage = None;
    }
    let answer_body = JsonPayload(json!({ "text": clipped }).to_string());
    let result = match guard_meta {
        None => answer_body.clone(),
        Some(meta) => JsonPayload(json!({ "text": clipped, "guard": meta }).to_string()),
    };
    let mut answers = Vec::with_capacity(1 + extra.len());
    answers.push(answer_body);
    answers.extend(extra);
    Flow::Done(Finish { result, answers }, outcome)
}

/// Stretches CLI loop idle/total budgets when the agent declares tools with `timeout_secs` above the 60s default.
fn loop_limits(base: Limits, snapshot: &Snapshot, agent: &AgentId) -> Limits {
    let max_tool_secs = snapshot
        .agents
        .get(agent)
        .into_iter()
        .flat_map(|a| a.skills.values())
        .flat_map(|s| s.tools.values())
        .filter_map(|t| t.timeout_secs)
        .max()
        .unwrap_or(0)
        .min(MAX_TOOL_CALL_SECS);
    if max_tool_secs <= DEFAULT_TOOL_CALL_SECS {
        return base;
    }
    let tool = Duration::from_secs(u64::from(max_tool_secs));
    Limits {
        idle: base.idle.max(tool + Duration::from_secs(60)),
        total: base.total.max(tool + Duration::from_secs(300)),
        ..base
    }
}

impl Worker {
    pub(super) async fn agent(&self, ctx: &RunContext, control: &Control, span: &RunSpan) -> Flow {
        let attempt = &ctx.attempt;
        let Some(snapshot) = self
            .deps
            .catalog
            .lookup(&attempt.profile, &ctx.work.revision)
        else {
            return Flow::Fail(Failure::Transient("unknown_revision"));
        };
        if let Some(flow) = interrupted(control) {
            return flow;
        }
        if let Some(guard) = &self.guard {
            let user_text = context::raw_user_text(ctx);
            let rev = &ctx.work.revision;
            if let Some(hit) = guard.check_input(&attempt.profile, rev, &ctx.agent, &user_text) {
                let started = now_nano();
                let scrubbed = guard
                    .scrub(&attempt.profile, rev, &ctx.agent, &hit.response)
                    .text;
                let ev = bot_core::guard::GuardEvidence {
                    user_messages: vec![user_text],
                    ..Default::default()
                };
                if let bot_core::guard::GuardVerdict::Allow(clean) =
                    guard.check_pre_send(&attempt.profile, rev, &ctx.agent, &scrubbed, &ev)
                {
                    let rec = span
                        .child("guard", "l1", "worker.guard")
                        .kind(SpanKind::Internal)
                        .started_at(started)
                        .attr(key::BOT_GUARD_OUTCOME, "input_routed".to_owned())
                        .attr(key::BOT_GUARD_CODES, hit.code.clone());
                    span.emit(rec);
                    let meta = GuardResultMeta {
                        outcome: "input_routed".to_owned(),
                        route_code: Some(hit.code),
                        ..Default::default()
                    };
                    return answer(ctx, &clean, RunOutcome::default(), true, Some(meta));
                }
            }
        }
        // Nothing of the conversation is read for a brief agent, so nothing of it can reach the model or taint the run.
        let brief = snapshot.is_brief(&ctx.agent);
        let query = context::query_text(ctx);
        // Untrusted API chat roots carry the full caller-supplied conversation; never mix server history.
        let history_fut = async {
            if brief || context::is_chat(ctx) {
                Ok(Vec::new())
            } else {
                self.deps
                    .runs
                    .history(attempt.clone(), self.cfg.history_turns.saturating_add(1))
                    .await
            }
        };
        let (history_res, memory_res, preferences_res) = tokio::join!(
            history_fut,
            async {
                if brief {
                    Ok(Vec::new())
                } else {
                    self.recall_memory(attempt, query.clone()).await
                }
            },
            async {
                if brief {
                    Ok(Vec::new())
                } else {
                    self.deps.memory.preferences(attempt.clone()).await
                }
            }
        );
        let mut history = match history_res {
            Ok(turns) => turns,
            Err(Error::Stale | Error::Denied | Error::Missing) => return Flow::Lost,
            Err(_) => return Flow::Fail(Failure::Transient("history_unavailable")),
        };
        let memory = match memory_res {
            Ok(hits) => hits,
            Err(Error::Stale | Error::Denied | Error::Missing) => return Flow::Lost,
            Err(_) => Vec::new(),
        };
        let preferences = match preferences_res {
            Ok(hits) => hits,
            Err(Error::Stale | Error::Denied | Error::Missing) => return Flow::Lost,
            Err(_) => Vec::new(),
        };
        // One exchange more than shown tells whether older ones exist.
        let shown = self.cfg.history_turns as usize * 2;
        let history_cut = history.len() > shown;
        history.drain(..history.len().saturating_sub(shown));
        let now = SystemTime::now();
        let knowledge_ctx = match &self.knowledge {
            Some(kb) => {
                let scope = snapshot
                    .agents
                    .get(&ctx.agent)
                    .and_then(|a| a.env.get("BOT_KNOWLEDGE_SCOPE"))
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .or(ctx.intake.knowledge_scope.as_deref());
                let as_of = context::local_date(now, &snapshot.timezone);
                match kb.context_for(&attempt.profile, &ctx.agent, scope, &as_of) {
                    Ok(kctx) => kctx,
                    Err(Error::Denied | Error::Invalid) => {
                        return Flow::Fail(Failure::Permanent("knowledge_scope_denied"));
                    }
                    Err(Error::Stale | Error::Missing) => return Flow::Lost,
                    Err(_) => return Flow::Fail(Failure::Transient("knowledge_unavailable")),
                }
            }
            None => None,
        };
        let mut assembled = match context::assemble_with_knowledge(
            &ContextInput {
                snapshot: &snapshot,
                run: ctx,
                history: &history,
                history_cut,
                memory: &memory,
                preferences: &preferences,
                now,
            },
            knowledge_ctx.as_ref(),
        ) {
            Ok(assembled) => assembled,
            Err(ContextError::UnknownAgent(_)) => {
                return Flow::Fail(Failure::Permanent("unknown_agent"));
            }
            Err(ContextError::NotAnAgentRun) => {
                return Flow::Fail(Failure::Permanent("invalid_target"));
            }
            Err(ContextError::InvalidChat) => {
                return Flow::Fail(Failure::Permanent("invalid_chat"));
            }
        };
        let envelope_nonce = self
            .guard
            .as_ref()
            .and_then(|g| g.envelope_namespace(&attempt.profile, &ctx.work.revision, &ctx.agent))
            .map(|ns| {
                let nonce = bot_core::guard::fresh_nonce();
                assembled.system.push_str(super::guard::OUTPUT_ENVELOPE_MARKER);
                assembled.system.push_str(&format!(
                    "Wrap your private reasoning inside `<{ns}-internal-{nonce}>...</{ns}-internal-{nonce}>` \
                     and wrap your final customer-facing reply inside `<{ns}-customer-{nonce}>...</{ns}-customer-{nonce}>`. \
                     Include each tag pair exactly once and never emit tags inside the customer section."
                ));
                nonce
            });
        let flow = self
            .run_with_fallback(
                ctx,
                control,
                span,
                &snapshot,
                assembled,
                envelope_nonce.as_deref(),
            )
            .await;
        // A brief agent's request may carry hostile text, so nothing of it is ever saved to memory.
        if !brief && matches!(flow, Flow::Done(..)) {
            // Preferences too, so a restated one supersedes instead of piling up.
            let mut known = memory;
            known.extend(
                preferences
                    .into_iter()
                    .filter(|p| !known.iter().any(|m| m.id == p.id))
                    .collect::<Vec<_>>(),
            );
            self.auto_capture_memory(ctx, &snapshot.revision, &query, &known)
                .await;
        }
        flow
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn loop_run(
        &self,
        ctx: &RunContext,
        control: &Control,
        span: &RunSpan,
        snapshot: &Arc<Snapshot>,
        runner: &dyn ModelRunner,
        assembled: Assembled,
        attempt_index: usize,
        envelope_nonce: Option<&str>,
    ) -> Flow {
        let alias = assembled.model.clone();
        // Dropping `grant` when this function exits revokes only this attempt's relay token.
        let grant = self
            .deps
            .relays
            .open(&ctx.attempt, &ctx.agent, &assembled.model);
        let session = grant.as_ref().map(|g| {
            Session(Arc::new(RunSession::new(
                self.clone(),
                ctx.clone(),
                snapshot.clone(),
                &g.channel.name,
            )))
        });
        let limits = loop_limits(self.cfg.limits, snapshot, &ctx.agent);
        let request = assembled.clone().into_request(
            ctx.attempt.clone(),
            Vec::new(),
            limits,
            control.signal(),
            grant.as_ref().map(|g| g.channel.clone()),
            session,
        );
        let started = now_nano();
        let meta = runner.meta(&alias);
        let result = runner.step(request).await;
        self.model_span(span, attempt_index, &alias, meta.as_ref(), started, &result);
        match result {
            Ok(ModelStep::Final { text, outcome, .. }) => {
                let extra_results = if self.guard.as_ref().is_some_and(|g| {
                    g.enabled(&ctx.attempt.profile, &ctx.work.revision, &ctx.agent)
                }) {
                    match self.deps.ledger.done_results(ctx.attempt.clone()).await {
                        Ok(results) => results,
                        Err(Error::Stale | Error::Denied | Error::Missing) => return Flow::Lost,
                        Err(_) => return Flow::Fail(Failure::Transient("ledger_unavailable")),
                    }
                } else {
                    Vec::new()
                };
                let (verified, guard_meta) = self
                    .guard_reply(
                        ctx,
                        control,
                        span,
                        &assembled,
                        &[],
                        &extra_results,
                        None,
                        envelope_nonce,
                        text,
                    )
                    .await;
                answer(
                    ctx,
                    &verified,
                    outcome,
                    ctx.attempt.generation == Generation(1),
                    guard_meta,
                )
            }
            Ok(ModelStep::Calls { .. }) => Flow::Fail(Failure::Permanent("invalid_model_output")),
            Err(error) => model_error(control, error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn step_run(
        &self,
        ctx: &RunContext,
        control: &Control,
        span: &RunSpan,
        snapshot: &Snapshot,
        runner: &dyn ModelRunner,
        assembled: Assembled,
        envelope_nonce: Option<&str>,
    ) -> Flow {
        let Some(restored) = checkpoint::restore(&ctx.work.steps) else {
            return Flow::Fail(Failure::Permanent("corrupt_checkpoint"));
        };
        let mut exchanges = restored.done;
        let mut planned = restored.planned;
        let mut usages = restored.usages;
        loop {
            if let Some(flow) = interrupted(control) {
                return flow;
            }
            let turn = exchanges.len();
            if turn >= self.cfg.max_turns {
                return Flow::Fail(Failure::Permanent("too_many_turns"));
            }
            let plan = match planned.take() {
                Some(plan) => plan,
                None => {
                    let request = assembled.clone().into_request(
                        ctx.attempt.clone(),
                        exchanges.clone(),
                        self.cfg.limits,
                        control.signal(),
                        None,
                        None,
                    );
                    let started = now_nano();
                    let meta = runner.meta(&assembled.model);
                    let mut result = runner.step(request).await;
                    if matches!(
                        result,
                        Err(ModelError::Failed {
                            code: "context_limit",
                            ..
                        })
                    ) && let Some(compact_req) = compacted_request(
                        &assembled,
                        &exchanges,
                        ctx.attempt.clone(),
                        self.cfg.limits,
                        control.signal(),
                    ) {
                        // In-memory projection only: persisted `end-*` checkpoints stay immutable.
                        result = runner.step(compact_req).await;
                    }
                    self.model_span(
                        span,
                        turn,
                        &assembled.model,
                        meta.as_ref(),
                        started,
                        &result,
                    );
                    match result {
                        Ok(ModelStep::Final { text, outcome, .. }) => {
                            let (verified, guard_meta) = self
                                .guard_reply(
                                    ctx,
                                    control,
                                    span,
                                    &assembled,
                                    &exchanges,
                                    &[],
                                    Some(runner),
                                    envelope_nonce,
                                    text,
                                )
                                .await;
                            let total = step_usage(
                                &usages,
                                exchanges.len(),
                                has_children(ctx, &exchanges),
                                outcome.usage,
                                ctx.attempt.generation == Generation(1),
                            );
                            return answer(
                                ctx,
                                &verified,
                                RunOutcome {
                                    usage: total,
                                    ..outcome
                                },
                                true,
                                guard_meta,
                            );
                        }
                        Ok(ModelStep::Calls {
                            text,
                            calls,
                            measured,
                            state,
                            ..
                        }) => {
                            let ids: HashSet<&str> =
                                calls.iter().map(|c| c.call.0.as_str()).collect();
                            if calls.is_empty() || ids.len() != calls.len() || ids.contains("") {
                                return Flow::Fail(Failure::Permanent("invalid_model_output"));
                            }
                            if state.as_ref().is_some_and(|s| s.len() > MAX_STATE_BYTES) {
                                return Flow::Fail(Failure::Permanent("invalid_model_output"));
                            }
                            let usage = measured.map_or(TurnUsage::Unreported, TurnUsage::Reported);
                            let plan = Planned {
                                text,
                                calls,
                                usage,
                                state,
                            };
                            // Checkpoint the plan before running calls so retries reuse identical call IDs.
                            if let Err(flow) = self
                                .checkpoint(
                                    ctx,
                                    Step {
                                        key: checkpoint::plan_key(turn),
                                        body: plan.to_payload(),
                                    },
                                )
                                .await
                            {
                                return flow;
                            }
                            usages.push(usage);
                            plan
                        }
                        Err(error) => return model_error(control, error),
                    }
                }
            };
            let mut done = Vec::with_capacity(plan.calls.len());
            for call in &plan.calls {
                if let Some(flow) = interrupted(control) {
                    return flow;
                }
                let end = match self
                    .run_planned_call(ctx, Some(control.released()), snapshot, span, call)
                    .await
                {
                    Ok(Ran::End(end)) => end,
                    Ok(Ran::Refused(reason)) => crate::model::CallEnd::Failed(reason.word().into()),
                    Ok(Ran::Parked) => return Flow::Parked,
                    Err(flow) => return flow,
                };
                done.push(DoneCall {
                    call: call.call.clone(),
                    tool: call.tool.clone(),
                    args: call.args.clone(),
                    end,
                });
            }
            let exchange = Exchange {
                text: plan.text,
                calls: done,
                state: plan.state,
            };
            if let Err(flow) = self
                .checkpoint(
                    ctx,
                    Step {
                        key: checkpoint::end_key(turn),
                        body: exchange.to_payload(),
                    },
                )
                .await
            {
                return flow;
            }
            exchanges.push(exchange);
        }
    }

    pub(super) async fn checkpoint(&self, ctx: &RunContext, step: Step) -> Result<(), Flow> {
        match self.deps.runs.checkpoint(ctx.attempt.clone(), step).await {
            Ok(()) => Ok(()),
            Err(Error::Stale | Error::Denied | Error::Missing) => Err(Flow::Lost),
            Err(Error::Conflict) => Err(Flow::Fail(Failure::Permanent("checkpoint_conflict"))),
            Err(Error::Invalid) => Err(Flow::Fail(Failure::Permanent("invalid_checkpoint"))),
            Err(Error::Unavailable | Error::RateLimited) => {
                Err(Flow::Fail(Failure::Transient("checkpoint_unavailable")))
            }
        }
    }

    fn model_span(
        &self,
        span: &RunSpan,
        turn: usize,
        alias: &str,
        meta: Option<&ModelMeta>,
        started: u64,
        result: &Result<ModelStep, ModelError>,
    ) {
        let mut record = span
            .child("model", &turn.to_string(), "worker.model")
            .kind(SpanKind::Client)
            .started_at(started)
            .attr(key::GEN_AI_OPERATION_NAME, "chat")
            .attr(key::GEN_AI_REQUEST_MODEL, alias.to_owned());
        if let Some(meta) = meta {
            record = record.attr(key::GEN_AI_PROVIDER_NAME, meta.provider);
            if result.is_ok() {
                record = record.attr(key::GEN_AI_RESPONSE_MODEL, meta.model.clone());
            }
        }
        match result {
            Ok(ModelStep::Final { usage, .. } | ModelStep::Calls { usage, .. }) => {
                if usage.input_tokens > 0 {
                    record = record.attr(key::GEN_AI_USAGE_INPUT_TOKENS, usage.input_tokens);
                }
                if usage.output_tokens > 0 {
                    record = record.attr(key::GEN_AI_USAGE_OUTPUT_TOKENS, usage.output_tokens);
                }
            }
            Err(error) => record = record.fail(error.code()),
        }
        span.emit(record);
    }
}

#[cfg(test)]
#[path = "agent_tests.rs"]
mod tests;
