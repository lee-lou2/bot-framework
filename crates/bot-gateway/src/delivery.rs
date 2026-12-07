//! Outbox push-reply delivery loop enforcing single-attempt begin/settle semantics.
use crate::{inbound::kind_name, ingress::Ingress, observe, reply::ReplyBody};
use bot_core::{
    intake::{DeliveryKey, DeliveryOutcome, DeliveryScope, NotSentReason, Outbox, Outgoing},
    port::{Error, Gateway, Reply},
    profile::Snapshot,
    trace::now_nano,
};
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const BATCH: u32 = 8;
const IDLE: Duration = Duration::from_millis(500);
const BACKOFF: Duration = Duration::from_secs(2);
/// Sends exceeding this timeout settle as `Held` (ambiguous outcome, no auto-retry).
const SEND_TIMEOUT: Duration = Duration::from_secs(150);
const MAX_UNSETTLED: usize = 256;

struct Unsettled {
    key: DeliveryKey,
    outcome: DeliveryOutcome,
}

/// Result of a single push attempt: `Held` is post-write ambiguity, `NotSent` is confirmed pre-execution failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Delivery {
    Sent {
        receipt: String,
    },
    NotSent {
        reason: NotSentReason,
        retry_after: Option<Duration>,
    },
    Rejected,
    Held,
}

pub trait Sender: Send + Sync {
    fn scope(&self) -> DeliveryScope;
    /// Checks whether the current revision still permits sending to this binding and destination.
    fn allows(&self, snapshot: &Snapshot, item: &Outgoing) -> bool;
    fn send<'a>(
        &'a self,
        snapshot: &'a Snapshot,
        item: &'a Outgoing,
        body: &'a ReplyBody,
    ) -> Pin<Box<dyn Future<Output = Delivery> + Send + 'a>>;
}

pub struct Deliverer {
    outbox: Arc<dyn Outbox>,
    ingress: Arc<Ingress>,
    sender: Arc<dyn Sender>,
    wake: Notify,
    unsettled: Mutex<Vec<Unsettled>>,
}

impl Deliverer {
    pub fn new(outbox: Arc<dyn Outbox>, ingress: Arc<Ingress>, sender: Arc<dyn Sender>) -> Self {
        Self {
            outbox,
            ingress,
            sender,
            wake: Notify::new(),
            unsettled: Mutex::new(Vec::new()),
        }
    }

    pub async fn tick(&self) -> Result<usize, Error> {
        self.tick_until(None).await
    }

    async fn tick_until(&self, stop: Option<&CancellationToken>) -> Result<usize, Error> {
        self.resettle().await;
        if stop.is_some_and(CancellationToken::is_cancelled) {
            return Ok(0);
        }
        let items = self.outbox.claim(&self.sender.scope(), BATCH).await?;
        let count = items.len();
        for item in items {
            if stop.is_some_and(CancellationToken::is_cancelled) {
                break;
            }
            self.deliver_one(item).await;
        }
        Ok(count)
    }

    pub async fn run(&self, stop: CancellationToken) {
        loop {
            if stop.is_cancelled() {
                self.resettle().await;
                return;
            }
            let pause = match self.tick_until(Some(&stop)).await {
                Ok(n) if n >= BATCH as usize => Duration::ZERO,
                Ok(_)
                    if !self
                        .unsettled
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_empty() =>
                {
                    BACKOFF
                }
                Ok(_) => IDLE,
                Err(error) => {
                    tracing::warn!(?error, "failed to claim reply deliveries");
                    BACKOFF
                }
            };
            tokio::select! {
                _ = stop.cancelled() => {
                    self.resettle().await;
                    return;
                }
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(pause) => {}
            }
        }
    }

    async fn settle(&self, key: DeliveryKey, outcome: DeliveryOutcome) {
        {
            let mut q = self.unsettled.lock().unwrap_or_else(|e| e.into_inner());
            if q.len() >= MAX_UNSETTLED {
                q.remove(0);
            }
            q.push(Unsettled { key, outcome });
        }
        self.resettle().await;
    }

