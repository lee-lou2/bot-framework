//! Broker handling for the access tools (`access.list`, `access.grant`, `access.revoke`).
//!
//! Super admins only, and only in runs a person started by a message; `access.list` also only in a DM or the CLI.
//! A grant's card is bound through the tool revision, so a change worked out differently later asks again.

use super::{
    BrokerService,
    call::{Flow, Note},
    gate::Gate,
};
use crate::{
    approval::card_value, approver::approver_for, classify::classify, resolve::Resolved, text::hex,
};
use bot_core::{
    access::{
        Action, Book, Change,
        directory::{people, waiting},
        plan::{self, Ask, Candidate, Plan, Refusal},
    },
    builtin::{ACCESS_LIST_TOOL, ACCESS_REVOKE_TOOL, REVISION, access_tool},
    canon::{canonicalize, sha256},
    cards::LABEL_ARGS,
    command::{CallResult, JsonPayload, ToolCall},
    id::*,
    ledger::{CallPhase, Outcome, StartCall},
    port::Error,
    profile::Snapshot,
    scope::authorize,
    state::{ConversationKind, Risk, RunContext, RunOrigin},
};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, time::UNIX_EPOCH};

/// The most people and recent knocks one list shows; the rest stay reachable by principal or name.
const SHOWN_PEOPLE: usize = 100;
const SHOWN_KNOCKS: usize = 20;

/// Only a person acting in their own message may use these tools: no schedules, wakes, webhooks, or API runs.
fn own_message(ctx: &RunContext) -> bool {
    ctx.origin == RunOrigin::Message && ctx.principal.is_human()
}

/// Names people, so it is shown only where nobody else reads it.
fn private_surface(ctx: &RunContext) -> bool {
    matches!(
        ctx.conversation.kind,
        ConversationKind::Direct | ConversationKind::Cli
    )
}

fn payload(value: Value) -> JsonPayload {
    JsonPayload(value.to_string())
}

fn refused(code: &str, message: &str) -> JsonPayload {
    payload(json!({"ok": false, "code": code, "error": message}))
}

fn refusal_payload(refusal: &Refusal, named: bool) -> JsonPayload {
    if *refusal == Refusal::Unchanged {
        return payload(json!({"ok": true, "unchanged": true, "note": refusal.message()}));
    }
    let mut body = json!({"ok": false, "code": refusal.code(), "error": refusal.message()});
    if let Some(found) = refusal.candidates() {
        if named {
            body["candidates"] = found.iter().map(candidate).collect();
        } else {
            body["error"] = json!("that name is not clear; use the principal, or ask in a DM");
        }
    }
    payload(body)
}

fn candidate(found: &Candidate) -> Value {
    let mut entry = json!({"person": found.principal.0, "from": found.source.as_str()});
    if let Some(name) = &found.name {
        entry["name"] = json!(name);
    }
    entry
}

/// `access.list` result: features, people, and knocks still waiting.
fn listing(book: &Book, now_ms: i64) -> JsonPayload {
    let features: Vec<Value> = book
        .declared
        .features
        .iter()
        .map(|(id, f)| {
            let mut levels = Vec::new();
            if !f.read.is_empty() {
                levels.push("read");
            }
            if !f.write.is_empty() {
                levels.push("write");
            }
            json!({"id": id, "title": f.title, "levels": levels})
        })
        .collect();
    let mut listed = people(book);
    // People changed or added here matter most when there are too many to show.
    listed.sort_by_key(|p| p.from == "profile");
    let hidden = listed.len().saturating_sub(SHOWN_PEOPLE);
    let everyone: Vec<Value> = listed
        .into_iter()
        .take(SHOWN_PEOPLE)
        .map(|p| {
            let mut entry = json!({
                "person": p.principal.0,
                "roles": p.roles,
                "from": p.from,
                "access": p.access,
            });
            if let Some(name) = p.name {
                entry["name"] = json!(name);
            }
            for (key, on) in [("blocked", p.blocked), ("super_admin", p.super_admin)] {
                if on {
                    entry[key] = json!(true);
                }
            }
            entry
        })
        .collect();
    let knocks = waiting(book);
    let shown: Vec<Value> = knocks
        .iter()
        .take(SHOWN_KNOCKS)
        .map(|k| {
            let minutes = now_ms.saturating_sub(k.last_seen_ms).max(0) / 60_000;
            let mut entry =
                json!({"person": k.principal.0, "minutes_ago": minutes, "times": k.count});
            if let Some(name) = &k.name {
                entry["name"] = json!(name);
            }
            entry
        })
        .collect();
    let mut body = json!({"ok": true, "features": features, "people": everyone, "knocks": shown});
    if hidden > 0 {
        body["more_people"] = json!(hidden);
    }
    if knocks.len() > SHOWN_KNOCKS {
        body["more_knocks"] = json!(knocks.len() - SHOWN_KNOCKS);
    }
    payload(body)
}

