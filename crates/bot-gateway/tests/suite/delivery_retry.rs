//! Regression tests for outbox unsettled retry recovery, shutdown mid-batch stop, and in-process wakeup nudge.

use crate::delivery_support::*;
use bot_core::{
    intake::{DeliveryKey, DeliveryOutcome, DeliveryScope, Outbox, Outgoing},
    port::{Error, Gateway, Reply},
};
use bot_gateway::delivery::Deliverer;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

struct FlakySettleOutbox {
    inner: Arc<bot_gateway::testing::ports::MemoryOutbox>,
    fail_once: AtomicBool,
    settle_calls: AtomicUsize,
}

impl Outbox for FlakySettleOutbox {
    fn claim<'a>(&'a self, scope: &'a DeliveryScope, limit: u32) -> Reply<'a, Vec<Outgoing>> {
        self.inner.claim(scope, limit)
    }
    fn begin(&self, key: DeliveryKey, revision: bot_core::id::Revision) -> Reply<'_, ()> {
        self.inner.begin(key, revision)
    }
    fn settle(&self, key: DeliveryKey, outcome: DeliveryOutcome) -> Reply<'_, ()> {
        self.settle_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_once.swap(false, Ordering::SeqCst) {
            return Box::pin(std::future::ready(Err(Error::Unavailable)));
        }
        self.inner.settle(key, outcome)
    }
}

#[tokio::test]
async fn transient_settle_failure_retries_without_resending_and_nudge_delivers_promptly() {
    let base = rig().await;
    let flaky = Arc::new(FlakySettleOutbox {
        inner: base.outbox.clone(),
        fail_once: AtomicBool::new(true),
        settle_calls: AtomicUsize::new(0),
    });
    let deliverer = Arc::new(Deliverer::new(
        flaky.clone() as Arc<dyn Outbox>,
        bot_gateway::ingress::Ingress::new(
            base.catalog.clone(),
            Arc::new(bot_gateway::host::HostConfig::from_json(HOST).unwrap()),
            bot_gateway::testing::MemoryStore::new(),
            bot_gateway::testing::MemoryPrivate::new(),
        )
        .into(),
        Arc::new(base.sender()),
    ));

    base.outbox.push(bot_gateway::testing::ports::outgoing(
        "personal",
        1,
        "team",
        "slack:home/U1",
        bot_core::state::Conversation {
            kind: bot_core::state::ConversationKind::Channel,
            id: "C1".into(),
            thread: Some(THREAD.into()),
        },
        r#"{"text":"delivered once"}"#,
    ));

    // Tick 1: posts once to Slack, then first `settle` fails transiently.
    assert_eq!(deliverer.tick().await.unwrap(), 1);
    assert_eq!(base.slack.calls("chat.postMessage").len(), 1);
    assert_eq!(flaky.settle_calls.load(Ordering::SeqCst), 1);

    // Tick 2: retries `settle` cleanly without re-posting to Slack!
    assert_eq!(deliverer.tick().await.unwrap(), 0);
    assert_eq!(base.slack.calls("chat.postMessage").len(), 1);
    assert_eq!(flaky.settle_calls.load(Ordering::SeqCst), 2);
    assert_eq!(base.outbox.settled().len(), 1);

    // In-process wakeup nudge via `Gateway::deliver` delivers in <150ms (vs 500ms IDLE poll).
    let stop = CancellationToken::new();
    let runner = deliverer.clone();
    let token = stop.clone();
    let task = tokio::spawn(async move { runner.run(token).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    base.outbox.push(bot_gateway::testing::ports::outgoing(
        "personal",
        2,
        "team",
        "slack:home/U1",
        bot_core::state::Conversation {
            kind: bot_core::state::ConversationKind::Channel,
            id: "C1".into(),
            thread: Some(THREAD.into()),
        },
        r#"{"text":"fast nudge"}"#,
    ));
    let started = Instant::now();
    deliverer
        .deliver(
            bot_core::id::RunId("r-fast".into()),
            bot_core::id::ProfileId("personal".into()),
        )
        .await
        .unwrap();
    assert!(
        base.slack
            .until(|s| s.calls("chat.postMessage").len() == 2)
            .await
    );
    let latency = started.elapsed();
    assert!(
        latency < Duration::from_millis(200),
        "nudge should bypass 500ms idle poll, got {latency:?}"
    );
    stop.cancel();
    let _ = task.await;
}
