//! Gateway role wiring: prepares CLI, HTTP/OpenAI, Slack, and Telegram listeners before activation, then opens ingress.
// Two-phase startup (`prepare` then `open`) ensures listener/credential/Slack validation failures leave
// the published active revision untouched. A set that already ran starts even when Slack or Telegram does not answer:
// that service joins once it does, and the others are not held back.
use super::access::AccessCatalog;
use super::{runner, watched::Watched};
use crate::{
    host::HostFile,
    settings::Settings,
    validate::{
        entrance_secrets, has_private_triggers, missing_named, weak_http_keys, weak_openai_keys,
    },
};
use bot_broker::{
    private::{PrivateGate, PrivateParts},
    rate::RateConfig,
    seal::JcsSealer,
    sys::SystemClock,
};
use bot_core::{
    access::AccessStore,
    active::ActiveCheck,
    api::ApiRuns,
    cards::CardOutbox,
    intake::{Outbox, PrivateCall, PrivateDecision, PrivateIntake},
    ledger::{CallLedger, PrivateLedger},
    port::{Broker, EffectJournal, Error, Gateway, Reply, RunAdmin, RunStore},
    profile::{Adapter, ProfileBundles, ProfileCatalog},
    slack::BotThreads,
    trace::Tracer,
};
use bot_gateway::{
    cli::{CliGateway, socket},
    delivery::Deliverer,
    http::HttpGateway,
    ingress::Ingress,
    slack::{SlackGateway, api::SlackApi, cards::CardDeliverer},
    telegram::{TelegramGateway, api::TelegramApi, cards::TelegramCardDeliverer},
};
use bot_profile::{Registry, SchemaValidator};
use bot_store::Store;
use std::{fmt::Display, sync::Arc, time::Duration};
use tokio::{net::TcpListener, net::UnixListener, task::JoinSet};
use tokio_util::sync::CancellationToken;

pub struct Deps {
    pub settings: Settings,
    pub host: Arc<HostFile>,
    pub registry: Arc<Registry>,
    pub catalog: Arc<AccessCatalog>,
    pub store: Arc<Store>,
    /// Redaction-watched secret store (`Observe.secrets`); raw stores must never be passed to roles.
    pub secrets: Arc<Watched>,
    pub uid: u32,
    pub stop: CancellationToken,
    pub decisions: Arc<dyn Broker>,
    pub tracer: Arc<dyn Tracer>,
    #[cfg(any(test, feature = "testing"))]
    pub slack_base: Option<String>,
    #[cfg(any(test, feature = "testing"))]
    pub telegram_base: Option<String>,
    pub active: Arc<dyn ActiveCheck>,
    /// This exact set is already the published one.
    pub joining: bool,
}

struct UnwiredPrivate;

impl PrivateIntake for UnwiredPrivate {
    fn receive(&self, _: PrivateCall) -> Reply<'_, PrivateDecision> {
        Box::pin(std::future::ready(Err(Error::Unavailable)))
    }
}

/// Wires `PrivateGate` when any profile declares private DM triggers, holding tool install locks for ingress lifetime.
async fn private_intake(deps: &Deps) -> Result<Arc<dyn PrivateIntake>, String> {
    if !deps
        .registry
        .active()
        .values()
        .any(|snapshot| has_private_triggers(snapshot))
    {
        return Ok(Arc::new(UnwiredPrivate));
    }
    let egress = crate::auth::cli::host_egress_map(&deps.host)?;
    let watched = deps.secrets.clone();
    let auth: Arc<dyn bot_core::auth::AuthResolver> = Arc::new(crate::auth::HostAuthResolver::new(
        deps.secrets.clone(),
        Some(deps.store.clone() as Arc<dyn bot_core::auth::CredentialStore>),
        deps.active.clone(),
        crate::auth::http::AuthHttp::new()?,
        egress,
        std::collections::BTreeMap::new(),
        Arc::new(move |secret| watched.register(secret)),
    ));
    let live_runner = runner::build(
        &deps.host,
        &deps.settings,
        &deps.secrets,
        auth,
        deps.store.clone() as Arc<dyn EffectJournal>,
        deps.uid,
        deps.active.clone(),
    )
    .await?;
    let gate = PrivateGate::new(
        PrivateParts {
            catalog: deps.catalog.clone() as Arc<dyn ProfileCatalog>,
            ledger: deps.store.clone() as Arc<dyn PrivateLedger>,
            secrets: deps.secrets.clone(),
            sealer: Arc::new(JcsSealer::new(Arc::new(SchemaValidator::new()))),
            runner: live_runner.tool_runner(),
            tracer: deps.tracer.clone(),
            clock: Arc::new(SystemClock),
        },
        RateConfig::default(),
    );
    Ok(Arc::new(Held {
        gate,
        _runner: live_runner,
    }))
}

