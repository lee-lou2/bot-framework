//! Telegram progress feedback (eyes reaction, typing heartbeat, failure notice), stop words, and bounded reply-target tracking.
//!
//! All feedback calls are strictly best-effort and never block intake or reply delivery.
use super::{api::Raw, creds::Credentials, send::Target};
use crate::{
    slack::ux::LOST_NOTICE,
    stop::{NOT_YOURS, can_stop},
};
use bot_core::{
    id::{PrincipalId, ProfileId, RunId},
    intake::{Replies, RunProgress},
    port::{Error, RunAdmin, RunStore},
    profile::Snapshot,
    state::RunState,
};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// Verified emojis from Telegram Bot API `ReactionTypeEmoji`.
pub(crate) const EYES: &str = "👀";
pub(crate) const DONE: &str = "👍";

/// Default copy when a run dies; `telegram.bots.<alias>.failure_notice` replaces it.
const FAILURE_NOTICE: &str = "Sorry, I couldn't finish that request. Please try again.";
const STOPPED: &str = "🛑 Stopped. Anything already done stays done.";
const TOO_LATE: &str = "This task has already finished or the prompt has expired.";
const NOTICE_ATTEMPTS: usize = 3;
const NOTICE_RETRY: Duration = Duration::from_millis(250);
const MAX_NOTICE_WAIT: Duration = Duration::from_secs(60);

const POLL_EVERY: Duration = Duration::from_secs(1);
const TYPING_EVERY: Duration = Duration::from_secs(4);
const WATCH_LIMIT: Duration = Duration::from_secs(30 * 60);
const MAX_TRACKED: usize = 2048;

/// Where a message was written and by whom.
#[derive(Clone)]
pub(crate) struct Origin {
    pub profile: ProfileId,
    pub alias: String,
    pub chat_id: i64,
    pub message_id: u64,
    pub thread_id: Option<u64>,
    pub principal: PrincipalId,
}

impl Origin {
    fn same_room(&self, other: &Self) -> bool {
        (&self.profile, &self.alias, self.chat_id, self.thread_id)
            == (&other.profile, &other.alias, other.chat_id, other.thread_id)
    }

    /// The same conversation; in groups, as an answer to the message itself.
    fn target(&self) -> Target {
        Target {
            chat_id: self.chat_id,
            thread_id: self.thread_id,
            reply_to_message_id: (self.chat_id < 0).then_some(self.message_id),
        }
    }
}

#[derive(Clone)]
pub(crate) struct TrackedRun {
    pub origin: Origin,
    pub run: RunId,
}

/// What a stop word did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StopWord {
    /// Nothing is running here, so the message is an ordinary request.
    Pass,
    Handled,
    /// The store did not answer; the same update must be read again.
    Retry,
}

#[derive(Default)]
struct SeenRuns {
    set: HashSet<RunId>,
    order: VecDeque<RunId>,
}

