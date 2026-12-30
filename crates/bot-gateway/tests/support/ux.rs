//! Shared test doubles (`UxStore`, `FakeAdmin`, `UnavailableActive`, `UxRig`) for `SlackGateway::with_ux` integration tests.
use super::{default_secrets, host, personal};
use bot_core::{
    command::{
        Accept, AcceptExtras, Beat, Completion, Failure, Finish, Retry, RunOutcome, Step, Turn,
    },
    id::{Attempt, PrincipalId, ProfileId, RunId, ToolId},
    intake::{Replies, RequestKey, RequestState, RunProgress},
    port::{Error, OpenRequest, Reply, RunAdmin, RunStore},
    state::{Conversation, ConversationKind, RunContext, RunState},
};
use bot_gateway::{
    active::ActiveCheck,
    ingress::Ingress,
    slack::{SlackError, SlackGateway, api::SlackApi},
    testing::{
        ports::{MemoryBroker, MemoryLedger, MemoryThreads},
        slack::FakeSlack,
        *,
    },
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Semaphore, task::JoinHandle};
use tokio_util::sync::CancellationToken;

/// `MemoryStore` wrapper with controllable per-run `RunProgress` snapshots.
#[derive(Default)]
pub struct UxStore {
    pub inner: Arc<MemoryStore>,
    progress: Mutex<HashMap<RunId, RunProgress>>,
    accepted_as: Mutex<Option<RunState>>,
}

impl UxStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MemoryStore::new(),
            ..Self::default()
        })
    }

    /// Reports newly accepted runs in this state from their first poll (`Leased` otherwise).
    pub fn accept_as(&self, state: RunState) {
        *self.accepted_as.lock().unwrap() = Some(state);
    }

    pub fn set_progress(&self, run: &RunId, state: RunState) {
        self.set_progress_detail(run, state, None, None);
    }

    pub fn set_progress_detail(
        &self,
        run: &RunId,
        state: RunState,
        active_agent: Option<&str>,
        active_tool: Option<&str>,
    ) {
        self.progress.lock().unwrap().insert(
            run.clone(),
            RunProgress {
                state,
                cancel_requested: false,
                active_agent: active_agent.map(str::to_owned),
                active_tool: active_tool.map(str::to_owned),
                waiting_approval: false,
                acted: false,
                replies: Replies::Settled,
            },
        );
    }

    pub fn set_acted(&self, run: &RunId) {
        if let Some(entry) = self.progress.lock().unwrap().get_mut(run) {
            entry.acted = true;
        }
    }

    pub fn set_replies(&self, run: &RunId, replies: Replies) {
        if let Some(entry) = self.progress.lock().unwrap().get_mut(run) {
            entry.replies = replies;
        }
    }

    pub fn set_waiting_approval(&self, run: &RunId, waiting_approval: bool) {
        if let Some(entry) = self.progress.lock().unwrap().get_mut(run) {
            entry.waiting_approval = waiting_approval;
        }
    }
}

impl RunStore for UxStore {
    fn accept_with(&self, command: Accept, extras: AcceptExtras) -> Reply<'_, RunId> {
        let fut = self.inner.accept_with(command, extras);
        Box::pin(async move {
            let run = fut.await?;
            let state = *self.accepted_as.lock().unwrap();
            self.set_progress(&run, state.unwrap_or(RunState::Leased));
            Ok(run)
        })
    }

    fn status(&self, key: RequestKey) -> Reply<'_, Option<RequestState>> {
        self.inner.status(key)
    }

    fn progress(&self, _: ProfileId, run: RunId) -> Reply<'_, Option<RunProgress>> {
        let found = self.progress.lock().unwrap().get(&run).cloned();
        Box::pin(std::future::ready(Ok(found)))
    }

    fn claim(&self) -> Reply<'_, Option<RunContext>> {
        self.inner.claim()
    }

    fn release_for_shutdown(&self, attempt: Attempt) -> Reply<'_, ()> {
        self.inner.release_for_shutdown(attempt)
    }

    fn renew(&self, attempt: Attempt) -> Reply<'_, Beat> {
        self.inner.renew(attempt)
    }

    fn checkpoint_batch(&self, attempt: Attempt, steps: Vec<Step>) -> Reply<'_, ()> {
        self.inner.checkpoint_batch(attempt, steps)
    }

    fn finish_with(&self, a: Attempt, done: Finish, outcome: RunOutcome) -> Reply<'_, Completion> {
        self.inner.finish_with(a, done, outcome)
    }

    fn fail(&self, attempt: Attempt, failure: Failure) -> Reply<'_, Retry> {
        self.inner.fail(attempt, failure)
    }

    fn history(&self, attempt: Attempt, limit: u32) -> Reply<'_, Vec<Turn>> {
        self.inner.history(attempt, limit)
    }
}

