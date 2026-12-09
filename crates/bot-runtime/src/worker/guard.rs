//! Worker L1 hard-floor guardrail loop: deterministic scrub, trusted-only check, 1x guided rewrite, salvage, and fail-closed pre-send gate.

use super::{Worker, control::Control, span::RunSpan};
use crate::{
    context::Assembled,
    model::{CallEnd, Exchange, Message, ModelRequest, ModelRunner, ModelStep, Role},
};
use bot_core::{
    guard::{GuardEvidence, GuardVerdict},
    state::RunContext,
    trace::{SpanKind, key, now_nano},
};

/// Builds trusted-only evidence from verified knowledge docs and completed tool results (never user text).
pub(super) fn build_evidence(assembled: &Assembled, exchanges: &[Exchange]) -> GuardEvidence {
    let mut trusted_tool_results = Vec::new();
    for exchange in exchanges {
        for call in &exchange.calls {
            if let CallEnd::Done(payload) = &call.end {
                trusted_tool_results.push(payload.0.clone());
            }
        }
    }
    let recent_bot_turns: Vec<String> = assembled
        .conversation
        .iter()
        .rev()
        .filter(|m| m.role == Role::Assistant)
        .take(3)
        .map(|m| m.text.clone())
        .collect();
    // Kept strictly separate from `trusted_docs`/`trusted_tool_results`; consulted only when
    // `facts.allow_user_stated_currency` is explicitly enabled in `guard.yaml`.
    let user_messages: Vec<String> = assembled
        .conversation
        .iter()
        .filter(|m| m.role == Role::User)
        .map(|m| m.text.clone())
        .collect();
    GuardEvidence {
        trusted_docs: assembled.trusted_knowledge.clone(),
        trusted_tool_results,
        recent_bot_turns,
        user_messages,
    }
}

impl Worker {
    /// Runs L1 guard verification (`scrub -> check -> optional 1x guided rewrite -> salvage -> pre-send`).
    ///
    /// Returns verified outbound text; on persistent failure, swaps fail-closed to the configured fallback
    /// and emits ONLY PII-safe violation codes to trace spans.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn guard_reply(
        &self,
        ctx: &RunContext,
        control: &Control,
        span: &RunSpan,
        assembled: &Assembled,
        exchanges: &[Exchange],
        runner: Option<&dyn ModelRunner>,
        raw_text: String,
    ) -> String {
        let Some(guard) = &self.guard else {
            return raw_text;
        };
        let profile = &ctx.attempt.profile;
        let agent = &ctx.agent;
        if !guard.enabled(profile, agent) {
            return raw_text;
        }
        let started = now_nano();
        let evidence = build_evidence(assembled, exchanges);

        // 1. Deterministic pre-verify scrub + first-pass L1 check.
        let mut candidate = guard.scrub(profile, agent, &raw_text).text;
        let mut report = guard.check_draft(profile, agent, &candidate, &evidence);
        let mut rewrote = false;

        // 2. One guided rewrite turn (step runners only, no tools exposed so zero duplicate side effects).
        if !report.ok
            && let Some(model) = runner
            && !control.stopped()
            && !report.repair_prompt.is_empty()
        {
            rewrote = true;
            let mut rewrite_conv = assembled.conversation.clone();
            rewrite_conv.push(Message {
                role: Role::Assistant,
                speaker: None,
                text: candidate.clone(),
            });
            rewrite_conv.push(Message {
                role: Role::User,
                speaker: None,
                text: report.repair_prompt.clone(),
            });
            let req = ModelRequest {
                attempt: ctx.attempt.clone(),
                model: assembled.model.clone(),
                system: assembled.system.clone(),
                conversation: rewrite_conv,
                tools: Vec::new(),
                exchanges: exchanges.to_vec(),
                limits: self.cfg.limits,
                cancel: control.signal(),
                builtin: assembled.builtin.clone(),
                relay: None,
                session: None,
            };
            if let Ok(ModelStep::Final { text: revised, .. }) = model.step(req).await {
                let scrubbed = guard.scrub(profile, agent, &revised);
                candidate = scrubbed.text;
                report = guard.check_draft(profile, agent, &candidate, &evidence);
            }
        }

        // 3. Structure-preserving sentence salvage ONLY when zero hard violations remain.
        if !report.ok
            && !report.has_hard_violation
            && let Some(salvaged) = guard.salvage(profile, agent, &candidate, &evidence)
        {
            candidate = salvaged;
        }

        // 4. Final fail-closed pre-send gate.
        let (final_text, outcome, codes) =
            match guard.check_pre_send(profile, agent, &candidate, &evidence) {
                GuardVerdict::Allow(clean) => {
                    let tag = if rewrote { "rewritten_ok" } else { "ok" };
                    (clean, tag, Vec::new())
                }
                GuardVerdict::Block {
                    fallback,
                    violation_codes,
                } => (fallback, "blocked", violation_codes),
            };

        let mut rec = span
            .child("guard", "l1", "worker.guard")
            .kind(SpanKind::Internal)
            .started_at(started)
            .attr(key::BOT_GUARD_OUTCOME, outcome.to_owned());
        if !codes.is_empty() {
            rec = rec.attr(key::BOT_GUARD_CODES, codes.join(","));
        }
        span.emit(rec);
        final_text
    }
}