/// Keeps tool install shared locks alive as long as `Ingress` handles in-flight private DM calls.
struct Held {
    gate: PrivateGate,
    _runner: runner::LiveRunner,
}

impl PrivateIntake for Held {
    fn receive(&self, call: PrivateCall) -> Reply<'_, PrivateDecision> {
        self.gate.receive(call)
    }
}

fn accept_plan<T, E: Display>(plan: Result<T, E>, joining: bool) -> Result<(), String> {
    match plan {
        Err(error) if !joining => Err(error.to_string()),
        _ => Ok(()),
    }
}

const RETRY_FIRST: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// Growing pauses between attempts to reach a chat service.
struct Retry(Duration);

impl Retry {
    /// Says why the service is out and waits; false when `stop` came first.
    async fn pause(&mut self, service: &str, error: String, stop: &CancellationToken) -> bool {
        let wait = self.0;
        tracing::error!(
            service,
            error,
            retry_secs = wait.as_secs(),
            "chat service is not ready — the others keep running"
        );
        self.0 = (wait * 2).min(RETRY_MAX);
        tokio::select! {
            () = stop.cancelled() => false,
            () = tokio::time::sleep(wait) => true,
        }
    }
}

struct DeliveryNudge(Vec<Arc<Deliverer>>);

impl Gateway for DeliveryNudge {
    fn deliver(&self, run: bot_core::id::RunId, profile: bot_core::id::ProfileId) -> Reply<'_, ()> {
        Box::pin(async move {
            for deliverer in &self.0 {
                let _ = deliverer.deliver(run.clone(), profile.clone()).await;
            }
            Ok(())
        })
    }
}

pub struct Prepared {
    ingress: Arc<Ingress>,
    store: Arc<Store>,
    secrets: Arc<Watched>,
    stop: CancellationToken,
    slack: Option<(Arc<SlackGateway>, Arc<Deliverer>)>,
    telegram: Option<(Arc<TelegramGateway>, Arc<Deliverer>)>,
    cli: Option<UnixListener>,
    http: Option<TcpListener>,
}