    async fn resettle(&self) {
        let waiting =
            std::mem::take(&mut *self.unsettled.lock().unwrap_or_else(|e| e.into_inner()));
        for item in waiting {
            match self
                .outbox
                .settle(item.key.clone(), item.outcome.clone())
                .await
            {
                Ok(()) => {}
                Err(Error::Unavailable) => {
                    let mut q = self.unsettled.lock().unwrap_or_else(|e| e.into_inner());
                    if q.len() < MAX_UNSETTLED {
                        q.push(item);
                    }
                }
                Err(error) => {
                    // Do not retransmit on settle rejection; the store owns terminal/held resolution.
                    tracing::error!(?error, "reply delivery settlement rejected");
                }
            }
        }
    }

    async fn deliver_one(&self, item: Outgoing) {
        let started = now_nano();
        let key = item.key.clone();
        let binding = item.binding.0.clone();
        let conversation = kind_name(&item.destination.kind);
        // Delivery generations are not worker attempts; correlate via (profile, run) without a synthetic Attempt.
        let trace = |outcome: &'static str, error: Option<&'static str>| {
            observe::record_delivery(
                &**self.ingress.tracer(),
                &observe::Delivered {
                    profile: &key.profile,
                    run: &key.run,
                    binding: &binding,
                    conversation,
                    outcome,
                    error,
                    started,
                },
            );
        };
        let snapshot = match self.ingress.routes() {
            Ok(routes) => routes.snapshot(&key.profile).cloned(),
            Err(_) => None,
        };
        let Some(snapshot) = snapshot else {
            // Skip inactive profiles and let the lease expire for another owner.
            tracing::warn!(profile = %key.profile.0, run = %key.run.0, "skipping delivery for inactive profile");
            return trace("skipped", None);
        };
        let body = ReplyBody::parse(&item.body);
        let allowed = snapshot.members.contains_key(&item.principal)
            && snapshot.bindings.contains_key(&item.binding)
            && self.sender.allows(&snapshot, &item);
        let revision = snapshot.revision.clone();
        let body = match body {
            Ok(body) if allowed => body,
            invalid => {
                if let Err(reason) = invalid {
                    tracing::warn!(profile = %key.profile.0, run = %key.run.0, reason, "invalid reply body");
                }
                // Record begin + Rejected so invalid/disallowed items are not re-claimed.
                if self.outbox.begin(key.clone(), revision).await.is_ok() {
                    self.settle(key.clone(), DeliveryOutcome::Rejected).await;
                }
                return trace("rejected", Some("rejected"));
            }
        };
        // Only the caller whose `begin` succeeds may transmit.
        if self.outbox.begin(key.clone(), revision).await.is_err() {
            return trace("skipped", None);
        }
        let delivery =
            tokio::time::timeout(SEND_TIMEOUT, self.sender.send(&snapshot, &item, &body))
                .await
                .unwrap_or(Delivery::Held);
        let (outcome, label, error) = match delivery {
            Delivery::Sent { receipt } => {
                (DeliveryOutcome::Confirmed { receipt }, "confirmed", None)
            }
            Delivery::NotSent {
                reason,
                retry_after,
            } => (
                DeliveryOutcome::NotSent {
                    reason,
                    retry_after,
                },
                "not_sent",
                Some("not_sent"),
            ),
            Delivery::Rejected => (DeliveryOutcome::Rejected, "rejected", Some("rejected")),
            Delivery::Held => (DeliveryOutcome::Held, "held", Some("held")),
        };
        self.settle(key.clone(), outcome).await;
        trace(label, error);
    }
}

/// In-process wakeup hint from the runtime; polling remains the cross-process baseline.
impl Gateway for Deliverer {
    fn deliver(
        &self,
        _run: bot_core::id::RunId,
        _profile: bot_core::id::ProfileId,
    ) -> Reply<'_, ()> {
        self.wake.notify_one();
        Box::pin(std::future::ready(Ok(())))
    }
}
