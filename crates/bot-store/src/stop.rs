//! Unfinished chat requests somebody may want stopped, and `request.stop`, which cancels the requester's own as an
//! operator cancel does and completes the call with what it stopped. Schedules are left alone.

use crate::{
    admin::cancel_tree,
    audit::{self, OwnedEntry},
    codec::{ids_ok, kind_from, kind_str, text_of},
    db::{R, Store, Tx},
    user_schedule::{Claimed, claim, done_entry, finish_call},
};
use bot_core::{
    builtin::STOP_TOOL,
    id::*,
    ledger::StartCall,
    port::OpenRequest,
    state::{Conversation, ConversationKind},
    text::preview,
};
use serde_json::json;
use sqlx::Row;

/// Characters of a stopped request the receipt shows.
const STOPPED_PREVIEW_CHARS: usize = 60;

/// See `RunAdmin::open_requests`; `before` leaves out one request and whatever was asked after it.
async fn open_in(
    tx: &mut Tx<'_>,
    profile: &str,
    conversation: &Conversation,
    principal: &str,
    before: Option<&(String, i64)>,
) -> R<Vec<OpenRequest>> {
    let rows = sqlx::query(
        "select id, principal, thread, input from bot_runs
         where profile = $1 and parent is null and not private and not cancel_requested
           and state in ('ready', 'retry', 'leased', 'waiting')
           and conv_kind = $2 and conv_id = $3
           and ($4::text is null or (id <> $4 and created_ms <= $5))
         order by created_ms, id",
    )
    .bind(profile)
    .bind(kind_str(&conversation.kind))
    .bind(&conversation.id)
    .bind(before.map(|(id, _)| id))
    .bind(before.map(|(_, at)| *at))
    .fetch_all(&mut **tx)
    .await?;
    let open: Vec<(Option<String>, OpenRequest)> = rows
        .iter()
        .map(|row| {
            let request = OpenRequest {
                run: RunId(row.get("id")),
                principal: PrincipalId(row.get("principal")),
                text: text_of(row.get("input")),
            };
            (row.get("thread"), request)
        })
        .collect();
    // A 1:1 chat is one conversation whatever thread a message sits in.
    let here = |thread: &Option<String>| {
        conversation.kind == ConversationKind::Direct || *thread == conversation.thread
    };
    let mine = |request: &OpenRequest| request.principal.0 == principal;
    let pick = |wanted: &dyn Fn(&Option<String>, &OpenRequest) -> bool| -> Vec<OpenRequest> {
        let picked = open
            .iter()
            .filter(|(thread, request)| wanted(thread, request));
        picked.map(|(_, request)| request.clone()).collect()
    };
    // Somebody may say "stop" next to the thread their request runs in; other surfaces keep threads apart.
    let room = conversation.kind == ConversationKind::Channel;
    for found in [
        pick(&|thread, request| here(thread) && mine(request)),
        pick(&|_, request| room && mine(request)),
    ] {
        if !found.is_empty() {
            return Ok(found);
        }
    }
    Ok(pick(&|thread, _| here(thread)))
}

impl Store {
    pub(crate) async fn requests_open(
        &self,
        profile: &ProfileId,
        conversation: &Conversation,
        principal: &PrincipalId,
    ) -> R<Vec<OpenRequest>> {
        let mut tx = self.begin_authorized().await?;
        let open = open_in(&mut tx, &profile.0, conversation, &principal.0, None).await?;
        tx.rollback().await?;
        Ok(open)
    }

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
            "select me.principal, me.conv_kind, me.conv_id, me.thread, me.root, root.created_ms
             from bot_runs me join bot_runs root on root.profile = me.profile and root.id = me.root
             where me.profile = $1 and me.id = $2",
        )
        .bind(&at.profile.0)
        .bind(&at.run.0)
        .fetch_one(&mut *tx)
        .await?;
        let principal: String = me.get("principal");
        let conversation = Conversation {
            kind: kind_from(&me.get::<String, _>("conv_kind"))?,
            id: me.get("conv_id"),
            thread: me.get("thread"),
        };
        let before = Some((me.get::<String, _>("root"), me.get::<i64, _>("created_ms")));
        let mut earlier = open_in(
            &mut tx,
            &at.profile.0,
            &conversation,
            &principal,
            before.as_ref(),
        )
        .await?;
        earlier.retain(|request| request.principal.0 == principal);
        let actor = PrincipalId(principal.clone());
        let (mut stopped, mut audits) = (Vec::new(), Vec::new());
        for request in &earlier {
            let id = &request.run.0;
            if cancel_tree(&mut tx, &at.profile.0, id, &actor, &mut audits).await? == 0 {
                continue;
            }
            stopped.push(preview(&request.text, STOPPED_PREVIEW_CHARS));
            audits.push(OwnedEntry::new(
                &at.profile.0,
                &principal,
                "run.cancel",
                id,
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
