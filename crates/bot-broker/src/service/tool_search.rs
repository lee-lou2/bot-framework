//! Built-in `tool.search` broker handler for deferred skill tool discovery.
//!
//! Searches only skill tools authorized under both pinned and current profile revisions,
//! records an audited read call in the ledger, and never exposes unauthorized tools or secrets.

use super::{
    BrokerService,
    call::{Note, forbidden_secret},
};
use crate::{
    classify::risk_code,
    resolve::{effective_tool, find_tool},
};
use bot_core::{
    builtin::{REVISION, TOOL_SEARCH_TOOL},
    canon::{canonicalize, sha256},
    cli::CliRefusal,
    command::{CallResult, JsonPayload, ToolCall},
    id::*,
    ledger::{CallPhase, FinishCall, Outcome, StartCall},
    port::Error,
    profile::{Snapshot, Tool},
    scope::authorize,
    state::{Risk, RunContext},
};
use serde_json::{Value, json};
use std::collections::BTreeSet;

const DEFAULT_LIMIT: usize = 8;
const MAX_LIMIT: usize = 20;
const MAX_QUERY_LEN: usize = 512;

struct SearchArgs {
    query: String,
    limit: usize,
    sha256: [u8; 32],
}

pub(in crate::service) fn judged(args: &JsonPayload) -> Option<CliRefusal> {
    parse_args(args).is_err().then_some(CliRefusal::Invalid)
}

fn parse_args(raw: &JsonPayload) -> Result<SearchArgs, Error> {
    let value = bot_core::json::parse(&raw.0).ok_or(Error::Invalid)?;
    let obj = value.as_object().ok_or(Error::Invalid)?;
    if !obj.keys().all(|k| matches!(k.as_str(), "query" | "limit")) {
        return Err(Error::Invalid);
    }
    let query = obj
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|q| !q.is_empty() && q.len() <= MAX_QUERY_LEN && !q.contains('\0'))
        .ok_or(Error::Invalid)?
        .to_owned();
    let limit = match obj.get("limit") {
        None => DEFAULT_LIMIT,
        Some(v) => {
            let n = v.as_u64().ok_or(Error::Invalid)?;
            if !(1..=MAX_LIMIT as u64).contains(&n) {
                return Err(Error::Invalid);
            }
            n as usize
        }
    };
    let canonical =
        canonicalize(&json!({ "limit": limit, "query": query })).ok_or(Error::Invalid)?;
    let digest = sha256(&canonical);
    Ok(SearchArgs {
        query,
        limit,
        sha256: digest,
    })
}

fn tokens(text: &str) -> BTreeSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.chars().count() >= 2)
        .map(str::to_owned)
        .collect()
}

fn bigrams(words: &BTreeSet<String>) -> BTreeSet<(char, char)> {
    let mut out = BTreeSet::new();
    for word in words {
        let chars: Vec<char> = word.chars().collect();
        out.extend(chars.windows(2).map(|w| (w[0], w[1])));
    }
    out
}

fn score_tool(
    query_lower: &str,
    q_words: &BTreeSet<String>,
    q_pairs: &BTreeSet<(char, char)>,
    skill: &str,
    skill_desc: &str,
    tool_id: &str,
    tool_desc: &str,
) -> usize {
    let id_lower = tool_id.to_lowercase();
    let skill_lower = skill.to_lowercase();
    let desc_lower = tool_desc.to_lowercase();
    let mut score = 0usize;
    if id_lower == query_lower {
        score += 100;
    } else if id_lower.contains(query_lower) || skill_lower.contains(query_lower) {
        score += 30;
    } else if desc_lower.contains(query_lower) {
        score += 15;
    }
    let id_words = tokens(&format!("{skill} {tool_id}"));
    let body_words = tokens(&format!("{skill_desc} {tool_desc}"));
    score += 10 * q_words.intersection(&id_words).count();
    score += 4 * q_words.intersection(&body_words).count();
    score += 2 * q_pairs.intersection(&bigrams(&id_words)).count();
    score += q_pairs.intersection(&bigrams(&body_words)).count();
    score
}