fn action_of(tool: &str) -> Action {
    if tool == ACCESS_REVOKE_TOOL {
        Action::Revoke
    } else {
        Action::Grant
    }
}

fn plan_for(book: &Book, action: Action, ask: &Ask) -> Result<Plan, Refusal> {
    match action {
        Action::Grant => plan::grant(book, ask),
        Action::Revoke => plan::revoke(book, ask),
    }
}

/// The request from the sealed arguments, which the sealer already held to the tool schema.
fn ask_of(canonical: &str) -> Result<Ask, Error> {
    let value = crate::json::parse(canonical).ok_or(Error::Invalid)?;
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let mut features = BTreeMap::new();
    for (id, level) in value
        .get("features")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let level = level
            .as_str()
            .and_then(bot_core::access::Level::parse)
            .ok_or(Error::Invalid)?;
        features.insert(id.clone(), level);
    }
    Ok(Ask {
        person: text("person").ok_or(Error::Invalid)?,
        name: text("name"),
        role: text("role"),
        features,
    })
}

/// The canonical card document, which the approval binds through the tool revision.
fn card_json(card: &BTreeMap<String, String>) -> Result<String, Error> {
    let map: Map<String, Value> = card
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect();
    canonicalize(&Value::Object(map)).ok_or(Error::Invalid)
}

fn card_revision(card: &str) -> Revision {
    Revision(format!("{REVISION}+{}", hex(&sha256(card))))
}

