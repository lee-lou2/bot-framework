//! Prior turns of a conversation: what was asked, how it ended, and which tools ran for it.

use crate::{
    approvals::approval_end,
    calls::risk_from,
    codec::*,
    db::{R, Store, Tx, ms_to_time},
    intake::chat_sender,
};
use bot_core::{
    command::{Ending, PastCall, PastOutcome, Turn},
    id::*,
    ledger::ApprovalEnd,
    schedule::quiet_completion,
    state::Risk,
};
use sqlx::Row;
use std::collections::{HashMap, HashSet};

impl Store {
    /// Loads prior agent turns in chronological order scoped by conversation and principal boundaries, propagating private-recall taint.
    ///
    /// Chat conversations also return requests that failed, were stopped, or are still in progress, because the user saw them too.
    pub(crate) async fn history_of(&self, at: &Attempt, limit: u32) -> R<Vec<Turn>> {
        let (mut tx, me) = crate::memory::begin_read(self, at).await?;
        let root: String = me.get("root");
        let kind: String = me.get("conv_kind");
        // Delegated children inherit the root run's agent and trigger for history scoping.
        let origin = sqlx::query(
            "select agent, trigger, principal, input from bot_runs where profile = $1 and id = $2",
        )
        .bind(&at.profile.0)
        .bind(&root)
        .fetch_one(&mut *tx)
        .await?;
        let thread: Option<String> = me.get("thread");
        // `is not distinct from` cannot use `bot_runs_conversation`; ordering by the fixed thread keeps its order.
        let same_thread = if thread.is_some() {
            "u.thread = $5"
        } else {
            "u.thread is null and $5::text is null"
        };
        // Isolate HTTP turns by principal and scheduled turns by `(root_agent, trigger, principal)`.
        // A run told to stop never answers, though its worker may still be on the way out.
        let rows = sqlx::query(&format!(
            "select u.id, u.principal, u.input, u.result, u.created_ms, u.run_origin, u.reply_transport, u.quiet,
                    case when u.cancel_requested and u.state not in ('succeeded', 'dead') then 'cancelled' else u.state end as state,
                    exists (select 1 from bot_runs t where t.profile = u.profile and t.id = u.root and t.private_memory_read) as tainted
             from bot_runs u
             where u.profile = $1 and u.binding = $2 and u.conv_kind = $3 and u.conv_id = $4
               and {same_thread} and u.parent is null and not u.private
               and (u.state = 'succeeded' or $3 in ('direct', 'channel', 'cli'))
               and u.target->>'kind' = 'agent' and u.id <> $6 and u.id <> $12 and u.created_ms <= $7
               and ($3 <> 'http' or u.principal = $8)
               and ($3 <> 'scheduled' or (u.agent = $9 and u.trigger is not distinct from $10 and u.principal = $8))
             order by u.thread desc, u.created_ms desc, u.id desc limit $11"
        ))
        // A plan cached without the conversation's size would read and sort all of it.
        .persistent(false)
        .bind(&at.profile.0)
        .bind(me.get::<String, _>("binding"))
        .bind(&kind)
        .bind(me.get::<String, _>("conv_id"))
        .bind(&thread)
        .bind(&at.run.0)
        .bind(me.get::<i64, _>("created_ms"))
        .bind(me.get::<String, _>("principal"))
        .bind(origin.get::<String, _>("agent"))
        .bind(origin.get::<Option<String>, _>("trigger"))
        .bind(i64::from(limit.min(200)))
        .bind(&root)
        .fetch_all(&mut *tx)
        .await?;
        // Propagate private-memory taint into this run tree before returning tainted prior turns.
        if rows.iter().any(|row| row.get::<bool, _>("tainted")) {
            crate::memory::flag_private(&mut tx, at, &root).await?;
        }
        let ids: Vec<String> = rows.iter().map(|row| row.get("id")).collect();
        let (mut calls, acted) = calls_behind(&mut tx, &at.profile.0, &ids).await?;
        tx.commit().await?;
        let mut turns = Vec::new();
        let rows: Vec<_> = rows.into_iter().rev().collect();
        for (n, row) in rows.iter().enumerate() {
            let input: &str = row.get("input");
            let result: Option<&str> = row.get("result");
            let text = result.map(text_of).unwrap_or_default();
            // The bot stayed out of it; nobody saw a turn here.
            if quiet_completion(row.get("quiet"), &text) {
                continue;
            }
            // A follow-up took this request over and repeats it. One that only read is done again by the follow-up,
            // so it is skipped too: its pictures went with it.
            let next = rows.get(n + 1).unwrap_or(&origin);
            let next = (
                next.get::<&str, _>("principal"),
                next.get::<&str, _>("input"),
            );
            if row.get::<&str, _>("state") == "cancelled"
                && next.0 == row.get::<&str, _>("principal")
                && text_of(next.1).starts_with(&format!("{}\n", text_of(input)))
                && !acted.contains(row.get::<&str, _>("id"))
            {
                continue;
            }
            turns.push(Turn {
                from: Some(PrincipalId(row.get("principal"))),
                name: chat_sender(row.get("reply_transport"), row.get("run_origin"), input),
                at: Some(ms_to_time(row.get("created_ms"))),
                text: text_of(input),
                ..Turn::default()
            });
            let mut calls = calls.remove(row.get::<&str, _>("id")).unwrap_or_default();
            // What a tool answered to somebody else stays between them; the reply everybody saw is above.
            if row.get::<&str, _>("principal") != origin.get::<&str, _>("principal") {
                calls.iter_mut().for_each(|call| call.receipt = None);
            }
            turns.push(Turn {
                text,
                calls,
                ending: match row.get("state") {
                    "succeeded" => Ending::Replied,
                    "dead" => Ending::Unanswered,
                    "cancelled" => Ending::Stopped,
                    _ => Ending::Pending,
                },
                ..Turn::default()
            });
        }
        Ok(turns)
    }
}

