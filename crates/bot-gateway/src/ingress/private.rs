//! Private DM triggers: one direct tool call through `PrivateIntake`, never the durable queue.
use super::{Ingress, Rejection};
use crate::{
    inbound::Inbound,
    routes::{BoundTrigger, Route},
    trigger,
};
use bot_core::{
    command::JsonPayload,
    intake::{PrivateCall, PrivateDecision, RequestKey},
    port::Error,
    profile::TriggerTarget,
    slack::SlackSource,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

impl Ingress {
    pub(super) async fn private(
        &self,
        route: &Route<'_>,
        bound: &BoundTrigger,
        key: RequestKey,
        inbound: &Inbound,
        envelope: &Value,
        source: Option<&SlackSource>,
    ) -> Result<PrivateDecision, Rejection> {
        let TriggerTarget::Tool { tool, .. } = &bound.trigger.target else {
            return Err(Rejection::Invalid);
        };
        let Some(args) = trigger::tool_args(&bound.trigger, envelope) else {
            return Err(Rejection::Invalid);
        };
        let source_id = source.map(|s| (s.event_key(), &s.event_id));
        let bytes = serde_json::to_vec(&(envelope, source_id)).map_err(|_| Rejection::Invalid)?;
        let call = PrivateCall {
            key,
            revision: route.snapshot.revision.clone(),
            conversation: inbound.conversation.clone(),
            agent: bound.agent.clone(),
            trigger: bound.trigger.id.clone(),
            tool: tool.clone(),
            args: JsonPayload(args),
            envelope_sha256: Sha256::digest(bytes).into(),
        };
        self.private.receive(call).await.map_err(private_rejection)
    }
}

/// Only permanent private-intake failures settle; all others remain unacknowledged because payloads are not stored.
fn private_rejection(error: Error) -> Rejection {
    match error {
        Error::Invalid => Rejection::Invalid,
        Error::Denied => Rejection::Forbidden,
        Error::Conflict
        | Error::Stale
        | Error::Missing
        | Error::Unavailable
        | Error::RateLimited => Rejection::Unavailable,
    }
}