pub async fn prepare(deps: &Deps) -> Result<Prepared, String> {
    let private = private_intake(deps).await?;
    let ingress = Arc::new(
        Ingress::new(
            deps.catalog.clone() as Arc<dyn ProfileCatalog>,
            Arc::new(deps.host.gateway.clone()),
            deps.store.clone() as Arc<dyn RunStore>,
            private,
        )
        .with_tracer(deps.tracer.clone())
        .with_active(deps.active.clone())
        .with_follow_ups(deps.store.clone() as Arc<dyn RunAdmin>)
        .with_access(deps.store.clone() as Arc<dyn AccessStore>),
    );
    let routes = ingress.routes().map_err(|e| e.to_string())?;
    let (mut cli, mut http, mut slack, mut telegram) = (false, false, false, false);
    let mut problems = Vec::new();
    let mut snapshots = Vec::new();
    for snapshot in routes.profiles() {
        for binding in snapshot.bindings.values() {
            match binding.source {
                Adapter::Cli { .. } => cli = true,
                Adapter::Http { .. } | Adapter::OpenAi { .. } => http = true,
                Adapter::SlackChannel { .. } | Adapter::SlackDm { .. } => slack = true,
                Adapter::TelegramDm { .. } | Adapter::TelegramGroups { .. } => telegram = true,
            }
        }
        snapshots.push(snapshot.clone());
    }
    drop(routes);
    problems.extend(weak_openai_keys(&*deps.secrets, &snapshots, &deps.host.gateway).await);
    for snapshot in snapshots {
        let names = entrance_secrets(&snapshot, &deps.host.gateway);
        problems.extend(
            missing_named(&*deps.secrets, &snapshot.id, names, &deps.settings.secrets).await,
        );
        problems.extend(weak_http_keys(&*deps.secrets, &snapshot, &deps.host.gateway).await);
    }
    if !problems.is_empty() {
        return Err(problems.join("\n"));
    }
    let slack_gateway = if slack {
        #[cfg(any(test, feature = "testing"))]
        let slack_base = deps.slack_base.as_deref();
        #[cfg(not(any(test, feature = "testing")))]
        let slack_base: Option<&str> = None;
        let gateway = Arc::new(
            SlackGateway::new(
                ingress.clone(),
                deps.decisions.clone(),
                deps.store.clone() as Arc<dyn CallLedger>,
                deps.secrets.clone(),
                SlackApi::new(slack_base),
            )
            .with_threads(deps.store.clone() as Arc<dyn BotThreads>)
            .with_ux(
                deps.store.clone() as Arc<dyn RunStore>,
                deps.store.clone() as Arc<dyn RunAdmin>,
            ),
        );
        accept_plan(gateway.plan().await, deps.joining)?;
        Some(gateway)
    } else {
        None
    };
    let telegram_gateway = if telegram {
        #[cfg(any(test, feature = "testing"))]
        let telegram_base = deps.telegram_base.as_deref();
        #[cfg(not(any(test, feature = "testing")))]
        let telegram_base: Option<&str> = None;
        let gateway = Arc::new(
            TelegramGateway::new(
                ingress.clone(),
                deps.decisions.clone(),
                deps.store.clone() as Arc<dyn CallLedger>,
                deps.secrets.clone(),
                TelegramApi::new(telegram_base),
            )
            .with_ux(
                deps.store.clone() as Arc<dyn RunStore>,
                deps.store.clone() as Arc<dyn RunAdmin>,
            ),
        );
        accept_plan(gateway.plan().await, deps.joining)?;
        Some(gateway)
    } else {
        None
    };
    let cli_listener = if cli {
        let path = socket::socket_path(
            deps.settings
                .socket
                .as_deref()
                .or(deps.host.gateway.cli.socket.as_deref()),
            &|name| std::env::var(name).ok(),
            deps.uid,
        )?;
        let listener = socket::bind(&path, deps.uid)
            .map_err(|e| format!("failed to bind CLI socket ({}): {e}", path.display()))?;
        eprintln!("gateway: CLI socket {}", path.display());
        Some(listener)
    } else {
        None
    };
    let http_listener = if http {
        let addr = deps.host.gateway.listen();
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|e| format!("failed to bind HTTP gateway ({addr}): {e}"))?;
        eprintln!("gateway: HTTP {addr}");
        Some(listener)
    } else {
        None
    };
    if !(cli || http || slack || telegram) {
        eprintln!("gateway: no ingress bound (profiles define no bindings)");
    }
    let slack = slack_gateway.map(|gw| {
        let deliverer = Arc::new(Deliverer::new(
            deps.store.clone() as Arc<dyn Outbox>,
            ingress.clone(),
            Arc::new(gw.sender()),
        ));
        (gw, deliverer)
    });
    let telegram = telegram_gateway.map(|gw| {
        let deliverer = Arc::new(Deliverer::new(
            deps.store.clone() as Arc<dyn Outbox>,
            ingress.clone(),
            Arc::new(gw.sender()),
        ));
        (gw, deliverer)
    });
    Ok(Prepared {
        ingress,
        store: deps.store.clone(),
        secrets: deps.secrets.clone(),
        stop: deps.stop.clone(),
        slack,
        telegram,
        cli: cli_listener,
        http: http_listener,
    })
}