impl BrokerService {
    pub(super) async fn access_flow(
        &self,
        req: ToolCall,
        note: &mut Note,
    ) -> Result<CallResult, Error> {
        let Some(spec) = access_tool(&req.tool.0) else {
            return Err(Error::Missing);
        };
        let ToolCall {
            attempt,
            call,
            tool,
            args,
        } = req;
        let decl = spec.declaration();
        note.risk = Some(decl.class);
        note.revision = Some(REVISION.to_owned());

        let ledger = &self.parts.ledger;
        let ctx = ledger.context(attempt.clone()).await?;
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
        let sealed = match self.parts.sealer.seal(&decl, &args) {
            Ok(sealed) => sealed,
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
        let record = ledger
            .begin(attempt.clone(), call.clone(), tool.clone(), sealed.sha256)
            .await?;
        if record.tool != tool || record.args_sha256 != sealed.sha256 {
            return Err(Error::Conflict);
        }
        let approver = approver_for(&ctx, &current);
        let mut flow = Flow {
            attempt,
            call,
            resolved: Resolved::new(tool.clone(), decl).ok_or(Error::Invalid)?,
            tool,
            ctx,
            snapshot: current,
            pinned,
            approver,
            origin: None,
            sealed,
            env: Vec::new(),
            memory: None,
            delivery: None,
            route: None,
            card_args: None,
        };
        if !own_message(&flow.ctx) {
            return self.deny_phase(&flow, &record.phase, "access_origin").await;
        }
        if !flow.snapshot.is_super_admin(&flow.ctx.principal)
            || !flow.pinned.is_super_admin(&flow.ctx.principal)
        {
            return self
                .deny_phase(&flow, &record.phase, "not_super_admin")
                .await;
        }
        if let Err(denial) = authorize(
            &flow.resolved.tool.scopes,
            &flow.ctx,
            &flow.snapshot,
            &flow.pinned,
        ) {
            return self.deny_phase(&flow, &record.phase, denial.code()).await;
        }

        let pointer = match &record.phase {
            CallPhase::Done(result) => {
                self.still_current(&flow).await?;
                return Ok(CallResult::Done(result.clone()));
            }
            CallPhase::Denied => return Err(Error::Denied),
            CallPhase::Open { approval } => approval.clone(),
            CallPhase::Started { generation, .. } => {
                if *generation == flow.attempt.generation {
                    return Err(Error::Conflict);
                }
                if flow.resolved.tool.class == Risk::Read {
                    self.finish(&flow, Outcome::Released).await?;
                    None
                } else {
                    // The change may or may not have been written; an operator settles it.
                    self.finish(&flow, Outcome::Held("access_interrupted".into()))
                        .await?;
                    return Ok(CallResult::Held(flow.call.clone()));
                }
            }
            CallPhase::Held { resolution, .. } => {
                if resolution.is_none() {
                    return Ok(CallResult::Held(flow.call.clone()));
                }
                match self.recover(&flow, &record.phase).await? {
                    super::exec::Recovered::Finished(result) => return Ok(result),
                    super::exec::Recovered::Open => None,
                }
            }
        };
        let Some(book) = self.access.as_ref() else {
            return Err(Error::Unavailable);
        };
        let _slot = self
            .limiter
            .admit(&flow.attempt.profile, &flow.ctx.principal)
            .map_err(|_| Error::RateLimited)?;
        let data = book.read(&flow.attempt.profile).await?;

        // A read: `policy.approve` never gates it, so no card.
        if flow.tool.0 == ACCESS_LIST_TOOL {
            let now = self
                .parts
                .clock
                .now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
            let (verdict, answer) = if data.declared.features.is_empty() {
                (
                    Refusal::Disabled.code(),
                    refusal_payload(&Refusal::Disabled, false),
                )
            } else if !private_surface(&flow.ctx) {
                let said = "this names people, so ask in a DM with the bot or from the terminal";
                ("private_only", refused("private_only", said))
            } else {
                ("ok", listing(&data, now))
            };
            return self
                .answer(&flow, note, "access.inspect", verdict, answer)
                .await;
        }

        let action = action_of(&flow.tool.0);
        let ask = ask_of(&flow.sealed.canonical)?;
        let planned = match plan_for(&data, action, &ask) {
            Ok(planned) => planned,
            Err(refusal) => {
                // A card was opened for another change: an answer that changes nothing cannot consume it.
                if pointer.is_some() {
                    return self.deny(&flow, "access_changed").await;
                }
                let answer = refusal_payload(&refusal, private_surface(&flow.ctx));
                return self
                    .answer(&flow, note, "access.reject", refusal.code(), answer)
                    .await;
            }
        };
        let card = card_json(&planned.card)?;
        flow.resolved.tool.revision = card_revision(&card);
        flow.card_args = Some(card);
        let class = classify(
            &flow.resolved.tool,
            &flow.snapshot.policy.approve,
            flow.ctx.private_memory_read,
        );
        note.risk = Some(class.risk);
        let approval = match self.gate(&flow, &class, pointer, None).await? {
            Gate::Go(approval) => approval.map(|boxed| *boxed),
            Gate::Return(result) => return Ok(result),
        };
        self.still_current_local(&flow)?;
        self.start_access(&flow, class.risk, approval).await?;
        let changed = planned.without_roles();
        let change = Change {
            profile: flow.attempt.profile.clone(),
            expected: data.rows.version,
            actor: flow.ctx.principal.0.clone(),
            principal: planned.principal,
            action,
            edit: planned.edit,
        };
        let (audit, verdict, answer) = match book.write(change).await {
            Ok(()) => {
                let done: Map<String, Value> = changed
                    .into_iter()
                    .map(|(k, v)| (k, Value::String(v)))
                    .collect();
                (
                    "access.apply",
                    "ok",
                    payload(json!({"ok": true, "changed": done})),
                )
            }
            Err(Error::Conflict) => (
                "access.reject",
                "changed_meanwhile",
                refused(
                    "changed_meanwhile",
                    "access changed while applying; nothing was changed, so ask again",
                ),
            ),
            Err(error) => {
                self.note(
                    &flow.attempt.profile,
                    &flow.ctx.principal,
                    "access.fail",
                    &flow.tool,
                    Some(flow.sealed.sha256),
                    "access_unknown",
                )
                .await?;
                // A refused stale handle wrote nothing; anything else may have committed.
                if matches!(error, Error::Stale) {
                    self.finish(&flow, Outcome::Released).await?;
                    return Err(error);
                }
                self.finish(&flow, Outcome::Held("access_unknown".into()))
                    .await?;
                return Ok(CallResult::Held(flow.call.clone()));
            }
        };
        self.note(
            &flow.attempt.profile,
            &flow.ctx.principal,
            audit,
            &flow.tool,
            Some(flow.sealed.sha256),
            verdict,
        )
        .await?;
        self.finish(&flow, Outcome::Done(answer.clone())).await?;
        self.still_current(&flow).await?;
        Ok(CallResult::Done(answer))
    }

    async fn start_access(
        &self,
        flow: &Flow,
        risk: Risk,
        approval: Option<(bot_core::state::Approval, Vec<String>)>,
    ) -> Result<(), Error> {
        self.parts
            .ledger
            .start(StartCall {
                checked_revision: flow.snapshot.revision.clone(),
                risk,
                tool_revision: flow.resolved.tool.revision.clone(),
                attempt: flow.attempt.clone(),
                call: flow.call.clone(),
                approval,
                private_recall: flow.ctx.private_memory_read,
                owner: format!(
                    "access.{}.{}.{}",
                    flow.attempt.run.0, flow.attempt.generation.0, flow.call.0
                ),
            })
            .await
    }

    /// Settles a call that changes nothing: a listing or a refusal the model can tell the person.
    async fn answer(
        &self,
        flow: &Flow,
        note: &mut Note,
        audit: &str,
        verdict: &str,
        answer: JsonPayload,
    ) -> Result<CallResult, Error> {
        note.risk = Some(Risk::Read);
        self.start_access(flow, Risk::Read, None).await?;
        self.note(
            &flow.attempt.profile,
            &flow.ctx.principal,
            audit,
            &flow.tool,
            Some(flow.sealed.sha256),
            verdict,
        )
        .await?;
        self.finish(flow, Outcome::Done(answer.clone())).await?;
        self.still_current(flow).await?;
        Ok(CallResult::Done(answer))
    }

    /// The tool revision the card in `stored` now stands for, or `None` when the change can no longer be made as shown.
    pub(super) async fn access_revision(
        &self,
        profile: &ProfileId,
        tool: &ToolId,
        card: &JsonPayload,
    ) -> Result<Option<Revision>, Error> {
        let Some(book) = self.access.as_ref() else {
            return Err(Error::Unavailable);
        };
        let Some(shown) = card_value(card, LABEL_ARGS) else {
            return Ok(None);
        };
        let Some(Value::Object(map)) = crate::json::parse(&shown) else {
            return Ok(None);
        };
        let lines: BTreeMap<String, String> = map
            .iter()
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
            .collect();
        let data = book.read(profile).await?;
        let declared: &Snapshot = &data.declared;
        let Some(ask) = Ask::from_card(declared, &lines) else {
            return Ok(None);
        };
        Ok(plan_for(&data, action_of(&tool.0), &ask)
            .ok()
            .filter(|planned| planned.card == lines)
            .and_then(|_| card_json(&lines).ok())
            .map(|card| card_revision(&card)))
    }
}
