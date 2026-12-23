//! Slack progress indicators (reactions and `chat.startStream` task cards) and thread stop controls.
//!
//! - Progress/reaction calls are best-effort and never block execution or reply delivery.
//! - Progress cards expose only fixed copy, role names, and tool names (never prompts, secrets, args, or drafts).
//! - Stop cancels the run tree via `RunAdmin::cancel` (audited) and is restricted to the requester or `admin`/`owner`.
mod cards;
mod stop;
mod stream;

pub use cards::{STOP_CONFIRM, STOP_CONTINUE};
pub use stop::StopWord;

use super::{channel::check_channel_passive, creds::Credentials};
use crate::{bounded::Bounded, ingress::FollowUps};
use bot_core::{
    id::{PrincipalId, ProfileId, RunId},
    intake::Replies,
    port::{RunAdmin, RunStore},
    state::RunState,
};
use cards::{STOP_ACK, STOP_FINISHED, describe_progress, stop_card_blocks};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use stream::ThreadStream;
use tokio_util::sync::CancellationToken;

pub(super) const EYES: &str = "eyes";
const DONE: &str = "white_check_mark";
const FAIL: &str = "x";

/// Default copy when a run dies; `slack.workspaces.<alias>.failure_notice` replaces it.
const FAILURE_NOTICE: &str = "Sorry, I couldn't finish that request. Please try again.";
/// A reply that was refused, or that may not have arrived.
pub(crate) const LOST_NOTICE: &str =
    "My answer may not have been posted. Please ask again if you can't see it.";

const POLL_EVERY: Duration = Duration::from_millis(750);
const WATCH_LIMIT: Duration = Duration::from_secs(30 * 60);
/// A 1:1 conversation shows its progress as a message, which notifies, so only slow requests get one.
const PLAIN_AFTER: Duration = Duration::from_secs(20);
const MAX_SEEN_RUNS: usize = 2048;

pub struct TrackedRun {
    pub profile: ProfileId,
    pub workspace: String,
    pub team: String,
    pub channel: String,
    /// Thread that receives the reply; empty for a 1:1 conversation outside any thread.
    pub thread_ts: String,
    pub msg_ts: String,
    pub user: String,
    pub principal: PrincipalId,
    pub run: RunId,
    pub catch_all: bool,
    /// Nobody called the bot, so nothing shows that it is reading along; a stop word still reaches the run.
    pub silent: bool,
}

pub(super) struct RunUxState {
    pub(super) step: usize,
    pub(super) doing: String,
    pub(super) stop_asked: bool,
    pub(super) stop_in_flight: bool,
    pub(super) stop_confirmed: bool,
    pub(super) stop_ts: String,
    pub(super) stopped_snapshot: Option<(usize, String, u64)>,
}

pub(super) struct ActiveRun {
    pub(super) seq: u64,
    pub(super) info: TrackedRun,
    pub(super) started: Instant,
    pub(super) st: Mutex<RunUxState>,
}

#[derive(Default)]
struct ActiveTable {
    // Keyed by RunId so overlapping runs in the same thread do not overwrite each other.
    by_run: HashMap<RunId, Arc<ActiveRun>>,
    // Ordered oldest-to-newest per thread so stop targets the most recent run.
    by_thread: HashMap<ThreadKey, Vec<RunId>>,
}

type ThreadKey = (String, String);
type StreamSlot = Arc<tokio::sync::Mutex<ThreadStream>>;

pub struct SlackUx {
    pub(super) creds: Arc<Credentials>,
    runs: Arc<dyn RunStore>,
    pub(super) admin: Arc<dyn RunAdmin>,
    follow_ups: Option<Arc<FollowUps>>,
    poll_every: Duration,
    watch_limit: Duration,
    plain_after: Duration,
    next_seq: AtomicU64,
    // Deduplicates duplicate events for the same run (e.g. app_mention + message.channels).
    seen: Mutex<Bounded<RunId>>,
    active: Mutex<ActiveTable>,
    streams: Mutex<HashMap<ThreadKey, StreamSlot>>,
}

