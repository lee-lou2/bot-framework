//! Per-thread Slack progress stream ownership, sequential handoff across overlapping runs, and clean closure.
//!
//! At most one stream card is open per `(channel, thread_ts)`. Slack streams only into threads, so a 1:1 conversation
//! outside a thread shows a plain message instead, deleted before the answer the same way. The owning run keeps the stream until it finishes
//! or posts a reply, while other concurrent runs record their latest status in arrival order and take over once
//! the owner retires. Lock order: `ThreadStream` slot mutex → `SlackUx::active` leaf mutex.
use super::{SlackUx, TrackedRun};
use crate::{
    copy::Copy,
    slack::{
        api::{Body, Raw},
        channel::check_channel_passive,
    },
};
use bot_core::id::{ProfileId, RunId};
use serde_json::json;
use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

const MAX_DELETE_WAIT: Duration = Duration::from_secs(60);

struct OpenStream {
    run: RunId,
    /// An ordinary message instead of a stream.
    plain: bool,
    ts: String,
    title: String,
    profile: ProfileId,
    workspace: String,
    team_id: String,
    catch_all: bool,
}

struct QueuedRun {
    seq: u64,
    run: RunId,
    profile: ProfileId,
    workspace: String,
    team_id: String,
    user_id: String,
    catch_all: bool,
    status: Option<String>,
}

#[derive(Default)]
pub(super) struct ThreadStream {
    open: Option<OpenStream>,
    // Active display candidates ordered by arrival `seq` (oldest first).
    queue: Vec<QueuedRun>,
    // Runs whose final reply has started or finished; blocks late polls from re-entering the queue or opening a card.
    closed: HashSet<RunId>,
    // In-flight Slack replies in this thread; defers opening the next run's stream until posted below the reply.
    posting: Arc<AtomicUsize>,
}

impl ThreadStream {
    pub(super) fn is_empty(&self) -> bool {
        self.open.is_none()
            && self.queue.is_empty()
            && self.closed.is_empty()
            && self.posting.load(Ordering::Acquire) == 0
    }
}

/// Defers reopening the next queued run's progress stream until an in-flight Slack reply finishes posting.
pub(in crate::slack) struct ReplyStreamGuard {
    ux: Option<Arc<SlackUx>>,
    channel: String,
    thread_ts: String,
    posting: Option<Arc<AtomicUsize>>,
}

impl ReplyStreamGuard {
    fn noop() -> Self {
        Self {
            ux: None,
            channel: String::new(),
            thread_ts: String::new(),
            posting: None,
        }
    }

    pub(in crate::slack) async fn finish(mut self) {
        if let Some(posting) = self.posting.take() {
            posting.fetch_sub(1, Ordering::AcqRel);
        }
        let Some(ux) = self.ux.take() else { return };
        ux.resume_stream(&self.channel, &self.thread_ts).await;
    }
}

