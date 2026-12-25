//! An idle worker in the same process starts on new work at once instead of at its next poll.

use crate::support::*;
use bot_core::{
    id::{ApprovalId, PrincipalId},
    port::Broker,
    state::RunState,
};
use bot_runtime::{SingleModel, WorkerConfig, model::DemoModel};
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;

#[tokio::test]
async fn an_idle_worker_takes_an_accepted_request_without_waiting_for_its_poll() {
    let Some(w) = world().await else {
        return;
    };
    // Far beyond the time limit of `until`, so only the hint can start the run.
    let cfg = WorkerConfig {
        poll: Duration::from_secs(600),
        ..config()
    };
    let worker = w.worker(&w.pg.store, Arc::new(SingleModel(Arc::new(DemoModel))), cfg);
    let (stop, stopped) = watch::channel(false);
    let serving = tokio::spawn(async move { worker.run(stopped).await });
    for request in ["first", "second"] {
        // Long enough for the worker to find the queue empty and go idle.
        tokio::time::sleep(Duration::from_millis(200)).await;
        w.accept(request, "hello").await;
        until("the run to finish", async || {
            w.status(request).await.state == RunState::Succeeded
        })
        .await;
    }
    // The same after a person decides on an approval the run waits for.
    let run = w.accept("third", "Delete the walk event").await;
    until("the approval card", async || {
        w.pg.state_of(&run).await == "waiting"
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let nonce: String = w.pg.scalar("select nonce from bot_approvals").await;
    w.broker
        .decide(ApprovalId(nonce), PrincipalId(OWNER.into()), true)
        .await
        .unwrap();
    until("the approved run to finish", async || {
        w.status("third").await.state == RunState::Succeeded
    })
    .await;
    stop.send(true).unwrap();
    serving.await.unwrap();
}
