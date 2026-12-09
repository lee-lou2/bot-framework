//! Built-in `knowledge.search` and `knowledge.read` broker handlers backed by `KnowledgePort`.
//!
//! Host-derives caller scope from the authenticated snapshot/agent environment rather than trusting
//! model arguments, records an audited read call in the ledger, and re-executes on revision drift.

use super::{BrokerService, call::Note};
use bot_core::{
    builtin::{KNOWLEDGE_READ_TOOL, KNOWLEDGE_SEARCH_TOOL, REVISION},
    canon::{canonicalize, sha256},
    cli::CliRefusal,
    command::{CallResult, JsonPayload, ToolCall},
    id::*,
    knowledge::{KnowledgeReadReq, KnowledgeSearchReq},
    ledger::{CallPhase, FinishCall, Outcome, StartCall},
    port::Error,
    profile::Snapshot,
    state::{Risk, RunContext},
};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_QUERY_LEN: usize = 1024;
const MAX_DOC_ID_LEN: usize = 256;
const DEFAULT_LIMIT: usize = 8;
const MAX_LIMIT: usize = 20;

pub(super) fn is_builtin(tool: &str) -> bool {
    matches!(tool, KNOWLEDGE_SEARCH_TOOL | KNOWLEDGE_READ_TOOL)
}

pub(super) fn judged(tool: &str, args: &JsonPayload) -> Option<CliRefusal> {
    let invalid = match tool {
        KNOWLEDGE_SEARCH_TOOL => parse_search(args).is_err(),
        KNOWLEDGE_READ_TOOL => parse_read(args).is_err(),
        _ => false,
    };
    invalid.then_some(CliRefusal::Invalid)
}

struct ParsedSearch {
    query: String,
    kind: Option<String>,
    category: Option<String>,
    as_of_date: Option<String>,
    limit: usize,
    sha256: [u8; 32],
}

struct ParsedRead {
    doc_id: String,
    collection: Option<String>,
    as_of_date: Option<String>,
    sha256: [u8; 32],
}

fn valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn opt_str(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    max_len: usize,
) -> Result<Option<String>, Error> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let s = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= max_len && !s.contains('\0'))
                .ok_or(Error::Invalid)?;
            Ok(Some(s.to_owned()))
        }
    }
}

fn opt_filter(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    max_len: usize,
) -> Result<Option<String>, Error> {
    Ok(opt_str(obj, key, max_len)?
        .filter(|s| !matches!(s.to_ascii_lowercase().as_str(), "*" | "all" | "any")))
}

fn parse_search(raw: &JsonPayload) -> Result<ParsedSearch, Error> {
    let value = bot_core::json::parse(&raw.0).ok_or(Error::Invalid)?;
    let obj = value.as_object().ok_or(Error::Invalid)?;
    if !obj.keys().all(|k| {
        matches!(
            k.as_str(),
            "query" | "kind" | "category" | "as_of_date" | "limit"
        )
    }) {
        return Err(Error::Invalid);
    }
    let query = opt_str(obj, "query", MAX_QUERY_LEN)?.ok_or(Error::Invalid)?;
    let kind = opt_filter(obj, "kind", 64)?;
    let category = opt_filter(obj, "category", 128)?;
    let as_of_date = opt_str(obj, "as_of_date", 10)?;
    if as_of_date.as_deref().is_some_and(|d| !valid_date(d)) {
        return Err(Error::Invalid);
    }
    let limit = match obj.get("limit") {
        None | Some(Value::Null) => DEFAULT_LIMIT,
        Some(v) => {
            let n = v.as_u64().ok_or(Error::Invalid)?;
            if !(1..=MAX_LIMIT as u64).contains(&n) {
                return Err(Error::Invalid);
            }
            n as usize
        }
    };
    let canonical = canonicalize(&json!({
        "as_of_date": as_of_date,
        "category": category,
        "kind": kind,
        "limit": limit,
        "query": query,
    }))
    .ok_or(Error::Invalid)?;
    Ok(ParsedSearch {
        query,
        kind,
        category,
        as_of_date,
        limit,
        sha256: sha256(&canonical),
    })
}

fn parse_read(raw: &JsonPayload) -> Result<ParsedRead, Error> {
    let value = bot_core::json::parse(&raw.0).ok_or(Error::Invalid)?;
    let obj = value.as_object().ok_or(Error::Invalid)?;
    if !obj
        .keys()
        .all(|k| matches!(k.as_str(), "doc_id" | "collection" | "as_of_date"))
    {
        return Err(Error::Invalid);
    }
    let doc_id = opt_str(obj, "doc_id", MAX_DOC_ID_LEN)?.ok_or(Error::Invalid)?;
    let collection = opt_str(obj, "collection", 128)?;
    let as_of_date = opt_str(obj, "as_of_date", 10)?;
    if as_of_date.as_deref().is_some_and(|d| !valid_date(d)) {
        return Err(Error::Invalid);
    }
    let canonical = canonicalize(&json!({
        "as_of_date": as_of_date,
        "collection": collection,
        "doc_id": doc_id,
    }))
    .ok_or(Error::Invalid)?;
    Ok(ParsedRead {
        doc_id,
        collection,
        as_of_date,
        sha256: sha256(&canonical),
    })
}