impl Drop for ReplyStreamGuard {
    fn drop(&mut self) {
        if let Some(posting) = self.posting.take() {
            posting.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

fn log_passive_failure(method: &str, raw: &Raw) {
    match raw {
        Raw::Ok(_) => {}
        Raw::Error(code) => {
            tracing::debug!(method, error = %code, "Slack progress API call rejected");
        }
        Raw::RateLimited(wait) => {
            tracing::debug!(
                method,
                wait_ms = wait.as_millis() as u64,
                "Slack progress API rate limited"
            );
        }
        Raw::BeforeWrite | Raw::TokenRejected | Raw::Unknown => {
            tracing::debug!(method, ?raw, "Slack progress API call failed");
        }
    }
}

fn plain_status(title: &str, copy: &Copy) -> String {
    copy.fill("⏳ {doing}", &[("doing", title)])
}

fn task_chunk(title: &str, status: &str) -> serde_json::Value {
    json!({
        "type": "task_update",
        "id": "status",
        "title": title,
        "status": status
    })
}

impl SlackUx {
    /// Records `info.run`'s latest progress status and updates the thread's single stream if this run owns it.
    pub(super) async fn update_status(&self, seq: u64, info: &TrackedRun, status: Option<&str>) {
        let status = status.filter(|s| !s.is_empty()).map(str::to_owned);
        let slot = self.stream_slot(&info.channel, &info.thread_ts);
        let mut guard = slot.lock().await;
        if guard.closed.contains(&info.run) {
            return;
        }
        if let Some(entry) = guard.queue.iter_mut().find(|q| q.run == info.run) {
            entry.status = status;
        } else {
            let pos = guard
                .queue
                .iter()
                .position(|q| q.seq > seq)
                .unwrap_or(guard.queue.len());
            guard.queue.insert(
                pos,
                QueuedRun {
                    seq,
                    run: info.run.clone(),
                    profile: info.profile.clone(),
                    workspace: info.workspace.clone(),
                    team_id: info.team.clone(),
                    user_id: info.user.clone(),
                    catch_all: info.catch_all,
                    status,
                },
            );
        }
        self.sync_stream(&mut guard, &info.channel, &info.thread_ts, true)
            .await;
    }

    /// Closes `run`'s progress stream (if it owns the thread's open card) before posting a reply and defers
    /// opening the next queued run's card until `ReplyStreamGuard::finish` runs after the reply is posted.
    pub(in crate::slack) async fn begin_reply(
        self: &Arc<Self>,
        channel: &str,
        thread_ts: &str,
        run: &RunId,
        mark_closed: bool,
    ) -> ReplyStreamGuard {
        let slot = if mark_closed && self.active_by_run(&run.0).is_some() {
            Some(self.stream_slot(channel, thread_ts))
        } else {
            self.existing_stream_slot(channel, thread_ts)
        };
        let Some(slot) = slot else {
            return ReplyStreamGuard::noop();
        };
        let mut guard = slot.lock().await;
        if mark_closed {
            guard.queue.retain(|q| q.run != *run);
            if self.active_by_run(&run.0).is_some() {
                guard.closed.insert(run.clone());
            }
        }
        let posting = guard.posting.clone();
        posting.fetch_add(1, Ordering::AcqRel);
        let reply_guard = ReplyStreamGuard {
            ux: Some(self.clone()),
            channel: channel.to_owned(),
            thread_ts: thread_ts.to_owned(),
            posting: Some(posting),
        };
        if guard.open.as_ref().is_some_and(|o| o.run == *run)
            && let Some(open) = guard.open.take()
        {
            let keep_processing = !mark_closed
                || !guard.queue.is_empty()
                || self.has_other_unclosed_active(channel, thread_ts, run, &guard.closed);
            self.close_and_delete_stream(&open, channel, keep_processing)
                .await;
        }
        drop(guard);
        drop(slot);
        reply_guard
    }

    async fn resume_stream(&self, channel: &str, thread_ts: &str) {
        let Some(slot) = self.existing_stream_slot(channel, thread_ts) else {
            return;
        };
        let mut guard = slot.lock().await;
        self.sync_stream(&mut guard, channel, thread_ts, true).await;
        drop(guard);
        drop(slot);
        self.prune_stream_slot(channel, thread_ts);
    }

    /// Retires `run` when its watcher exits, closing its owned stream and handing off to the next queued run
    /// unless `reopen` is false (graceful shutdown).
    pub(super) async fn retire_run(
        &self,
        channel: &str,
        thread_ts: &str,
        run: &RunId,
        reopen: bool,
    ) {
        let Some(slot) = self.existing_stream_slot(channel, thread_ts) else {
            return;
        };
        let mut guard = slot.lock().await;
        guard.queue.retain(|q| q.run != *run);
        guard.closed.remove(run);
        if guard.open.as_ref().is_some_and(|o| o.run == *run)
            && let Some(open) = guard.open.take()
        {
            let keep_processing = reopen
                && (!guard.queue.is_empty()
                    || self.has_other_unclosed_active(channel, thread_ts, run, &guard.closed));
            self.close_and_delete_stream(&open, channel, keep_processing)
                .await;
        }
        if reopen {
            self.sync_stream(&mut guard, channel, thread_ts, true).await;
        }
        drop(guard);
        drop(slot);
        self.prune_stream_slot(channel, thread_ts);
    }

    async fn sync_stream(
        &self,
        guard: &mut ThreadStream,
        channel: &str,
        thread_ts: &str,
        allow_open: bool,
    ) {
        if let Some(open) = guard.open.as_ref() {
            let copy = &self.creds.host().copy;
            let desired = guard
                .queue
                .iter()
                .find(|q| q.run == open.run)
                .and_then(|q| q.status.as_deref())
                .map(|title| {
                    if open.plain {
                        plain_status(title, copy)
                    } else {
                        title.to_owned()
                    }
                });
            match desired {
                Some(rendered) if rendered == open.title => return,
                Some(rendered) => {
                    let Some(token) = self.creds.bot_token(&open.profile, &open.workspace).await
                    else {
                        return;
                    };
                    if open.catch_all
                        && !check_channel_passive(&self.creds, &token, channel, &open.team_id).await
                    {
                        if let Some(open) = guard.open.take() {
                            self.close_and_delete_stream(&open, channel, false).await;
                        }
                        return;
                    }
                    let ts = open.ts.clone();
                    let mut body = json!({"channel": channel, "ts": ts});
                    let method = if open.plain {
                        body["text"] = json!(&rendered);
                        "chat.update"
                    } else {
                        body["chunks"] = json!([task_chunk(&rendered, "in_progress")]);
                        "chat.appendStream"
                    };
                    let raw = self
                        .creds
                        .call_passive(method, &token, Body::Json(&body))
                        .await;
                    match raw {
                        Raw::Ok(_) => {
                            if let Some(open) = guard.open.as_mut() {
                                open.title = rendered;
                            }
                        }
                        Raw::Error(_) => {
                            log_passive_failure(method, &raw);
                            guard.open = None;
                            let del = json!({"channel": channel, "ts": ts});
                            let del_raw = self
                                .creds
                                .call_passive("chat.delete", &token, Body::Json(&del))
                                .await;
                            log_passive_failure("chat.delete", &del_raw);
                        }
                        _ => log_passive_failure(method, &raw),
                    }
                    return;
                }
                None => {
                    if let Some(open) = guard.open.take() {
                        let keep_processing = allow_open
                            && (guard.queue.iter().any(|q| q.status.is_some())
                                || self.has_other_unclosed_active(
                                    channel,
                                    thread_ts,
                                    &open.run,
                                    &guard.closed,
                                ));
                        self.close_and_delete_stream(&open, channel, keep_processing)
                            .await;
                    }
                }
            }
        }
        if !allow_open || guard.posting.load(Ordering::Acquire) > 0 {
            return;
        }
        let Some((run, profile, workspace, team_id, user_id, catch_all, title)) =
            guard.queue.iter().find_map(|q| {
                q.status.as_ref().map(|title| {
                    (
                        q.run.clone(),
                        q.profile.clone(),
                        q.workspace.clone(),
                        q.team_id.clone(),
                        q.user_id.clone(),
                        q.catch_all,
                        title.clone(),
                    )
                })
            })
        else {
            return;
        };
        let Some(token) = self.creds.bot_token(&profile, &workspace).await else {
            return;
        };
        if catch_all && !check_channel_passive(&self.creds, &token, channel, &team_id).await {
            return;
        }
        let plain = thread_ts.is_empty();
        let rendered = if plain {
            plain_status(&title, &self.creds.host().copy)
        } else {
            title
        };
        let mut body = json!({"channel": channel});
        let method = if plain {
            body["text"] = json!(&rendered);
            "chat.postMessage"
        } else {
            body["thread_ts"] = json!(thread_ts);
            body["chunks"] = json!([task_chunk(&rendered, "in_progress")]);
            if !team_id.is_empty() {
                body["recipient_team_id"] = json!(team_id);
            }
            if !user_id.is_empty() {
                body["recipient_user_id"] = json!(user_id);
            }
            "chat.startStream"
        };
        let raw = self
            .creds
            .call_passive(method, &token, Body::Json(&body))
            .await;
        match raw {
            Raw::Ok(val) => {
                if let Some(ts) = val["ts"].as_str() {
                    guard.open = Some(OpenStream {
                        run,
                        plain,
                        ts: ts.to_owned(),
                        title: rendered,
                        profile,
                        workspace,
                        team_id,
                        catch_all,
                    });
                }
            }
            _ => log_passive_failure(method, &raw),
        }
    }

    async fn close_and_delete_stream(
        &self,
        open: &OpenStream,
        channel: &str,
        keep_processing: bool,
    ) {
        let Some(token) = self.creds.bot_token(&open.profile, &open.workspace).await else {
            return;
        };
        if !open.plain {
            // Mark the task complete using chunks mode so Slack does not flash an error icon or reject with streaming_mode_mismatch.
            let mut stop_body = json!({
                "channel": channel,
                "ts": open.ts,
                "chunks": [task_chunk(&open.title, "complete")]
            });
            if keep_processing {
                stop_body["session_status"] = json!("processing");
            }
            let stop_raw = self
                .creds
                .call_passive("chat.stopStream", &token, Body::Json(&stop_body))
                .await;
            log_passive_failure("chat.stopStream", &stop_raw);
        }
        let del_body = json!({"channel": channel, "ts": open.ts});
        let deleted = self
            .creds
            .call_passive("chat.delete", &token, Body::Json(&del_body))
            .await;
        // Nothing else would ever take the progress line away, but the answer must not wait for it.
        if let Raw::RateLimited(wait) = deleted {
            let creds = self.creds.clone();
            tokio::spawn(async move {
                tokio::time::sleep(wait.min(MAX_DELETE_WAIT)).await;
                let again = creds
                    .call_passive("chat.delete", &token, Body::Json(&del_body))
                    .await;
                log_passive_failure("chat.delete", &again);
            });
            return;
        }
        log_passive_failure("chat.delete", &deleted);
    }
}
