//! Slack reaction ingress: trigger match, membership, channel and human-actor checks before admission.
use super::{
    SlackGateway,
    channel::{ChannelVerdict, EXTERNAL_SHARED, NOT_CHANNEL},
    frame::Reaction,
    human::{Actor, NOT_HUMAN},
    socket::Installation,
};
use crate::{
    identity,
    inbound::{Event, Inbound, valid_request_id},
    trigger,
};
use bot_core::{
    id::RequestId,
    slack::{SlackEvent, SlackSource, SourceKind},
    state::{Conversation, ConversationKind},
};
use serde_json::json;

/// `female-astronaut::skin-tone-3` is the same emoji as `female-astronaut`.
fn base_emoji(name: &str) -> &str {
    name.split_once("::skin-tone-")
        .map_or(name, |(base, _)| base)
}

impl SlackGateway {
    /// Admits channel reactions only after verifying trigger match, membership, and live human actor status.
    pub(super) async fn on_reaction(&self, install: &Installation, reaction: Reaction) -> bool {
        if reaction.team != install.team || reaction.user == install.bot_user {
            return true;
        }
        let Ok(routes) = self.ingress.routes() else {
            return false;
        };
        let Some(matched) = self.channel_route(install, &routes, &reaction.team, &reaction.channel)
        else {
            return true;
        };
        if !matched.events.contains(&SlackEvent::Reaction) {
            return true;
        }
        let route = routes.find(&matched.real);
        let wanted = route.as_ref().is_some_and(|route| {
            route
                .triggers
                .iter()
                .any(|bound| trigger::applies(&bound.trigger, matched.binding, &Event::Reaction))
        });
        let Some(principal) = identity::slack(&install.alias, &reaction.user) else {
            return true;
        };
        if !wanted || !valid_request_id(&reaction.event_id) {
            return true;
        }
        // Skip Slack `users.info` lookup for non-members.
        if !route.is_some_and(|route| route.snapshot.members.contains_key(&principal)) {
            return true;
        }
        // Both lookups share the ack budget, so they run together.
        let channel = async {
            if matched.catch_all {
                self.check_channel(install, &reaction.channel).await
            } else {
                Some(ChannelVerdict::Allowed)
            }
        };
        let (channel, actor) = tokio::join!(channel, self.reaction_actor(install, &reaction.user));
        let Some(channel) = channel else {
            return false;
        };
        if let ChannelVerdict::Refused(reason) = channel {
            if reason == EXTERNAL_SHARED || reason == NOT_CHANNEL {
                tracing::debug!(workspace = %install.alias, reason, "ignoring reaction in disallowed Slack channel");
            } else {
                tracing::warn!(workspace = %install.alias, reason, "could not verify Slack channel — check bot scopes `channels:read`/`groups:read` and Slack connectivity");
            }
            return true;
        }
        if let Actor::Refused(reason) = actor {
            if reason == NOT_HUMAN {
                tracing::debug!(workspace = %install.alias, reason, "ignoring reaction from non-human account");
            } else {
                tracing::warn!(workspace = %install.alias, reason, "could not verify reacting user — check bot scope `users:read` and Slack connectivity");
            }
            return true;
        }
        // Only reply in-thread when `item_ts` is a verified bot thread root; otherwise post top-level.
        let thread = match self
            .thread_known(
                install,
                matched.binding,
                &reaction.channel,
                &reaction.item_ts,
            )
            .await
        {
            Some(true) => Some(reaction.item_ts.clone()),
            Some(false) => None,
            None => return false,
        };
        let inbound = Inbound {
            real: matched.real,
            principal,
            request: RequestId(reaction.event_id.clone()),
            conversation: Conversation {
                kind: ConversationKind::Channel,
                id: reaction.channel.clone(),
                thread,
            },
            attachments: Vec::new(),
            body: json!({
                "reaction": reaction.reaction,
                "emoji": base_emoji(&reaction.reaction),
                "channel": reaction.channel,
                "item_ts": reaction.item_ts,
                "item_user": reaction.item_user,
            }),
            event: Event::Reaction,
        };
        let source = SlackSource {
            kind: SourceKind::Reaction,
            team: reaction.team,
            channel: reaction.channel,
            ts: reaction.item_ts,
            thread_ts: None,
            event_id: reaction.event_id,
            reaction: Some(reaction.reaction),
        };
        self.ingress
            .admit_sourced(&routes, inbound, Some(source))
            .await
            .settled()
    }
}