/// Test `RunAdmin` recording cancel calls with injectable failures and concurrency gate.
#[derive(Default)]
pub struct FakeAdmin {
    store: Option<Arc<UxStore>>,
    cancels: Mutex<Vec<(ProfileId, RunId, PrincipalId, String)>>,
    failures: Mutex<VecDeque<Error>>,
    gate: Mutex<Option<Arc<Semaphore>>>,
    done: Mutex<HashMap<RunId, Vec<ToolId>>>,
}

impl FakeAdmin {
    /// The run has already used this tool to change something.
    pub fn did(&self, run: &RunId, tool: &str) {
        let mut done = self.done.lock().unwrap();
        done.entry(run.clone())
            .or_default()
            .push(ToolId(tool.into()));
    }

    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Finds the open requests of `store`, as the real one does.
    pub fn over(store: &Arc<UxStore>) -> Arc<Self> {
        Arc::new(Self {
            store: Some(store.clone()),
            ..Self::default()
        })
    }

    pub fn cancels(&self) -> Vec<(ProfileId, RunId, PrincipalId, String)> {
        self.cancels.lock().unwrap().clone()
    }

    pub fn fail_next(&self, error: Error) {
        self.failures.lock().unwrap().push_back(error);
    }

    pub fn hold_next(&self) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        *self.gate.lock().unwrap() = Some(gate.clone());
        gate
    }
}

impl RunAdmin for FakeAdmin {
    fn open_requests(
        &self,
        _: ProfileId,
        conversation: Conversation,
        principal: PrincipalId,
    ) -> Reply<'_, Vec<OpenRequest>> {
        let cancelled: Vec<RunId> = self.cancels().into_iter().map(|c| c.1).collect();
        let store = self.store.as_ref().expect("built with `over`");
        let kind = match conversation.kind {
            ConversationKind::Direct => "direct",
            _ => "channel",
        };
        let room = format!("{kind}:{}:", conversation.id);
        let here = format!("{room}{}", conversation.thread.unwrap_or_default());
        let open: Vec<(bool, OpenRequest)> = store
            .inner
            .accepted()
            .into_iter()
            .filter(|item| item.conversation.starts_with(&room) && !cancelled.contains(&item.run))
            .filter(|item| {
                let progress = store.progress.lock().unwrap().get(&item.run).cloned();
                progress.is_some_and(|p| !p.state.is_final())
            })
            .map(|item| {
                let request = OpenRequest {
                    run: item.run.clone(),
                    principal: item.key.principal.clone(),
                    text: serde_json::from_str::<Value>(&item.body).unwrap()["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    done: self
                        .done
                        .lock()
                        .unwrap()
                        .get(&item.run)
                        .cloned()
                        .unwrap_or_default(),
                };
                (kind == "direct" || item.conversation == here, request)
            })
            .collect();
        let pick = |here: bool, mine: bool| -> Vec<OpenRequest> {
            let wanted = open.iter().filter(|(at, request)| {
                (*at || !here) && (request.principal == principal || !mine)
            });
            wanted.map(|(_, request)| request.clone()).collect()
        };
        let found = [pick(true, true), pick(false, true), pick(true, false)];
        let found = found.into_iter().find(|open| !open.is_empty());
        Box::pin(std::future::ready(Ok(found.unwrap_or_default())))
    }

    fn cancel(
        &self,
        profile: ProfileId,
        run: RunId,
        actor: PrincipalId,
        reason: String,
    ) -> Reply<'_, ()> {
        let gate = self.gate.lock().unwrap().take();
        let failure = self.failures.lock().unwrap().pop_front();
        Box::pin(async move {
            if let Some(gate) = gate {
                let _ = gate.acquire().await;
            }
            if let Some(error) = failure {
                return Err(error);
            }
            self.cancels
                .lock()
                .unwrap()
                .push((profile, run, actor, reason));
            Ok(())
        })
    }
}

pub struct UnavailableActive;

