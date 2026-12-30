//! Worker L1 hard-floor guardrail loop: optional nonce-envelope extraction, deterministic scrub, trusted-only check, 1x guided rewrite, L2 reviewer with `on_error` policy, salvage, and fail-closed pre-send gate.

use super::{
    Worker,
    control::Control,
    guard_evidence::{build_evidence, format_tool_evidence, normalize_structured_json},
    span::RunSpan,
};
use crate::{
    context::Assembled,
    model::{Exchange, Limits, Message, ModelRequest, ModelRunner, ModelStep, Role, RunnerKind},
};
use bot_core::{
    command::JsonPayload,
    guard::{GuardPort, GuardResultMeta, GuardVerdict, ReviewerDecision, ReviewerOnError},
    state::RunContext,
    trace::{SpanKind, key, now_nano},
};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

pub(crate) use super::guard_evidence::ReviewerBreaker;

pub(super) const OUTPUT_ENVELOPE_MARKER: &str = "\n\n## Output Envelope\n";
const MIN_REVIEWER_TIMEOUT_SECS: u64 = 5;
const MAX_REVIEWER_TIMEOUT_SECS: u64 = 120;
const DEFAULT_FALLBACK: &str = "We are checking the exact details and will follow up shortly.";

fn record_reviewer_failure(
    on_error: ReviewerOnError,
    status: &mut Option<&'static str>,
    blocked: &mut bool,
    breaker_open: bool,
) {
    match on_error {
        ReviewerOnError::FailOpen => {
            *status = Some(if breaker_open {
                "circuit_open"
            } else {
                "failed_open"
            });
        }
        ReviewerOnError::Abstain => {
            *status = Some("abstained");
        }
        ReviewerOnError::FailClosed => {
            *status = Some("failed_closed");
            *blocked = true;
        }
    }
}

/// Returns true if `text` contains any `<...-(internal|customer)...>` envelope-shaped tag.
fn contains_envelope_tag(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(open) = rest.find('<') {
        rest = &rest[open + 1..];
        let Some(close) = rest.find('>') else {
            break;
        };
        let tag = rest[..close].trim().trim_start_matches('/');
        if tag.contains("-internal") || tag.contains("-customer") {
            return true;
        }
        rest = &rest[close + 1..];
    }
    false
}

/// Extracts or verifies customer-only text from a guided rewrite when nonce envelopes are active.
/// If the model re-wrapped its output in valid envelope tags, extracts only the customer section;
/// if any malformed or cross-namespace envelope tag remains, rejects the rewrite fail-closed.
fn sanitize_enveloped_rewrite(
    guard: &dyn GuardPort,
    ctx: &RunContext,
    envelope_nonce: Option<&str>,
    revised: String,
) -> Option<String> {
    let Some(nonce) = envelope_nonce else {
        return Some(revised);
    };
    let profile = &ctx.attempt.profile;
    let rev = &ctx.work.revision;
    let agent = &ctx.agent;
    if guard.envelope_namespace(profile, rev, agent).is_none() {
        return Some(revised);
    }
    if contains_envelope_tag(&revised) {
        return guard
            .extract_envelope(profile, rev, agent, &revised, nonce)
            .ok();
    }
    Some(revised)
}

impl Worker {
    /// Runs a single zero-tool guided rewrite on the primary model, stripping inline images and
    /// any `## Output Envelope` instruction so repairs produce clean customer-facing text only.
    #[allow(clippy::too_many_arguments)]
    async fn run_guided_rewrite(
        &self,
        ctx: &RunContext,
        control: &Control,
        assembled: &Assembled,
        exchanges: &[Exchange],
        model: &dyn ModelRunner,
        envelope_nonce: Option<&str>,
        candidate: &str,
        repair_prompt: &str,
    ) -> Option<String> {
        let mut rewrite_conv: Vec<Message> = assembled
            .conversation
            .iter()
            .map(|m| Message {
                role: m.role,
                speaker: m.speaker.clone(),
                text: m.text.clone(),
                images: Vec::new(),
            })
            .collect();
        if let Some(tool_evidence) =
            format_tool_evidence(exchanges, self.cfg.limits.tool_result_chars)
        {
            rewrite_conv.push(Message {
                role: Role::User,
                speaker: None,
                text: tool_evidence,
                images: Vec::new(),
            });
        }
        if !candidate.trim().is_empty() {
            rewrite_conv.push(Message {
                role: Role::Assistant,
                speaker: None,
                text: candidate.to_owned(),
                images: Vec::new(),
            });
        }
        rewrite_conv.push(Message {
            role: Role::User,
            speaker: None,
            text: repair_prompt.to_owned(),
            images: Vec::new(),
        });
        let system = if envelope_nonce.is_some() {
            assembled
                .system
                .split(OUTPUT_ENVELOPE_MARKER)
                .next()
                .unwrap_or(&assembled.system)
                .to_owned()
        } else {
            assembled.system.clone()
        };
        let req = ModelRequest {
            attempt: ctx.attempt.clone(),
            model: assembled.model.clone(),
            system,
            conversation: rewrite_conv,
            tools: Vec::new(),
            exchanges: Vec::new(),
            limits: self.cfg.limits,
            cancel: control.signal(),
            builtin: BTreeSet::new(),
            relay: None,
            session: None,
        };
        match model.step(req).await {
            Ok(ModelStep::Final { text: revised, .. }) => Some(revised),
            Ok(ModelStep::Calls { .. }) => {
                tracing::warn!(
                    profile = %ctx.attempt.profile.0,
                    agent = %ctx.agent.0,
                    "guard rewrite unexpectedly returned tool calls"
                );
                None
            }
            Err(err) => {
                tracing::warn!(
                    profile = %ctx.attempt.profile.0,
                    agent = %ctx.agent.0,
                    code = err.code(),
                    transient = err.transient(),
                    "guard rewrite step failed"
                );
                None
            }
        }
    }