impl SlackUx {
    pub fn new(creds: Arc<Credentials>, runs: Arc<dyn RunStore>, admin: Arc<dyn RunAdmin>) -> Self {
        Self {
            creds,
            runs,
            admin,
            follow_ups: None,
            poll_every: POLL_EVERY,
            watch_limit: WATCH_LIMIT,
            plain_after: PLAIN_AFTER,
            next_seq: AtomicU64::new(1),
            seen: Mutex::new(Bounded::new(MAX_SEEN_RUNS)),
            active: Mutex::new(ActiveTable::default()),
            streams: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub(super) fn with_follow_ups(mut self, follow_ups: Option<Arc<FollowUps>>) -> Self {
        self.follow_ups = follow_ups;
        self
    }

    /// Test-only: overrides the progress poll interval and watch deadline.
    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub(crate) fn with_watch_timing(mut self, poll_every: Duration, watch_limit: Duration) -> Self {
        self.poll_every = poll_every;
        self.watch_limit = watch_limit;
        self.plain_after = poll_every;
        self
    }

    fn key(channel: &str, thread_ts: &str) -> ThreadKey {
        (channel.to_owned(), thread_ts.to_owned())
    }

    fn stream_slot(&self, channel: &str, thread_ts: &str) -> StreamSlot {
        let key = Self::key(channel, thread_ts);
        self.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key)
            .or_default()
            .clone()
    }

    fn existing_stream_slot(&self, channel: &str, thread_ts: &str) -> Option<StreamSlot> {
        let key = Self::key(channel, thread_ts);
        self.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
    }

    fn prune_stream_slot(&self, channel: &str, thread_ts: &str) {
        let key = Self::key(channel, thread_ts);
        let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        let removable = map.get(&key).is_some_and(|slot| {
            Arc::strong_count(slot) == 1 && slot.try_lock().is_ok_and(|g| g.is_empty())
        });
        if removable {
            map.remove(&key);
        }
    }

    fn has_other_unclosed_active(
        &self,
        channel: &str,
        thread_ts: &str,
        run: &RunId,
        closed: &HashSet<RunId>,
    ) -> bool {
        let table = self.active.lock().unwrap_or_else(|e| e.into_inner());
        table
            .by_thread
            .get(&Self::key(channel, thread_ts))
            .is_some_and(|stack| stack.iter().any(|id| id != run && !closed.contains(id)))
    }

    fn remove_active(&self, info: &TrackedRun) {
        let mut table = self.active.lock().unwrap_or_else(|e| e.into_inner());
        table.by_run.remove(&info.run);
        let key = Self::key(&info.channel, &info.thread_ts);
        if let Some(stack) = table.by_thread.get_mut(&key) {
            stack.retain(|id| id != &info.run);
            if stack.is_empty() {
                table.by_thread.remove(&key);
            }
        }
    }

    /// Runs still active in a thread, newest first.
    pub(super) fn active_in_thread(&self, channel: &str, thread_ts: &str) -> Vec<Arc<ActiveRun>> {
        let table = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let stack = table.by_thread.get(&Self::key(channel, thread_ts));
        stack
            .into_iter()
            .flatten()
            .rev()
            .filter_map(|id| table.by_run.get(id).cloned())
            .collect()
    }

    pub(super) fn active_by_thread(
        &self,
        channel: &str,
        thread_ts: &str,
    ) -> Option<Arc<ActiveRun>> {
        self.active_in_thread(channel, thread_ts).into_iter().next()
    }

    pub(super) fn active_by_run(&self, run_id: &str) -> Option<Arc<ActiveRun>> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_run
            .get(&RunId(run_id.to_owned()))
            .cloned()
    }

    /// Starts background progress tracking (non-blocking for Slack ack).
    /// Returns `false` on duplicate `run` calls (e.g. `app_mention` + `message.channels`).
    pub fn track(self: &Arc<Self>, info: TrackedRun, stop: CancellationToken) -> bool {
        {
            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            if !seen.insert(info.run.clone()) {
                return false;
            }
        }
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let entry = Arc::new(ActiveRun {
            seq,
            info,
            started: Instant::now(),
            st: Mutex::new(RunUxState {
                step: 0,
                doing: self.creds.host().copy.say("Waiting in queue").to_owned(),
                stop_asked: false,
                stop_in_flight: false,
                stop_confirmed: false,
                stop_ts: String::new(),
                stopped_snapshot: None,
            }),
        });
        {
            let key = Self::key(&entry.info.channel, &entry.info.thread_ts);
            let run = entry.info.run.clone();
            let mut table = self.active.lock().unwrap_or_else(|e| e.into_inner());
            table.by_run.insert(run.clone(), entry.clone());
            table.by_thread.entry(key).or_default().push(run);
        }
        let ux = self.clone();
        tokio::spawn(async move {
            ux.watch_run(entry, stop).await;
        });
        true
    }