impl SeenRuns {
    fn claim(&mut self, run: RunId) -> bool {
        if !self.set.insert(run.clone()) {
            return false;
        }
        self.order.push_back(run);
        while self.order.len() > MAX_TRACKED {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

/// Bounded in-memory map from accepted `RunId` to triggering Telegram `message_id` for group `reply_parameters`.
#[derive(Default)]
pub(crate) struct ReplyTargets {
    inner: Mutex<ReplyTargetMap>,
}

#[derive(Default)]
struct ReplyTargetMap {
    map: HashMap<RunId, u64>,
    order: VecDeque<RunId>,
}

impl ReplyTargets {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn record(&self, run: RunId, message_id: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.map.insert(run.clone(), message_id).is_none() {
            inner.order.push_back(run);
            while inner.order.len() > MAX_TRACKED {
                if let Some(old) = inner.order.pop_front() {
                    inner.map.remove(&old);
                }
            }
        }
    }

    pub(crate) fn get(&self, run: &RunId) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .get(run)
            .copied()
    }
}

/// True while the bot itself is working, including through a delegated child, but not while a person must act.
fn shows_typing(progress: &RunProgress) -> bool {
    !progress.waiting_approval
        && match progress.state {
            RunState::Ready | RunState::Leased => true,
            RunState::Waiting => progress.active_agent.is_some(),
            _ => false,
        }
}

pub(crate) struct TelegramUx {
    creds: Arc<Credentials>,
    runs: Arc<dyn RunStore>,
    admin: Arc<dyn RunAdmin>,
    poll_every: Duration,
    typing_every: Duration,
    watch_limit: Duration,
    seen: Mutex<SeenRuns>,
    /// Requests not known to have finished, oldest first, so a stop word can reach them.
    open: Mutex<VecDeque<TrackedRun>>,
}

impl TelegramUx {
    pub(crate) fn new(
        creds: Arc<Credentials>,
        runs: Arc<dyn RunStore>,
        admin: Arc<dyn RunAdmin>,
    ) -> Self {
        Self {
            creds,
            runs,
            admin,
            poll_every: POLL_EVERY,
            typing_every: TYPING_EVERY,
            watch_limit: WATCH_LIMIT,
            seen: Mutex::new(SeenRuns::default()),
            open: Mutex::default(),
        }
    }

    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub(crate) fn with_timing(
        mut self,
        poll_every: Duration,
        typing_every: Duration,
        watch_limit: Duration,
    ) -> Self {
        self.poll_every = poll_every;
        self.typing_every = typing_every;
        self.watch_limit = watch_limit;
        self
    }

    /// Starts background reaction and typing lifecycle tracking; returns false if `run` was already tracked.
    pub(crate) fn track(self: &Arc<Self>, info: TrackedRun, stop: CancellationToken) -> bool {
        {
            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            if !seen.claim(info.run.clone()) {
                return false;
            }
        }
        {
            let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
            open.push_back(info.clone());
            let excess = open.len().saturating_sub(MAX_TRACKED);
            open.drain(..excess);
        }
        let ux = self.clone();
        tokio::spawn(async move {
            ux.watch_run(info, stop).await;
        });
        true
    }

    fn forget(&self, run: &RunId) {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        open.retain(|tracked| tracked.run != *run);
    }

    /// Cancels the unfinished requests of this room that the caller made, or for an admin without any, everybody's.
    pub(crate) async fn stop_room(&self, call: &Origin, snapshot: &Snapshot) -> StopWord {
        let tracked: Vec<TrackedRun> = {
            let open = self.open.lock().unwrap_or_else(|e| e.into_inner());
            let here = open.iter().filter(|run| run.origin.same_room(call));
            here.cloned().collect()
        };
        let mut running = Vec::new();
        for run in tracked {
            match self.state(&run).await {
                Ok(Some(state)) if !state.is_final() => running.push(run),
                Err(Error::Unavailable) => return StopWord::Retry,
                Ok(_) | Err(_) => {}
            }
        }
        if running.is_empty() {
            return StopWord::Pass;
        }
        if running
            .iter()
            .any(|run| run.origin.principal == call.principal)
        {
            running.retain(|run| run.origin.principal == call.principal);
        }
        running.retain(|run| can_stop(Some(snapshot), &call.principal, &run.origin.principal));
        let mut notice = if running.is_empty() {
            NOT_YOURS
        } else {
            TOO_LATE
        };
        for run in &running {
            let cancel = self.admin.cancel(
                run.origin.profile.clone(),
                run.run.clone(),
                call.principal.clone(),
                "telegram_user_stop".into(),
            );
            match cancel.await {
                Ok(()) => {}
                Err(Error::Unavailable) => return StopWord::Retry,
                Err(error) => {
                    tracing::warn!(?error, run = %run.run.0, "failed to cancel Telegram run");
                    continue;
                }
            }
            // It may have finished in the moment before the cancellation.
            if !matches!(
                self.state(run).await,
                Ok(Some(RunState::Succeeded | RunState::Dead))
            ) {
                notice = STOPPED;
            }
        }
        self.say(call, self.creds.host().copy.say(notice)).await;
        StopWord::Handled
    }

    async fn progress(&self, run: &TrackedRun) -> Result<Option<RunProgress>, Error> {
        let profile = run.origin.profile.clone();
        self.runs.progress(profile, run.run.clone()).await
    }

    async fn state(&self, run: &TrackedRun) -> Result<Option<RunState>, Error> {
        Ok(self.progress(run).await?.map(|progress| progress.state))
    }

    /// Posts one line next to `origin`; best-effort.
    async fn say(&self, origin: &Origin, text: &str) {
        if let Some(token) = self.creds.bot_token(&origin.profile, &origin.alias).await {
            let body = origin.target().text_body(text, true);
            let _ = self.creds.call_json("sendMessage", &token, &body).await;
        }
    }

    async fn watch_run(self: Arc<Self>, info: TrackedRun, stop: CancellationToken) {
        let first = self.progress(&info).await;
        if let Ok(Some(progress)) = first
            && progress.is_over()
        {
            self.forget(&info.run);
            // Too late for progress feedback, but a run that died this fast has told the user nothing yet.
            if progress.state == RunState::Dead {
                self.send_failure_notice(&info, &stop).await;
            }
            return;
        }
        self.set_reaction(&info.origin, Some(EYES)).await;

        let deadline = tokio::time::Instant::now() + self.watch_limit;
        let mut last_typing: Option<Instant> = None;
        let mut final_state: Option<RunState> = None;
        let mut lost = false;
        let mut first = true;

        while tokio::time::Instant::now() < deadline {
            if first {
                first = false;
                if stop.is_cancelled() {
                    break;
                }
            } else {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep_until(deadline) => break,
                    _ = tokio::time::sleep(self.poll_every) => {}
                }
            }
            let progress = tokio::select! {
                _ = stop.cancelled() => break,
                _ = tokio::time::sleep_until(deadline) => break,
                res = self.progress(&info) => res,
            };
            let Ok(Some(progress)) = progress else {
                continue;
            };
            if progress.is_over() {
                final_state = Some(progress.state);
                lost = progress.replies == Replies::Lost;
                self.forget(&info.run);
                break;
            }
            if shows_typing(&progress)
                && last_typing.is_none_or(|t| t.elapsed() >= self.typing_every)
            {
                self.send_typing(&info.origin).await;
                last_typing = Some(Instant::now());
            }
        }

        match final_state {
            Some(RunState::Succeeded) if lost => {
                self.set_reaction(&info.origin, None).await;
                self.say(&info.origin, self.creds.host().copy.say(LOST_NOTICE))
                    .await;
            }
            Some(RunState::Succeeded) => self.set_reaction(&info.origin, Some(DONE)).await,
            Some(RunState::Dead) => {
                self.set_reaction(&info.origin, None).await;
                self.send_failure_notice(&info, &stop).await;
            }
            Some(RunState::Cancelled) => self.set_reaction(&info.origin, None).await,
            None | Some(_) => {}
        }
    }

    /// Tells the requester that their run died, retrying only refusals Telegram confirms were not delivered.
    async fn send_failure_notice(&self, info: &TrackedRun, stop: &CancellationToken) {
        let origin = &info.origin;
        let bot = self.creds.host().telegram.bots.get(&origin.alias);
        let text = bot.and_then(|bot| bot.failure_notice.as_deref());
        let body = origin
            .target()
            .text_body(text.unwrap_or(FAILURE_NOTICE), true);
        for _ in 0..NOTICE_ATTEMPTS {
            let raw = match self.creds.bot_token(&origin.profile, &origin.alias).await {
                Some(token) => self.creds.call_json("sendMessage", &token, &body).await,
                None => Raw::BeforeWrite,
            };
            let pause = match raw {
                Raw::BeforeWrite | Raw::TokenRejected => NOTICE_RETRY,
                Raw::RateLimited(wait) => wait.min(MAX_NOTICE_WAIT),
                Raw::Error(_, _) => break,
                Raw::Ok(_) | Raw::Unknown | Raw::Conflict => return,
            };
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(pause) => {}
            }
        }
        tracing::warn!(profile = %origin.profile.0, run = %info.run.0, "failed to deliver Telegram failure notice");
    }