fn local_date(now: SystemTime, zone: &str) -> String {
    let tz: Tz = zone.parse().unwrap_or(chrono_tz::UTC);
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    DateTime::<Utc>::from_timestamp(secs, 0)
        .unwrap_or_default()
        .with_timezone(&tz)
        .format("%Y-%m-%d")
        .to_string()
}

/// Derives trusted knowledge scope from the agent's static env pin or host-authenticated intake metadata (never model args).
fn host_scope(snapshot: &Snapshot, ctx: &RunContext) -> Option<String> {
    snapshot
        .agents
        .get(&ctx.agent)
        .and_then(|agent| agent.env.get("BOT_KNOWLEDGE_SCOPE"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| ctx.intake.knowledge_scope.clone())
}

impl BrokerService {
    pub(super) async fn knowledge_flow(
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
        let kb = self.knowledge.as_ref().ok_or(Error::Unavailable)?;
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

        enum Parsed {
            Search(ParsedSearch),
            Read(ParsedRead),
        }
        let (parsed, digest) = match tool.0.as_str() {
            KNOWLEDGE_SEARCH_TOOL => match parse_search(&args) {
                Ok(p) => {
                    let h = p.sha256;
                    (Parsed::Search(p), h)
                }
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
            },
            KNOWLEDGE_READ_TOOL => match parse_read(&args) {
                Ok(p) => {
                    let h = p.sha256;
                    (Parsed::Read(p), h)
                }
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
            },
            _ => return Err(Error::Missing),
        };

        let today = local_date(self.parts.clock.now(), &current.timezone);
        let scope = host_scope(&current, &ctx);
        let run_query = |parsed: &Parsed| -> Result<JsonPayload, Error> {
            match parsed {
                Parsed::Search(p) => {
                    let json_body = kb.search(
                        &attempt.profile,
                        &ctx.agent,
                        KnowledgeSearchReq {
                            query: p.query.clone(),
                            scope: scope.clone(),
                            as_of_date: p.as_of_date.clone().unwrap_or_else(|| today.clone()),
                            kind: p.kind.clone(),
                            category: p.category.clone(),
                            limit: p.limit,
                        },
                    )?;
                    Ok(JsonPayload(json_body))
                }
                Parsed::Read(p) => {
                    let doc = kb.read_doc(
                        &attempt.profile,
                        &ctx.agent,
                        KnowledgeReadReq {
                            doc_id: p.doc_id.clone(),
                            collection: p.collection.clone(),
                            scope: scope.clone(),
                            as_of_date: p.as_of_date.clone().unwrap_or_else(|| today.clone()),
                        },
                    )?;
                    Ok(JsonPayload(
                        doc.unwrap_or_else(|| r#"{"found":false}"#.to_owned()),
                    ))
                }
            }
        };

        if let Some(record) = self
            .parts
            .ledger
            .lookup(attempt.clone(), call.clone())
            .await?
        {
            if record.tool != tool || record.args_sha256 != digest {
                return Err(Error::Conflict);
            }
            if let CallPhase::Done(result) = record.phase {
                self.revision_current(&attempt, &current).await?;
                if current.revision == pinned.revision {
                    return Ok(CallResult::Done(result));
                }
                return Ok(CallResult::Done(run_query(&parsed)?));
            }
        }
        let record = self
            .parts
            .ledger
            .begin(attempt.clone(), call.clone(), tool.clone(), digest)
            .await?;
        match &record.phase {
            CallPhase::Done(result) => {
                self.revision_current(&attempt, &current).await?;
                if current.revision == pinned.revision {
                    return Ok(CallResult::Done(result.clone()));
                }
                return Ok(CallResult::Done(run_query(&parsed)?));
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
                "knowledge.{}.{}.{}",
                attempt.run.0, attempt.generation.0, call.0
            ),
        };
        self.parts.ledger.start(start).await?;
        let payload = match run_query(&parsed) {
            Ok(p) => p,
            Err(err) => {
                let _ = self
                    .parts
                    .ledger
                    .finish(FinishCall {
                        attempt: attempt.clone(),
                        call: call.clone(),
                        outcome: Outcome::Released,
                    })
                    .await;
                return Err(err);
            }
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
                &tool,
                None,
                "ok",
            )
            .await;
        Ok(CallResult::Done(payload))
    }
}

#[cfg(test)]
mod parse_tests {
    use super::*;

    #[test]
    fn parse_search_accepts_null_and_wildcard_optional_filters_while_rejecting_scope() {
        let parsed = parse_search(&JsonPayload(
            r#"{"query":"배송비","kind":"*","category":"all","as_of_date":null,"limit":null}"#
                .into(),
        ))
        .expect("null and wildcard optional filters should normalize cleanly");
        assert_eq!(parsed.query, "배송비");
        assert_eq!(parsed.kind, None);
        assert_eq!(parsed.category, None);
        assert_eq!(parsed.as_of_date, None);
        assert_eq!(parsed.limit, DEFAULT_LIMIT);

        let err = parse_search(&JsonPayload(
            r#"{"query":"배송비","scope":"other-tenant"}"#.into(),
        ));
        assert!(matches!(err, Err(Error::Invalid)));
    }
}