impl BrokerService {
    fn authorized_tools<'a>(
        &self,
        ctx: &RunContext,
        current: &Snapshot,
        pinned: &'a Snapshot,
    ) -> Vec<(&'a str, &'a ToolId, Tool, String, String)> {
        let Some(agent) = pinned.agents.get(&ctx.agent) else {
            return Vec::new();
        };
        let mut available = Vec::new();
        for (skill_name, skill) in &agent.skills {
            let skill_desc = skill.description.as_deref().unwrap_or("");
            for (id, pinned_tool) in &skill.tools {
                if bot_core::builtin::reserved(&id.0) {
                    continue;
                }
                let merged = if current.revision == pinned.revision {
                    pinned_tool.clone()
                } else {
                    let Some(now_tool) = find_tool(current, &ctx.agent, id) else {
                        continue;
                    };
                    let Ok(merged) = effective_tool(pinned_tool, now_tool) else {
                        continue;
                    };
                    merged
                };
                if merged.scopes.is_empty()
                    || self.parts.runner.admit(&merged.server).is_err()
                    || forbidden_secret(&merged, current).is_some()
                    || authorize(&merged.scopes, ctx, current, pinned).is_err()
                {
                    continue;
                }
                let desc = merged.model_description().unwrap_or_else(|| id.0.clone());
                available.push((skill_name.as_str(), id, merged, skill_desc.to_owned(), desc));
            }
        }
        available
    }

    /// Re-authorizes a cached `tool.search` ledger result under `pinned ∩ current`, stripping
    /// any tools revoked since the call first completed.
    fn filter_replayed_result(
        &self,
        cached: &JsonPayload,
        ctx: &RunContext,
        current: &Snapshot,
        pinned: &Snapshot,
    ) -> JsonPayload {
        let available = self.authorized_tools(ctx, current, pinned);
        let allowed_ids: BTreeSet<&str> = available
            .iter()
            .map(|(_, id, _, _, _)| id.0.as_str())
            .collect();
        let total_available = available.len();
        let matched: Vec<Value> = serde_json::from_str::<Value>(&cached.0)
            .ok()
            .and_then(|v| v.get("matched").and_then(Value::as_array).cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| {
                entry
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| allowed_ids.contains(id))
            })
            .collect();
        JsonPayload(
            json!({
                "matched": matched,
                "total_available": total_available,
            })
            .to_string(),
        )
    }

    fn search_authorized(
        &self,
        ctx: &RunContext,
        current: &Snapshot,
        pinned: &Snapshot,
        query: &str,
        limit: usize,
    ) -> Value {
        let query_lower = query.to_lowercase();
        let q_words = tokens(query);
        let q_pairs = bigrams(&q_words);

        let available = self.authorized_tools(ctx, current, pinned);
        let total_available = available.len();
        let mut scored: Vec<(usize, &str, &ToolId, Tool, String)> = available
            .into_iter()
            .filter_map(|(skill, id, tool, skill_desc, tool_desc)| {
                let s = score_tool(
                    &query_lower,
                    &q_words,
                    &q_pairs,
                    skill,
                    &skill_desc,
                    &id.0,
                    &tool_desc,
                );
                (s > 0).then_some((s, skill, id, tool, tool_desc))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.0.cmp(&b.2.0)));
        let matched: Vec<Value> = scored
            .into_iter()
            .take(limit)
            .map(|(_, skill, id, tool, desc)| {
                json!({
                    "id": id.0,
                    "skill": skill,
                    "class": risk_code(tool.class),
                    "description": desc,
                })
            })
            .collect();
        json!({
            "matched": matched,
            "total_available": total_available,
        })
    }

    pub(super) async fn tool_search_flow(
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
                let filtered = self.filter_replayed_result(&result, &ctx, &current, &pinned);
                return Ok(CallResult::Done(filtered));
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
                let filtered = self.filter_replayed_result(result, &ctx, &current, &pinned);
                return Ok(CallResult::Done(filtered));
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
            owner: format!(
                "toolsearch.{}.{}.{}",
                attempt.run.0, attempt.generation.0, call.0
            ),
        };
        self.parts.ledger.start(start).await?;
        let payload = JsonPayload(
            self.search_authorized(&ctx, &current, &pinned, &parsed.query, parsed.limit)
                .to_string(),
        );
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
                &ToolId(TOOL_SEARCH_TOOL.into()),
                None,
                "ok",
            )
            .await;
        Ok(CallResult::Done(payload))
    }
}