    /// Runs L1 guard verification (`[envelope] -> scrub -> check -> optional 1x guided rewrite -> optional L2 reviewer -> salvage -> pre-send`).
    ///
    /// Returns verified outbound text plus optional PII-safe `GuardResultMeta` (only when guard is enabled).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn guard_reply(
        &self,
        ctx: &RunContext,
        control: &Control,
        span: &RunSpan,
        assembled: &Assembled,
        exchanges: &[Exchange],
        extra_tool_results: &[JsonPayload],
        runner: Option<&dyn ModelRunner>,
        envelope_nonce: Option<&str>,
        raw_text: String,
    ) -> (String, Option<GuardResultMeta>) {
        let Some(guard) = &self.guard else {
            return (raw_text, None);
        };
        let profile = &ctx.attempt.profile;
        let rev = &ctx.work.revision;
        let agent = &ctx.agent;
        if !guard.enabled(profile, rev, agent) {
            return (raw_text, None);
        }
        let started = now_nano();

        // 0. Optional nonce-envelope extraction (fail-closed if configured and malformed/forged).
        let mut envelope_stripped = false;
        let working_text = if let Some(nonce) = envelope_nonce
            && guard.envelope_namespace(profile, rev, agent).is_some()
        {
            match guard.extract_envelope(profile, rev, agent, &raw_text, nonce) {
                Ok(customer) => {
                    envelope_stripped = true;
                    customer
                }
                Err(code) => {
                    let fallback = guard
                        .fallback_message(profile, rev, agent)
                        .unwrap_or_else(|| DEFAULT_FALLBACK.to_owned());
                    let rec = span
                        .child("guard", "l1", "worker.guard")
                        .kind(SpanKind::Internal)
                        .started_at(started)
                        .attr(key::BOT_GUARD_OUTCOME, "blocked".to_owned())
                        .attr(key::BOT_GUARD_CODES, code.to_owned());
                    span.emit(rec);
                    return (
                        fallback,
                        Some(GuardResultMeta {
                            outcome: "blocked".to_owned(),
                            route_code: None,
                            codes: vec![code.to_owned()],
                            reviewer: None,
                            envelope_stripped: false,
                        }),
                    );
                }
            }
        } else {
            raw_text
        };

        let evidence = build_evidence(ctx, assembled, exchanges, extra_tool_results);

        // 1. Deterministic pre-verify scrub + first-pass L1 check.
        let structured = guard.structured_output(profile, rev, agent);
        let mut candidate = guard.scrub(profile, rev, agent, &working_text).text;
        let mut report = guard.check_draft(profile, rev, agent, &candidate, &evidence);
        let mut rewrote = false;
        let mut reviewer_revised = false;
        let mut reviewer_status: Option<&'static str> = None;
        let mut reviewer_blocked = false;

        // 2. One L1 guided rewrite turn (step runners only, no tools exposed so zero duplicate side effects).
        if !report.ok
            && let Some(model) = runner
            && !control.stopped()
            && !report.repair_prompt.is_empty()
            && let Some(revised) = self
                .run_guided_rewrite(
                    ctx,
                    control,
                    assembled,
                    exchanges,
                    model,
                    envelope_nonce,
                    &candidate,
                    &report.repair_prompt,
                )
                .await
            && let Some(clean_revised) =
                sanitize_enveloped_rewrite(guard.as_ref(), ctx, envelope_nonce, revised)
        {
            let scrubbed = guard.scrub(profile, rev, agent, &clean_revised).text;
            let normalized = if structured {
                normalize_structured_json(&scrubbed)
            } else {
                Some(scrubbed)
            };
            if let Some(next_candidate) = normalized {
                rewrote = true;
                candidate = next_candidate;
                report = guard.check_draft(profile, rev, agent, &candidate, &evidence);
            } else {
                tracing::warn!(
                    profile = %profile.0,
                    agent = %agent.0,
                    "l1 guided rewrite broke structured JSON; keeping original draft"
                );
            }
        }

        // 3. Optional cross-family L2 reviewer when L1 passes (runs for both Step and VM Loop primary turns).
        let used_tools = !exchanges.is_empty() || !extra_tool_results.is_empty();
        if report.ok
            && !control.stopped()
            && let Some(plan) =
                guard.reviewer_plan(profile, rev, agent, &candidate, &evidence, used_tools)
        {
            let rev_runner = self
                .deps
                .models
                .runner(profile, &plan.model)
                .filter(|r| r.kind() == RunnerKind::Step);
            match rev_runner {
                None => {
                    tracing::warn!(
                        profile = %profile.0,
                        agent = %agent.0,
                        model = %plan.model,
                        on_error = ?plan.on_error,
                        "l2 reviewer model missing or non-step runner"
                    );
                    record_reviewer_failure(
                        plan.on_error,
                        &mut reviewer_status,
                        &mut reviewer_blocked,
                        false,
                    );
                }
                Some(rev_runner) => {
                    let breaker_key = format!("{}:{}", profile.0, plan.model);
                    let now = Instant::now();
                    if !self.reviewer_breaker.allow(&breaker_key, now) {
                        tracing::warn!(
                            profile = %profile.0,
                            agent = %agent.0,
                            model = %plan.model,
                            on_error = ?plan.on_error,
                            "l2 reviewer circuit breaker open"
                        );
                        record_reviewer_failure(
                            plan.on_error,
                            &mut reviewer_status,
                            &mut reviewer_blocked,
                            true,
                        );
                    } else {
                        let rev_timeout = Duration::from_secs(
                            plan.timeout_secs
                                .clamp(MIN_REVIEWER_TIMEOUT_SECS, MAX_REVIEWER_TIMEOUT_SECS),
                        );
                        let rev_req = ModelRequest {
                            attempt: ctx.attempt.clone(),
                            model: plan.model.clone(),
                            system: plan.system,
                            conversation: vec![Message {
                                role: Role::User,
                                speaker: None,
                                text: plan.prompt,
                                images: Vec::new(),
                            }],
                            tools: Vec::new(),
                            exchanges: Vec::new(),
                            limits: Limits {
                                total: self.cfg.limits.total.min(rev_timeout),
                                idle: self.cfg.limits.idle.min(rev_timeout),
                                ..self.cfg.limits
                            },
                            cancel: control.signal(),
                            builtin: BTreeSet::new(),
                            relay: None,
                            session: None,
                        };
                        match rev_runner.step(rev_req).await {
                            Ok(ModelStep::Final { text: rev_text, .. }) => {
                                self.reviewer_breaker.record_success(&breaker_key);
                                match guard.parse_reviewer_reply(profile, rev, agent, &rev_text) {
                                    Some(ReviewerDecision::Pass) => {
                                        reviewer_status = Some("passed");
                                    }
                                    Some(ReviewerDecision::Revise { issues, fix_hint }) => {
                                        if let Some(model) = runner {
                                            let issue_tag = if issues.is_empty() {
                                                "reviewer_fix".to_owned()
                                            } else {
                                                issues.join(",")
                                            };
                                            let repair = if structured {
                                                format!(
                                                    "Revise the JSON draft to fix these independent review findings:\n- [{issue_tag}] {fix_hint}\n\n\
                                                     Output ONLY the revised valid JSON matching the exact original schema — no markdown fences, no preamble, no explanation, and NEVER convert the JSON into plain prose."
                                                )
                                            } else {
                                                format!(
                                                    "Revise the draft to fix these independent review findings:\n- [{issue_tag}] {fix_hint}\n\n\
                                                     Output ONLY the revised customer-facing reply itself — no preamble, explanation, or notes about what was changed."
                                                )
                                            };
                                            if let Some(revised) = self
                                                .run_guided_rewrite(
                                                    ctx,
                                                    control,
                                                    assembled,
                                                    exchanges,
                                                    model,
                                                    envelope_nonce,
                                                    &candidate,
                                                    &repair,
                                                )
                                                .await
                                                && let Some(clean_revised) =
                                                    sanitize_enveloped_rewrite(
                                                        guard.as_ref(),
                                                        ctx,
                                                        envelope_nonce,
                                                        revised,
                                                    )
                                            {
                                                let scrubbed = guard
                                                    .scrub(profile, rev, agent, &clean_revised)
                                                    .text;
                                                let normalized = if structured {
                                                    normalize_structured_json(&scrubbed)
                                                } else {
                                                    Some(scrubbed)
                                                };
                                                if let Some(next_candidate) = normalized {
                                                    let recheck = guard.check_draft(
                                                        profile,
                                                        rev,
                                                        agent,
                                                        &next_candidate,
                                                        &evidence,
                                                    );
                                                    if recheck.ok || !recheck.has_hard_violation {
                                                        candidate = next_candidate;
                                                        report = recheck;
                                                        reviewer_revised = true;
                                                        reviewer_status = Some("revised");
                                                    } else {
                                                        reviewer_status = Some("revise_rejected");
                                                    }
                                                } else {
                                                    tracing::warn!(
                                                        profile = %profile.0,
                                                        agent = %agent.0,
                                                        "l2 reviewer rewrite broke structured JSON; keeping verified draft"
                                                    );
                                                    reviewer_status = Some("revise_rejected");
                                                }
                                            } else {
                                                reviewer_status = Some("revise_failed");
                                            }
                                        } else {
                                            // Loop/VM primary runner cannot execute a zero-tool step rewrite.
                                            record_reviewer_failure(
                                                plan.on_error,
                                                &mut reviewer_status,
                                                &mut reviewer_blocked,
                                                false,
                                            );
                                        }
                                    }
                                    None => {
                                        tracing::warn!(
                                            profile = %profile.0,
                                            agent = %agent.0,
                                            on_error = ?plan.on_error,
                                            "l2 reviewer returned unparseable verdict"
                                        );
                                        record_reviewer_failure(
                                            plan.on_error,
                                            &mut reviewer_status,
                                            &mut reviewer_blocked,
                                            false,
                                        );
                                    }
                                }
                            }
                            Ok(ModelStep::Calls { .. }) => {
                                tracing::warn!(
                                    profile = %profile.0,
                                    agent = %agent.0,
                                    on_error = ?plan.on_error,
                                    "l2 reviewer unexpectedly returned tool calls"
                                );
                                record_reviewer_failure(
                                    plan.on_error,
                                    &mut reviewer_status,
                                    &mut reviewer_blocked,
                                    false,
                                );
                            }
                            Err(err) => {
                                let tripped = err.transient()
                                    && self
                                        .reviewer_breaker
                                        .record_transient_failure(&breaker_key, Instant::now());
                                tracing::warn!(
                                    profile = %profile.0,
                                    agent = %agent.0,
                                    code = err.code(),
                                    transient = err.transient(),
                                    breaker_tripped = tripped,
                                    on_error = ?plan.on_error,
                                    "l2 reviewer failed"
                                );
                                record_reviewer_failure(
                                    plan.on_error,
                                    &mut reviewer_status,
                                    &mut reviewer_blocked,
                                    false,
                                );
                            }
                        }
                    }
                }
            }
        }

        // 4. Structure-preserving sentence salvage ONLY when zero hard violations remain.
        if !reviewer_blocked
            && !report.ok
            && !report.has_hard_violation
            && let Some(salvaged) = guard.salvage(profile, rev, agent, &candidate, &evidence)
        {
            candidate = salvaged;
        }

        // 5. Final fail-closed pre-send gate.
        let (final_text, outcome, codes) = if reviewer_blocked {
            let fallback = guard
                .fallback_message(profile, rev, agent)
                .unwrap_or_else(|| DEFAULT_FALLBACK.to_owned());
            (fallback, "blocked", vec!["reviewer_unavailable".to_owned()])
        } else {
            match guard.check_pre_send(profile, rev, agent, &candidate, &evidence) {
                GuardVerdict::Allow(clean) => {
                    let tag = if reviewer_revised {
                        "reviewer_revised_ok"
                    } else if rewrote {
                        "rewritten_ok"
                    } else {
                        "ok"
                    };
                    (clean, tag, Vec::new())
                }
                GuardVerdict::Block {
                    fallback,
                    violation_codes,
                } => (fallback, "blocked", violation_codes),
            }
        };

        let mut rec = span
            .child("guard", "l1", "worker.guard")
            .kind(SpanKind::Internal)
            .started_at(started)
            .attr(key::BOT_GUARD_OUTCOME, outcome.to_owned());
        if !codes.is_empty() {
            rec = rec.attr(key::BOT_GUARD_CODES, codes.join(","));
        }
        if let Some(rev_tag) = reviewer_status {
            rec = rec.attr(key::BOT_GUARD_REVIEWER, rev_tag.to_owned());
        }
        span.emit(rec);
        let meta = GuardResultMeta {
            outcome: outcome.to_owned(),
            route_code: None,
            codes,
            reviewer: reviewer_status.map(str::to_owned),
            envelope_stripped,
        };
        (final_text, Some(meta))
    }
}
