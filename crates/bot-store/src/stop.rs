//! `request.stop`: cancels the requester's earlier unfinished requests of this conversation, as an operator cancel does,
//! and completes the call with what it stopped. Schedules are left alone.

use crate::{
    admin::cancel_tree,
    audit::{self, OwnedEntry},
    codec::{ids_ok, text_of},
    db::{R, Store},
    user_schedule::{Claimed, claim, done_entry, finish_call},
};
use bot_core::{builtin::STOP_TOOL, id::*, ledger::StartCall, text::preview};
use serde_json::json;
use sqlx::Row;

/// Characters of a stopped request the receipt shows.
const STOPPED_PREVIEW_CHARS: usize = 60;

impl Store {
    pub(crate) async fn requests_stop(&self, s: StartCall) -> R<()> {
        ids_ok(&[&s.owner, &s.checked_revision.0, &s.call.0])?;
        let at = &s.attempt;
        let sealed = bot_core::canon::sha256("{}");
        let mut tx = self.begin_authorized().await?;
        let approval = match claim(&mut tx, &s, STOP_TOOL, &sealed).await? {
            Claimed::Done(_) => {
                tx.rollback().await?;
                return Ok(());
            }
            Claimed::Fresh { approval, .. } => approval,
        };
        // Only what was asked before this request: a follow-up sent right after "stop that" must run.
        let me = sqlx::query(
            "select me.principal, me.binding, me.conv_kind, me.conv_id, me.thread, me.root, root.created_ms
             from bot_runs me join bot_runs root on root.profile = me.profile and root.id = me.root
             where me.profile = $1 and me.id = $2",
        )
        .bind(&at.profile.0)
        .bind(&at.run.0)
        .fetch_one(&mut *tx)
        .await?;
        let principal: String = me.get("principal");
        // A 1:1 chat is one conversation whatever thread a message sits in; elsewhere threads are separate.
        let earlier = sqlx::query(
            "select id, input from bot_runs
             where profile = $1 and parent is null and not private and not cancel_requested
               and state in ('ready', 'retry', 'leased', 'waiting')
               and principal = $2 and binding = $3 and conv_kind = $4 and conv_id = $5
               and ($4 = 'direct' or thread is not distinct from $6)
               and id <> $7 and created_ms <= $8
             order by created_ms, id",
        )
        .bind(&at.profile.0)
        .bind(&principal)
        .bind(me.get::<String, _>("binding"))
        .bind(me.get::<String, _>("conv_kind"))
        .bind(me.get::<String, _>("conv_id"))
        .bind(me.get::<Option<String>, _>("thread"))
        .bind(me.get::<String, _>("root"))
        .bind(me.get::<i64, _>("created_ms"))
        .fetch_all(&mut *tx)
        .await?;
        let actor = PrincipalId(principal.clone());
        let (mut stopped, mut audits) = (Vec::new(), Vec::new());
        for row in &earlier {
            let id: String = row.get("id");
            if cancel_tree(&mut tx, &at.profile.0, &id, &actor, &mut audits).await? == 0 {
                continue;
            }
            stopped.push(preview(&text_of(row.get("input")), STOPPED_PREVIEW_CHARS));
            audits.push(OwnedEntry::new(
                &at.profile.0,
                &principal,
                "run.cancel",
                &id,
                "requester_stop",
            ));
        }
        let receipt = json!({ "stopped": stopped.len(), "requests": stopped }).to_string();
        finish_call(&mut tx, &s, &receipt, approval.as_deref()).await?;
        audits.push(done_entry(&at.profile.0, &principal, &s.call.0, sealed));
        audit::append_many(&mut tx, &audits).await?;
        tx.commit().await?;
        Ok(())
    }
}