impl ActiveCheck for UnavailableActive {
    fn verify(&self) -> Reply<'_, ()> {
        Box::pin(std::future::ready(Err(Error::Unavailable)))
    }
}

pub struct UxRig {
    pub slack: FakeSlack,
    pub store: Arc<UxStore>,
    pub admin: Arc<FakeAdmin>,
    pub catalog: Arc<TestCatalog>,
    pub gateway: Arc<SlackGateway>,
    pub stop: CancellationToken,
    _serve: JoinHandle<Result<(), SlackError>>,
}

impl Drop for UxRig {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

pub async fn ux_rig(
    profiles: Vec<Fixture>,
    active: Option<Arc<dyn ActiveCheck>>,
    timing: Option<(Duration, Duration)>,
) -> UxRig {
    rig_of(
        profiles,
        host(""),
        active,
        timing,
        MemoryThreads::new(),
        false,
    )
    .await
}

pub async fn ux_rig_with_host(
    profiles: Vec<Fixture>,
    host_cfg: bot_gateway::host::HostConfig,
    timing: Option<(Duration, Duration)>,
) -> UxRig {
    rig_of(
        profiles,
        host_cfg,
        None,
        timing,
        MemoryThreads::new(),
        false,
    )
    .await
}

/// A fast-polling rig in which follow-ups take over the request before them.
pub async fn joining_rig(profile: Fixture, threads: Arc<MemoryThreads>) -> UxRig {
    let timing = (Duration::from_millis(20), Duration::from_secs(30));
    rig_of(vec![profile], host(""), None, Some(timing), threads, true).await
}

async fn rig_of(
    profiles: Vec<Fixture>,
    host_cfg: bot_gateway::host::HostConfig,
    active: Option<Arc<dyn ActiveCheck>>,
    timing: Option<(Duration, Duration)>,
    threads: Arc<MemoryThreads>,
    joining: bool,
) -> UxRig {
    let slack = FakeSlack::start().await;
    let store = UxStore::new();
    let admin = FakeAdmin::over(&store);
    let catalog = TestCatalog::new(profiles.into_iter().map(Fixture::build));
    let mut ingress = Ingress::new(
        catalog.clone(),
        Arc::new(host_cfg),
        store.clone(),
        MemoryPrivate::new(),
    );
    if let Some(active) = active {
        ingress = ingress.with_active(active);
    }
    if joining {
        ingress = ingress.with_follow_ups(admin.clone());
    }
    let ingress = Arc::new(ingress);
    let base = SlackGateway::new(
        ingress,
        MemoryBroker::new(),
        MemoryLedger::new(),
        default_secrets(),
        SlackApi::new(Some(&slack.base)),
    )
    .with_threads(threads);
    let gateway = match timing {
        Some((poll, limit)) => base.with_ux_timing(store.clone(), admin.clone(), poll, limit),
        None => base.with_ux(store.clone(), admin.clone()),
    };
    let gateway = Arc::new(gateway);
    let stop = CancellationToken::new();
    let serve = tokio::spawn(gateway.clone().serve(stop.clone()));
    assert!(slack.connected().await);
    UxRig {
        slack,
        store,
        admin,
        catalog,
        gateway,
        stop,
        _serve: serve,
    }
}

pub fn stop_requested_frame(
    envelope: &str,
    channel: &str,
    thread_ts: &str,
    user: Option<&str>,
) -> Value {
    let mut event = json!({
        "type": "agent_session_stopped",
        "channel": channel,
        "thread_ts": thread_ts,
    });
    if let Some(u) = user {
        event["user"] = json!(u);
    }
    json!({
        "type": "events_api",
        "envelope_id": envelope,
        "payload": {"team_id": "T1", "event_id": format!("Ev-{envelope}"), "event": event}
    })
}

pub fn thread_mention_frame(
    envelope: &str,
    channel: &str,
    user: &str,
    ts: &str,
    thread_ts: &str,
    text: &str,
) -> Value {
    json!({
        "type": "events_api",
        "envelope_id": envelope,
        "payload": {
            "team_id": "T1",
            "event_id": format!("Ev-{envelope}"),
            "event": {
                "type": "app_mention",
                "user": user,
                "text": text,
                "ts": ts,
                "thread_ts": thread_ts,
                "channel": channel
            }
        }
    })
}

pub fn personal_with_admin() -> Fixture {
    personal()
        .member("slack:home/U2", &["admin"])
        .role("admin", &["run"])
}
