//! Noting who addressed the bot without being a member, so a super admin can see who asked and let them in.
use super::Ingress;
use crate::inbound::{Event, Inbound};
use bot_core::{
    access::AccessStore,
    id::PrincipalId,
    identity::{IdentityKind, display_name, identity_kind},
    profile::Snapshot,
};
use serde_json::Value;
use std::sync::Arc;

impl Ingress {
    pub fn with_access(mut self, access: Arc<dyn AccessStore>) -> Self {
        self.access = Some(access);
        self
    }

    /// Only a message is addressed to the bot; plain thread talk and reactions are not knocks.
    pub(super) async fn knocked(&self, snapshot: &Snapshot, inbound: &Inbound) {
        if inbound.event == Event::Message {
            let name = inbound.body.get("sender_name").and_then(Value::as_str);
            self.knock(snapshot, &inbound.principal, name).await;
        }
    }

    /// Best effort: only chat people and only for profiles with features. The entrance rate limit applies first.
    pub(crate) async fn knock(
        &self,
        snapshot: &Snapshot,
        principal: &PrincipalId,
        name: Option<&str>,
    ) {
        let Some(access) = &self.access else {
            return;
        };
        let chat = matches!(
            identity_kind(&principal.0),
            Some(IdentityKind::Slack | IdentityKind::Telegram)
        );
        if !chat || snapshot.features.is_empty() {
            return;
        }
        let name = name.and_then(display_name);
        if let Err(error) = access
            .record_knock(snapshot.id.clone(), principal.clone(), name)
            .await
        {
            tracing::debug!(?error, "could not note a knock");
        }
    }
}