    async fn set_reaction(&self, info: &Origin, emoji: Option<&str>) {
        let Some(token) = self.creds.bot_token(&info.profile, &info.alias).await else {
            return;
        };
        let _ = self
            .creds
            .api()
            .set_message_reaction(&token, info.chat_id, info.message_id, emoji)
            .await;
    }

    async fn send_typing(&self, info: &Origin) {
        let Some(token) = self.creds.bot_token(&info.profile, &info.alias).await else {
            return;
        };
        let mut body = json!({"chat_id": info.chat_id, "action": "typing"});
        if let Some(thread_id) = info.thread_id {
            body["message_thread_id"] = json!(thread_id);
        }
        let _ = self.creds.call_json("sendChatAction", &token, &body).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_targets_and_seen_runs_stay_bounded() {
        let targets = ReplyTargets::new();
        targets.record(RunId("r1".into()), 10);
        assert_eq!(targets.get(&RunId("r1".into())), Some(10));
        for i in 0..MAX_TRACKED {
            targets.record(RunId(format!("fill-{i}")), i as u64 + 1);
        }
        assert_eq!(targets.get(&RunId("r1".into())), None);
        assert_eq!(targets.get(&RunId("fill-0".into())), Some(1));

        let mut seen = SeenRuns::default();
        assert!(seen.claim(RunId("a".into())));
        assert!(!seen.claim(RunId("a".into())));
    }
}
