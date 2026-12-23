//! Slack stop handling (agent stop button, stop words, confirmation cards) and reaction/message helpers.
use super::{
    ActiveRun, EYES, RunUxState, SlackUx, TrackedRun,
    cards::{STOP_ACK, STOP_GONE, STOP_RESUMED, stop_card_blocks},
};
use crate::{
    identity,
    ingress::Ingress,
    slack::{
        api::{Body, Raw},
        blocks::markdown_block,
        frame::Button,
        socket::Installation,
    },
    stop::{NOT_YOURS, can_stop, leftovers, stopped_notice},
};
use bot_core::{
    id::{PrincipalId, ProfileId, RunId},
    port::Error,
    profile::Snapshot,
    state::{Conversation, RunState},
};
use serde_json::{Value, json};
use std::sync::Mutex;

/// Outcome of handling a stop word.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopWord {
    /// Nothing to stop; fall through to normal message intake.
    Pass,
    /// Stop was handled or definitively ignored (unauthorized or stale); safe to ack.
    Handled,
    /// Transient `Unavailable` error; do not ack so Slack redelivers.
    Retry,
}

/// Where a notice goes.
struct Place<'a> {
    profile: &'a ProfileId,
    workspace: &'a str,
    channel: &'a str,
    thread_ts: &'a str,
}

/// Clears `stop_in_flight` on drop (including panic/cancellation) to serialize concurrent `admin.cancel` calls.
struct InFlightGuard<'a>(&'a Mutex<RunUxState>);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop_in_flight = false;
    }
}

impl TrackedRun {
    fn place(&self) -> Place<'_> {
        Place {
            profile: &self.profile,
            workspace: &self.workspace,
            channel: &self.channel,
            thread_ts: &self.thread_ts,
        }
    }
}

impl SlackUx {
    /// Handles `agent_session_stopped` by posting a confirmation card; returns whether to ack (`false` only on `Unavailable`).
    pub async fn on_stop_requested(
        &self,
        ingress: &Ingress,
        install: &Installation,
        snapshot: Option<&Snapshot>,
        channel: &str,
        thread_ts: &str,
        user: &str,
    ) -> bool {
        let Some(active) = self.active_by_thread(channel, thread_ts) else {
            return true;
        };
        if active.info.profile != install.profile {
            return true;
        }
        // Fail closed on missing or malformed actor ID (never bypass authorization).
        let Some(actor) = (!user.is_empty())
            .then(|| identity::slack(&install.alias, user))
            .flatten()
        else {
            return true;
        };
        match ingress.verify_active().await {
            Ok(()) => {}
            Err(Error::Unavailable) => return false,
            Err(_) => return true,
        }
        if !can_stop(snapshot, &actor, &active.info.principal) {
            self.deny_stop(&active.info.place(), user).await;
            return true;
        }
        let (step, doing) = {
            let mut st = active.st.lock().unwrap_or_else(|e| e.into_inner());
            if st.stop_asked || st.stop_in_flight || st.stop_confirmed {
                return true;
            }
            st.stop_asked = true;
            (st.step, st.doing.clone())
        };
        let (blocks, fallback) = stop_card_blocks(
            step,
            &doing,
            active.started.elapsed().as_secs(),
            false,
            Some(&active.info.run.0),
            &self.creds.host().copy,
        );
        match self
            .post_blocks(
                &active.info.profile,
                &active.info.workspace,
                channel,
                thread_ts,
                blocks,
                &fallback,
            )
            .await
        {
            Some(ts) => {
                active.st.lock().unwrap_or_else(|e| e.into_inner()).stop_ts = ts;
            }
            None => {
                active
                    .st
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .stop_asked = false;
            }
        }
        true
    }