fn is_tool_error(result: Option<&str>) -> bool {
    let result = result.and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
    result.is_some_and(|result| result["isError"] == true)
}

/// Tool calls of whole run trees by root, oldest first, and the roots where one of them may have changed something.
async fn calls_behind(
    tx: &mut Tx<'_>,
    profile: &str,
    roots: &[String],
) -> R<(HashMap<String, Vec<PastCall>>, HashSet<String>)> {
    let rows = sqlx::query(
        "select r.root, c.tool, c.state, c.risk, c.result, c.finished_ms,
                a.state as approval_state, a.approver, a.decided_by, a.expires_ms
         from bot_calls c join bot_runs r on r.profile = c.profile and r.id = c.run
         left join bot_approvals a on a.nonce = c.approval
         where r.profile = $1 and r.root = any($2) and c.state in ('started', 'done', 'denied', 'held')
         order by c.created_ms, c.call",
    )
    .bind(profile)
    .bind(roots)
    .fetch_all(&mut **tx)
    .await?;
    let mut calls: HashMap<String, Vec<PastCall>> = HashMap::new();
    let mut acted = HashSet::new();
    for row in rows {
        let risk: Option<&str> = row.get("risk");
        let read_only = match risk {
            Some(risk) => risk_from(risk)? == Risk::Read,
            None => false,
        };
        if !read_only {
            acted.insert(row.get("root"));
        }
        calls.entry(row.get("root")).or_default().push(PastCall {
            tool: ToolId(row.get("tool")),
            outcome: match row.get("state") {
                "done" if is_tool_error(row.get("result")) => PastOutcome::Failed,
                "done" => PastOutcome::Done,
                "denied" => match approval_end(&row) {
                    Some(ApprovalEnd::Rejected) => PastOutcome::Rejected,
                    Some(ApprovalEnd::Expired) => PastOutcome::Expired,
                    None => PastOutcome::Denied,
                },
                _ => PastOutcome::Unconfirmed,
            },
            receipt: row
                .get::<Option<String>, _>("result")
                .filter(|_| !read_only),
        });
    }
    Ok((calls, acted))
}
