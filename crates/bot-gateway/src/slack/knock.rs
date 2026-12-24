//! Strangers who call the bot of a profile with features: their display name and the note kept of them.
use super::{SlackGateway, events::SlackAdmission, socket::Installation};
use crate::routes::Routes;
use bot_core::{id::PrincipalId, profile::Snapshot};
use serde_json::json;
use std::time::Duration;

/// Time a stranger's name may take, well within the time Slack gives for an ack.
const LOOKUP: Duration = Duration::from_millis(1500);

impl SlackGateway {
    /// Looked up only where someone can later let them in by it.
    async fn knocker_name(
        &self,
        install: &Installation,
        snapshot: &Snapshot,
        user: &str,
    ) -> Option<String> {
        if snapshot.features.is_empty() {
            return None;
        }
        let looking = async {
            let token = self
                .creds
                .bot_token(&install.profile, &install.alias)
                .await?;
            let ids = [user.to_owned()];
            self.names(install, &token, &ids).await.remove(user)
        };
        tokio::time::timeout(LOOKUP, looking).await.ok().flatten()
    }

    /// A channel mention from someone who is not a member, dropped before admission.
    pub(super) async fn note_stranger(
        &self,
        install: &Installation,
        snapshot: &Snapshot,
        principal: &PrincipalId,
        user: &str,
    ) {
        let name = self.knocker_name(install, snapshot, user).await;
        self.ingress
            .knock(snapshot, principal, name.as_deref())
            .await;
    }

    /// Puts a stranger's name in the body, where admission reads it when it notes the knock.
    pub(super) async fn name_stranger(
        &self,
        install: &Installation,
        routes: &Routes,
        msg: &mut SlackAdmission,
    ) {
        let Some(route) = routes
            .find(&msg.real)
            .filter(|route| route.snapshot.id == install.profile)
        else {
            return;
        };
        if route.snapshot.members.contains_key(&msg.principal) {
            return;
        }
        if let Some(name) = self.knocker_name(install, route.snapshot, &msg.user).await {
            msg.body["sender_name"] = json!(name);
        }
    }
}