    /// Intercepts a stop word and cancels what the actor means by it. Without a mention (`called`) it may be meant for
    /// somebody else, so it reaches only what is running in that thread.
    pub async fn on_stop_word(
        &self,
        ingress: &Ingress,
        install: &Installation,
        snapshot: Option<&Snapshot>,
        conversation: &Conversation,
        user: &str,
        called: bool,
    ) -> StopWord {
        let Some(actor) = (!user.is_empty())
            .then(|| identity::slack(&install.alias, user))
            .flatten()
        else {
            return StopWord::Pass;
        };
        match ingress.verify_active().await {
            Ok(()) => {}
            Err(Error::Unavailable) => return StopWord::Retry,
            Err(_) => return StopWord::Handled,
        }
        let home = Place {
            profile: &install.profile,
            workspace: &install.alias,
            channel: &conversation.id,
            thread_ts: conversation.thread.as_deref().unwrap_or_default(),
        };
        let open =
            self.admin
                .open_requests(install.profile.clone(), conversation.clone(), actor.clone());
        let mut open = match open.await {
            Ok(open) => open,
            Err(Error::Unavailable) => return StopWord::Retry,
            Err(_) => return StopWord::Pass,
        };
        open.retain(|request| {
            let active = self.active_by_run(&request.run.0);
            called || active.is_some_and(|active| active.info.thread_ts == home.thread_ts)
        });
        if open.is_empty() {
            return StopWord::Pass;
        }
        open.retain(|request| can_stop(snapshot, &actor, &request.principal));
        if open.is_empty() {
            self.deny_stop(&home, user).await;
            return StopWord::Handled;
        }
        let (mut settled, mut shown, mut stopped) = (true, false, Vec::new());
        for request in open {
            let run = &request.run;
            if let Some(active) = self.active_by_run(&run.0) {
                shown |= active.info.thread_ts == home.thread_ts;
                settled &= self.confirm_stop(&active, actor.clone()).await;
            } else {
                settled &= self
                    .cancel(&install.profile, run, actor.clone())
                    .await
                    .is_some();
            }
            // It may have finished in the moment before the cancellation.
            let now = self
                .runs
                .progress(install.profile.clone(), run.clone())
                .await;
            let state = now.ok().flatten().map(|progress| progress.state);
            if !matches!(state, Some(RunState::Succeeded | RunState::Dead)) {
                stopped.push(request);
            }
        }
        if !settled {
            return StopWord::Retry;
        }
        let copy = &self.creds.host().copy;
        let mut lines = Vec::new();
        // The card appears where the stopped request runs, which this process may not know or may be another thread.
        if !shown {
            lines.push(if stopped.is_empty() {
                copy.say(STOP_GONE).to_owned()
            } else {
                stopped_notice(copy, &stopped)
            });
        }
        lines.extend(leftovers(copy, &stopped));
        if !lines.is_empty() {
            let text = lines.join("\n");
            let blocks = vec![markdown_block(&text)];
            self.post_blocks(
                home.profile,
                home.workspace,
                home.channel,
                home.thread_ts,
                blocks,
                &text,
            )
            .await;
        }
        StopWord::Handled
    }