    async fn watch_run(self: Arc<Self>, active: Arc<ActiveRun>, stop: CancellationToken) {
        let info = &active.info;
        // Skip reactions and status cards for redelivered events of runs already in a terminal state.
        if let Ok(Some(progress)) = self
            .runs
            .progress(info.profile.clone(), info.run.clone())
            .await
            && progress.is_over()
        {
            self.remove_active(info);
            self.retire_run(&info.channel, &info.thread_ts, &info.run, false)
                .await;
            // Too late for progress feedback, but a run that died this fast has told the user nothing yet.
            if progress.state == RunState::Dead {
                self.tell_failure(info).await;
            }
            return;
        }
        if !info.silent {
            self.react(
                &info.profile,
                &info.workspace,
                &info.channel,
                &info.msg_ts,
                EYES,
            )
            .await;
        }

        let mut final_state: Option<RunState> = None;
        let mut lost = false;
        let deadline = tokio::time::Instant::now() + self.watch_limit;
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
                res = self.runs.progress(info.profile.clone(), info.run.clone()) => res,
            };
            let Ok(Some(progress)) = progress else {
                continue;
            };
            let elapsed_s = active.started.elapsed().as_secs();
            let copy = &self.creds.host().copy;
            let (step, shown, doing) = describe_progress(&progress, elapsed_s, copy);
            {
                let mut st = active.st.lock().unwrap_or_else(|e| e.into_inner());
                st.step = step;
                st.doing.clone_from(&doing);
            }
            if progress.is_over() {
                final_state = Some(progress.state);
                lost = progress.replies == Replies::Lost;
                break;
            }
            let shown = shown
                && !info.silent
                && !self.taken_over(&info.run)
                && (!info.thread_ts.is_empty() || active.started.elapsed() >= self.plain_after);
            self.update_status(active.seq, info, shown.then_some(doing.as_str()))
                .await;
        }

        // Deregister before retiring this run's stream, and only set a terminal reaction on confirmed completion.
        self.remove_active(info);
        self.retire_run(
            &info.channel,
            &info.thread_ts,
            &info.run,
            !stop.is_cancelled(),
        )
        .await;

        match final_state {
            Some(RunState::Succeeded) if info.silent => {}
            Some(RunState::Succeeded) => {
                self.settle_stop_notice(&active, STOP_FINISHED).await;
                self.finish_reaction(
                    &info.profile,
                    &info.workspace,
                    &info.channel,
                    &info.msg_ts,
                    if lost { FAIL } else { DONE },
                )
                .await;
                if lost {
                    self.post_notice(info, self.creds.host().copy.say(LOST_NOTICE))
                        .await;
                }
            }
            Some(RunState::Cancelled) if self.taken_over(&info.run) => {
                self.unreact(
                    &info.profile,
                    &info.workspace,
                    &info.channel,
                    &info.msg_ts,
                    EYES,
                )
                .await;
            }
            Some(RunState::Cancelled) => {
                self.settle_stop_notice(&active, STOP_ACK).await;
                let (step, doing, elapsed_s) = {
                    let mut st = active.st.lock().unwrap_or_else(|e| e.into_inner());
                    st.stopped_snapshot.take().unwrap_or_else(|| {
                        (
                            st.step,
                            st.doing.clone(),
                            active.started.elapsed().as_secs(),
                        )
                    })
                };
                let (blocks, fallback) =
                    stop_card_blocks(step, &doing, elapsed_s, true, None, &self.creds.host().copy);
                self.post_blocks(
                    &info.profile,
                    &info.workspace,
                    &info.channel,
                    &info.thread_ts,
                    blocks,
                    &fallback,
                )
                .await;
                self.finish_reaction(
                    &info.profile,
                    &info.workspace,
                    &info.channel,
                    &info.msg_ts,
                    FAIL,
                )
                .await;
            }
            Some(RunState::Dead) => {
                self.settle_stop_notice(&active, STOP_FINISHED).await;
                self.tell_failure(info).await;
            }
            // Watch deadline or graceful shutdown: run may still be active, so do not react with :x:.
            None | Some(_) => {}
        }
    }

    /// A follow-up answers for this run, so nothing more shows for it.
    fn taken_over(&self, run: &RunId) -> bool {
        let follow_ups = self.follow_ups.as_ref();
        follow_ups.is_some_and(|follow_ups| follow_ups.took(run))
    }

    /// Tells the requester that their run died, where they asked. Whoever did not call the bot gets only the mark.
    async fn tell_failure(&self, info: &TrackedRun) {
        self.finish_reaction(
            &info.profile,
            &info.workspace,
            &info.channel,
            &info.msg_ts,
            FAIL,
        )
        .await;
        if info.silent {
            return;
        }
        let workspace = self.creds.host().slack.workspaces.get(&info.workspace);
        let text = workspace
            .and_then(|ws| ws.failure_notice.as_deref())
            .unwrap_or(FAILURE_NOTICE);
        self.post_notice(info, text).await;
    }

    async fn post_notice(&self, info: &TrackedRun, text: &str) {
        if info.catch_all {
            let token = self.creds.bot_token(&info.profile, &info.workspace).await;
            let Some(token) = token else { return };
            if !check_channel_passive(&self.creds, &token, &info.channel, &info.team).await {
                return;
            }
        }
        let blocks = vec![json!({"type": "markdown", "text": text})];
        let posted = self
            .post_blocks(
                &info.profile,
                &info.workspace,
                &info.channel,
                &info.thread_ts,
                blocks,
                text,
            )
            .await;
        if posted.is_none() {
            tracing::warn!(profile = %info.profile.0, run = %info.run.0, "failed to deliver Slack notice");
        }
    }
}