impl Prepared {
    /// Returns an in-process wakeup hint for all configured push-reply deliverers (Slack/Telegram).
    pub fn nudge(&self) -> Option<Arc<dyn Gateway>> {
        let mut deliverers = Vec::new();
        if let Some((_, deliverer)) = &self.slack {
            deliverers.push(Arc::clone(deliverer));
        }
        if let Some((_, deliverer)) = &self.telegram {
            deliverers.push(Arc::clone(deliverer));
        }
        (!deliverers.is_empty()).then(|| Arc::new(DeliveryNudge(deliverers)) as Arc<dyn Gateway>)
    }

    /// Starts serving ingress; call only after active revision and seeds are committed.
    pub fn open(self, tasks: &mut JoinSet<Result<(), String>>) {
        let Self {
            ingress,
            store,
            secrets,
            stop,
            slack,
            telegram,
            cli,
            http,
        } = self;
        if let Some(listener) = cli {
            let gateway = Arc::new(CliGateway::new(
                ingress.clone(),
                store.clone() as Arc<dyn RunStore>,
            ));
            let stop = stop.clone();
            tasks.spawn(async move {
                gateway.serve(listener, stop).await;
                Ok(())
            });
        }
        if let Some(listener) = http {
            let gateway = Arc::new(
                HttpGateway::new(ingress.clone(), store.clone() as Arc<dyn RunStore>, secrets)
                    .with_openai(
                        store.clone() as Arc<dyn ApiRuns>,
                        store.clone() as Arc<dyn ProfileBundles>,
                    ),
            );
            let stop = stop.clone();
            tasks.spawn(async move {
                gateway
                    .serve(listener, stop)
                    .await
                    .map_err(|e| format!("HTTP gateway stopped: {e}"))
            });
        }
        if let Some((gateway, deliverer)) = slack {
            let cards = CardDeliverer::new(
                store.clone() as Arc<dyn CardOutbox>,
                ingress.clone(),
                gateway.sender(),
            );
            tasks.spawn({
                let stop = stop.clone();
                async move {
                    let mut retry = Retry(RETRY_FIRST);
                    while let Err(error) = gateway.plan().await {
                        if !retry.pause("slack", error.to_string(), &stop).await {
                            return Ok(());
                        }
                    }
                    gateway.serve(stop).await.map_err(|e| e.to_string())
                }
            });
            tasks.spawn({
                let stop = stop.clone();
                async move {
                    cards.run(stop).await;
                    Ok(())
                }
            });
            tasks.spawn({
                let stop = stop.clone();
                async move {
                    deliverer.run(stop).await;
                    Ok(())
                }
            });
        }
        if let Some((gateway, deliverer)) = telegram {
            let cards =
                TelegramCardDeliverer::new(store as Arc<dyn CardOutbox>, ingress, gateway.sender());
            tasks.spawn({
                let stop = stop.clone();
                async move {
                    let mut retry = Retry(RETRY_FIRST);
                    while let Err(error) = gateway.plan().await {
                        if !retry.pause("telegram", error.to_string(), &stop).await {
                            return Ok(());
                        }
                    }
                    gateway.serve(stop).await.map_err(|e| e.to_string())
                }
            });
            tasks.spawn({
                let stop = stop.clone();
                async move {
                    cards.run(stop).await;
                    Ok(())
                }
            });
            tasks.spawn(async move {
                deliverer.run(stop).await;
                Ok(())
            });
        }
    }
}