    /// Handles the confirmation card's Stop/Continue buttons; returns whether to ack (`false` only on `Unavailable`).
    pub async fn on_stop_button(
        &self,
        ingress: &Ingress,
        install: &Installation,
        snapshot: Option<&Snapshot>,
        button: &Button,
        confirm: bool,
    ) -> bool {
        match ingress.verify_active().await {
            Ok(()) => {}
            Err(Error::Unavailable) => return false,
            Err(_) => return true,
        }
        let active = self.active_by_run(&button.value);
        let state = active.as_ref().map(|r| {
            let st = r.st.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.stop_confirmed,
                st.stop_in_flight,
                st.stop_asked,
                st.stop_ts.clone(),
            )
        });
        match (&active, state) {
            (Some(_), Some((true, _, _, _))) | (Some(_), Some((_, true, _, _))) => true,
            (Some(active), Some((false, false, true, stop_ts)))
                if active.info.profile == install.profile
                    && (stop_ts.is_empty() || stop_ts == button.message_ts) =>
            {
                let Some(actor) = (!button.user.is_empty())
                    .then(|| identity::slack(&install.alias, &button.user))
                    .flatten()
                else {
                    return true;
                };
                if !can_stop(snapshot, &actor, &active.info.principal) {
                    self.deny_stop(&active.info.place(), &button.user).await;
                    return true;
                }
                if confirm {
                    self.confirm_stop(active, actor).await
                } else {
                    let reset = {
                        let mut st = active.st.lock().unwrap_or_else(|e| e.into_inner());
                        if !st.stop_confirmed && !st.stop_in_flight {
                            st.stop_asked = false;
                            true
                        } else {
                            false
                        }
                    };
                    if reset {
                        self.settle_stop_notice(active, STOP_RESUMED).await;
                    }
                    true
                }
            }
            _ => {
                self.update_plain(
                    &install.profile,
                    &install.alias,
                    &button.channel,
                    &button.message_ts,
                    STOP_GONE,
                )
                .await;
                true
            }
        }
    }

    /// Commits cancellation in storage before marking confirmed and posting `STOP_ACK`.
    /// Returns `false` on `Error::Unavailable` so Slack does not ack and redelivers.
    async fn confirm_stop(&self, active: &ActiveRun, actor: PrincipalId) -> bool {
        let snapshot = {
            let mut st = active.st.lock().unwrap_or_else(|e| e.into_inner());
            if st.stop_confirmed || st.stop_in_flight {
                return true;
            }
            st.stop_in_flight = true;
            (
                st.step,
                st.doing.clone(),
                active.started.elapsed().as_secs(),
            )
        };
        let _guard = InFlightGuard(&active.st);
        let cancelled = self
            .cancel(&active.info.profile, &active.info.run, actor)
            .await;
        if cancelled == Some(true) {
            {
                let mut st = active.st.lock().unwrap_or_else(|e| e.into_inner());
                st.stop_confirmed = true;
                st.stopped_snapshot = Some(snapshot);
            }
            drop(_guard);
            self.settle_stop_notice(active, STOP_ACK).await;
        }
        cancelled.is_some()
    }

    /// `None` when the store did not answer, and otherwise whether it accepted the cancellation.
    async fn cancel(&self, profile: &ProfileId, run: &RunId, actor: PrincipalId) -> Option<bool> {
        let cancel = self.admin.cancel(
            profile.clone(),
            run.clone(),
            actor,
            "slack_user_stop".into(),
        );
        match cancel.await {
            Ok(()) => Some(true),
            Err(Error::Unavailable) => {
                tracing::warn!(run = %run.0, "transient failure cancelling Slack run");
                None
            }
            Err(error) => {
                tracing::warn!(?error, run = %run.0, "failed to cancel Slack run");
                Some(false)
            }
        }
    }

    pub(super) async fn settle_stop_notice(&self, active: &ActiveRun, text: &str) {
        let ts = std::mem::take(&mut active.st.lock().unwrap_or_else(|e| e.into_inner()).stop_ts);
        if !ts.is_empty() {
            self.update_plain(
                &active.info.profile,
                &active.info.workspace,
                &active.info.channel,
                &ts,
                text,
            )
            .await;
        }
    }

    async fn deny_stop(&self, place: &Place<'_>, user: &str) {
        if user.is_empty() {
            return;
        }
        let Some(token) = self.creds.bot_token(place.profile, place.workspace).await else {
            return;
        };
        let copy = &self.creds.host().copy;
        let text = copy.say(NOT_YOURS);
        let mut body = json!({"channel": place.channel, "user": user, "text": text});
        if !place.thread_ts.is_empty() {
            body["thread_ts"] = json!(place.thread_ts);
        }
        let _ = self
            .creds
            .call("chat.postEphemeral", &token, Body::Json(&body))
            .await;
    }

    pub(super) async fn react(
        &self,
        profile: &ProfileId,
        workspace: &str,
        channel: &str,
        ts: &str,
        name: &str,
    ) {
        let Some(token) = self.creds.bot_token(profile, workspace).await else {
            return;
        };
        let body = json!({"channel": channel, "timestamp": ts, "name": name});
        let _ = self
            .creds
            .call_passive("reactions.add", &token, Body::Json(&body))
            .await;
    }

    pub(super) async fn unreact(
        &self,
        profile: &ProfileId,
        workspace: &str,
        channel: &str,
        ts: &str,
        name: &str,
    ) {
        let Some(token) = self.creds.bot_token(profile, workspace).await else {
            return;
        };
        let body = json!({"channel": channel, "timestamp": ts, "name": name});
        let _ = self
            .creds
            .call_passive("reactions.remove", &token, Body::Json(&body))
            .await;
    }

    pub(super) async fn finish_reaction(
        &self,
        profile: &ProfileId,
        workspace: &str,
        channel: &str,
        ts: &str,
        final_emoji: &str,
    ) {
        tokio::join!(
            self.unreact(profile, workspace, channel, ts, EYES),
            self.react(profile, workspace, channel, ts, final_emoji),
        );
    }

    pub(super) async fn post_blocks(
        &self,
        profile: &ProfileId,
        workspace: &str,
        channel: &str,
        thread_ts: &str,
        blocks: Vec<Value>,
        text: &str,
    ) -> Option<String> {
        let token = self.creds.bot_token(profile, workspace).await?;
        let mut body = json!({
            "channel": channel,
            "blocks": blocks,
            "text": text,
            "unfurl_links": false,
            "unfurl_media": false
        });
        if !thread_ts.is_empty() {
            body["thread_ts"] = json!(thread_ts);
        }
        match self
            .creds
            .call("chat.postMessage", &token, Body::Json(&body))
            .await
        {
            Raw::Ok(val) => val["ts"].as_str().map(str::to_owned),
            _ => None,
        }
    }

    async fn update_plain(
        &self,
        profile: &ProfileId,
        workspace: &str,
        channel: &str,
        ts: &str,
        text: &str,
    ) {
        if ts.is_empty() {
            return;
        }
        let Some(token) = self.creds.bot_token(profile, workspace).await else {
            return;
        };
        let text = self.creds.host().copy.say(text);
        let body = json!({"channel": channel, "ts": ts, "text": text, "blocks": []});
        let _ = self
            .creds
            .call("chat.update", &token, Body::Json(&body))
            .await;
    }
}
