//! Slack channel event routing for mentions, verified thread replies, and human reactions.
use super::{
    SlackGateway,
    channel::{self, ChannelVerdict, EXTERNAL_SHARED, NOT_CHANNEL},
    frame::{FileRef, Forwarded, Message, Post, Reaction},
    handle::mentions_bot,
    human::{Actor, NOT_HUMAN},
    socket::Installation,
    surroundings::Said,
    ux::{StopWord, TrackedRun},
};
use crate::{
    entrance::Real,
    identity,
    inbound::{Event, Inbound, valid_request_id},
    ingress::Admission,
    routes::Routes,
    stop::is_stop_phrase,
    trigger,
};
use bot_core::{
    id::{BindingId, PrincipalId, RequestId},
    intake::{SURROUNDINGS, SURROUNDINGS_MISSING},
    profile::Adapter,
    slack::{BotThread, SlackEvent, SlackSource, SourceKind},
    state::{Conversation, ConversationKind},
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use tokio_util::sync::CancellationToken;

pub(super) struct SlackAdmission {
    pub real: Real,
    pub principal: PrincipalId,
    pub request: String,
    pub kind: ConversationKind,
    pub source_kind: SourceKind,
    pub team: String,
    pub channel: String,
    pub user: String,
    pub ts: String,
    /// Root of the thread this message replies in.
    pub thread_ts: Option<String>,
    /// Thread that holds the conversation and its replies; `None` is the 1:1 channel itself.
    pub home: Option<String>,
    /// Slack markup without the bot's own mention.
    pub text: String,
    pub files: Vec<FileRef>,
    pub forwarded: Vec<Forwarded>,
    pub event_id: Option<String>,
    /// Payload fields besides the text and what surrounds it.
    pub body: Value,
    pub event: Event,
    /// By a mention or in a 1:1 chat.
    pub called: bool,
}

pub(super) struct ChannelMsg {
    pub team: String,
    pub channel: String,
    pub user: String,
    pub text: String,
    pub ts: String,
    pub thread_ts: Option<String>,
    pub files: Vec<FileRef>,
    pub forwarded: Vec<Forwarded>,
    pub event_id: Option<String>,
    pub mention_event: bool,
}

impl From<Message> for ChannelMsg {
    fn from(message: Message) -> Self {
        Self {
            team: message.team,
            channel: message.channel,
            user: message.user,
            text: message.text,
            ts: message.ts,
            thread_ts: message.thread_ts,
            files: message.files,
            forwarded: message.forwarded,
            event_id: message.event_id,
            mention_event: true,
        }
    }
}

enum Pick {
    Mention,
    Reply(String),
}

struct ChannelRoute<'a> {
    real: Real,
    binding: &'a BindingId,
    events: &'a BTreeSet<SlackEvent>,
    snapshot: &'a std::sync::Arc<bot_core::profile::Snapshot>,
    catch_all: bool,
}

impl SlackGateway {
    pub(super) async fn try_stop(
        &self,
        install: &Installation,
        routes: &Routes,
        conversation: &Conversation,
        user: &str,
        called: bool,
    ) -> StopWord {
        let Some(ux) = &self.ux else {
            return StopWord::Pass;
        };
        let snapshot = routes.snapshot(&install.profile).map(|v| &**v);
        ux.on_stop_word(&self.ingress, install, snapshot, conversation, user, called)
            .await
    }

    pub(super) async fn admit_slack_message(
        &self,
        install: &Installation,
        routes: &Routes,
        mut msg: SlackAdmission,
        stop: &CancellationToken,
    ) -> bool {
        let catch_all = matches!(msg.real, Real::SlackChannels { .. });
        msg.body["text"] = json!(msg.text);
        let mut attachments = Vec::new();
        // Look around only for registered members of this profile so non-members trigger zero Slack API calls
        // (only a stranger's name is read, and only where a profile with features can let them in by it).
        if routes.find(&msg.real).is_some_and(|route| {
            route.snapshot.id == install.profile
                && route.snapshot.members.contains_key(&msg.principal)
        }) {
            let limits = *self.ingress.limits();
            let workspace = self.ingress.host().slack.workspaces.get(&install.alias);
            let said = Said {
                channel: &msg.channel,
                user: &msg.user,
                ts: &msg.ts,
                thread: msg.thread_ts.as_deref(),
                direct: msg.kind == ConversationKind::Direct,
                text: &msg.text,
                files: &msg.files,
                forwarded: &msg.forwarded,
            };
            let context_messages = workspace.map_or(0, |ws| ws.context_messages);
            let seen = self
                .look_around(install, &said, context_messages, limits.body_bytes)
                .await;
            attachments = seen.file_ids;
            attachments.truncate(limits.attachments);
            msg.body["text"] = json!(seen.text);
            for (key, value) in [
                ("sender_name", seen.sender_name.map(Value::from)),
                ("channel_name", seen.channel_name.map(Value::from)),
                (SURROUNDINGS, seen.surroundings.map(Value::from)),
                (
                    SURROUNDINGS_MISSING,
                    seen.missing.then_some(Value::Bool(true)),
                ),
                (
                    "images",
                    (!seen.images.is_empty()).then(|| json!(seen.images)),
                ),
            ] {
                if let Some(value) = value {
                    msg.body[key] = value;
                }
            }
        }
        if msg.called {
            self.name_stranger(install, routes, &mut msg).await;
        }
        let inbound = Inbound {
            real: msg.real,
            principal: msg.principal.clone(),
            request: RequestId(msg.request.clone()),
            conversation: Conversation {
                kind: msg.kind,
                id: msg.channel.clone(),
                thread: msg.home.clone(),
            },
            attachments: attachments
                .iter()
                .map(|id| format!("slack:{}/{id}", install.alias))
                .collect(),
            body: msg.body,
            event: msg.event,
        };
        let source = SlackSource {
            kind: msg.source_kind,
            team: msg.team.clone(),
            channel: msg.channel.clone(),
            ts: msg.ts.clone(),
            thread_ts: msg.thread_ts,
            event_id: msg.event_id.unwrap_or(msg.request),
            reaction: None,
        };
        // Admit against the ownership-verified `routes` snapshot so concurrent updates cannot cross profiles.
        let admission = self
            .ingress
            .admit_sourced(routes, inbound, Some(source))
            .await;
        if let (Some(ux), Admission::Accepted { run, .. }) = (&self.ux, &admission) {
            // An unmentioned reply that took over a request which called the bot is answered as openly as that one.
            let follow_ups = self.ingress.follow_ups();
            let called = msg.called || follow_ups.is_some_and(|follow_ups| follow_ups.called(run));
            ux.track(
                TrackedRun {
                    profile: install.profile.clone(),
                    workspace: install.alias.clone(),
                    team: msg.team,
                    channel: msg.channel,
                    thread_ts: msg.home.unwrap_or_default(),
                    msg_ts: msg.ts,
                    user: msg.user,
                    principal: msg.principal,
                    run: run.clone(),
                    catch_all,
                    silent: !called,
                },
                stop.clone(),
            );
        }
        admission.settled()
    }

    /// Explicit channel bindings take precedence over workspace-wide `channels: true` bindings.
    fn channel_route<'a>(
        &self,
        install: &Installation,
        routes: &'a Routes,
        team: &str,
        channel: &str,
    ) -> Option<ChannelRoute<'a>> {
        let explicit = Real::SlackChannel {
            team: team.to_owned(),
            channel: channel.to_owned(),
        };
        if let Some(route) = routes.find(&explicit) {
            if route.snapshot.id != install.profile {
                return None;
            }
            return match &route.binding.source {
                Adapter::SlackChannel {
                    channel: Some(_),
                    events,
                    ..
                } => Some(ChannelRoute {
                    real: explicit,
                    binding: route.binding_id,
                    events,
                    snapshot: route.snapshot,
                    catch_all: false,
                }),
                _ => None,
            };
        }
        if !channel::is_channel_id(channel) {
            return None;
        }
        let wide = Real::SlackChannels {
            team: team.to_owned(),
        };
        let route = routes.find(&wide)?;
        if route.snapshot.id != install.profile {
            return None;
        }
        match &route.binding.source {
            Adapter::SlackChannel {
                channel: None,
                events,
                ..
            } => Some(ChannelRoute {
                real: wide,
                binding: route.binding_id,
                events,
                snapshot: route.snapshot,
                catch_all: true,
            }),
            _ => None,
        }
    }

    fn is_answering(&self, install: &Installation, channel: &str, root_ts: &str) -> bool {
        let active = self
            .ux
            .as_ref()
            .and_then(|ux| ux.active_by_thread(channel, root_ts));
        active.is_some_and(|run| run.info.profile == install.profile && !run.info.silent)
    }

    /// Returns `None` on store outage so the caller leaves the event unacked for redelivery.
    async fn thread_known(
        &self,
        install: &Installation,
        binding: &BindingId,
        channel: &str,
        root_ts: &str,
    ) -> Option<bool> {
        let Some(threads) = &self.threads else {
            return Some(false);
        };
        threads
            .known(thread_key(install, binding, channel, root_ts))
            .await
            .ok()
    }

    /// Classifies a channel message consistently across `app_mention` and `message.channels` deliveries.
    /// Returns whether the socket envelope may be acknowledged.
    pub(super) async fn on_channel_message(
        &self,
        install: &Installation,
        msg: ChannelMsg,
        stop: &CancellationToken,
    ) -> bool {
        if msg.team != install.team {
            return true;
        }
        let Ok(routes) = self.ingress.routes() else {
            return false;
        };
        let Some(matched) = self.channel_route(install, &routes, &msg.team, &msg.channel) else {
            return true;
        };
        let mentioned = msg.mention_event || mentions_bot(&msg.text, &install.bot_user);
        let text = super::handle::strip_mention(&msg.text, &install.bot_user);
        let root = msg.thread_ts.as_deref().filter(|root| *root != msg.ts);
        let pick = if mentioned && matched.events.contains(&SlackEvent::Mention) {
            Pick::Mention
        } else if let (Some(root), true) = (root, matched.events.contains(&SlackEvent::ThreadReply))
        {
            match self
                .thread_known(install, matched.binding, &msg.channel, root)
                .await
            {
                Some(true) => Pick::Reply(root.to_owned()),
                // The bot is about to answer here for the first time.
                Some(false) if self.is_answering(install, &msg.channel, root) => {
                    Pick::Reply(root.to_owned())
                }
                Some(false) => return true,
                None => return false,
            }
        } else {
            return true;
        };
        let Some(principal) = identity::slack(&install.alias, &msg.user) else {
            return true;
        };
        // Deduplicate `app_mention` and `message.channels` for the same post via `channel.ts`.
        let request = format!("{}.{}", msg.channel, msg.ts);
        if !valid_request_id(&request) {
            return true;
        }
        if matched.catch_all {
            // Skip `conversations.info` lookup for non-members.
            if !matched.snapshot.members.contains_key(&principal) {
                if matches!(pick, Pick::Mention) {
                    self.note_stranger(install, matched.snapshot, &principal, &msg.user)
                        .await;
                }
                return true;
            }
            let Some(verdict) = self.check_channel(install, &msg.channel).await else {
                return false;
            };
            if let ChannelVerdict::Refused(reason) = verdict {
                if reason == EXTERNAL_SHARED || reason == NOT_CHANNEL {
                    tracing::debug!(
                        workspace = %install.alias,
                        reason,
                        "ignoring mention in disallowed Slack channel"
                    );
                } else {
                    tracing::warn!(
                        workspace = %install.alias,
                        reason,
                        "could not verify Slack channel — check bot scopes `channels:read`/`groups:read` and Slack connectivity"
                    );
                }
                return true;
            }
        }
        let home = msg.thread_ts.clone().unwrap_or_else(|| msg.ts.clone());
        let is_mention = matches!(pick, Pick::Mention);
        let _turn = self.deliveries.enter(&request).await;
        if is_stop_phrase(&text, &self.ingress.host().stop_words) {
            if self.deliveries.has_stopped(&request) {
                return true;
            }
            let here = Conversation {
                kind: ConversationKind::Channel,
                id: msg.channel.clone(),
                thread: Some(home.clone()),
            };
            let stopped = self.try_stop(install, &routes, &here, &msg.user, is_mention);
            match stopped.await {
                StopWord::Pass => {}
                StopWord::Handled => {
                    self.deliveries.note_stop(&request);
                    return true;
                }
                StopWord::Retry => return false,
            }
        }
        let (event, source_kind, body) = match &pick {
            Pick::Mention => (Event::Message, SourceKind::Message, json!({})),
            Pick::Reply(root) => (
                Event::ThreadReply,
                SourceKind::ThreadReply,
                json!({"channel": msg.channel, "ts": msg.ts, "thread_ts": root}),
            ),
        };
        self.admit_slack_message(
            install,
            &routes,
            SlackAdmission {
                real: matched.real,
                principal,
                request,
                kind: ConversationKind::Channel,
                source_kind,
                team: msg.team,
                channel: msg.channel,
                user: msg.user,
                ts: msg.ts,
                thread_ts: msg.thread_ts,
                home: Some(home),
                text,
                files: msg.files,
                forwarded: msg.forwarded,
                event_id: msg.event_id,
                body,
                event,
                called: is_mention,
            },
            stop,
        )
        .await
    }

    pub(super) async fn on_post(
        &self,
        install: &Installation,
        post: Post,
        stop: &CancellationToken,
    ) -> bool {
        if post.team != install.team {
            return true;
        }
        if post.user.as_deref() == Some(install.bot_user.as_str()) {
            return self.note_own_post(install, &post).await;
        }
        let (true, Some(user)) = (post.human, post.user) else {
            return true;
        };
        self.on_channel_message(
            install,
            ChannelMsg {
                team: post.team,
                channel: post.channel,
                user,
                text: post.text,
                ts: post.ts,
                thread_ts: post.thread_ts,
                files: post.files,
                forwarded: post.forwarded,
                event_id: post.event_id,
                mention_event: false,
            },
            stop,
        )
        .await
    }

    /// Records the bot's own channel post as thread-participation evidence without firing triggers.
    async fn note_own_post(&self, install: &Installation, post: &Post) -> bool {
        let (Some(threads), Ok(routes)) = (&self.threads, self.ingress.routes()) else {
            return self.threads.is_none() || self.ingress.routes().is_ok();
        };
        let Some(matched) = self.channel_route(install, &routes, &post.team, &post.channel) else {
            return true;
        };
        if !matched.events.contains(&SlackEvent::ThreadReply) {
            return true;
        }
        let root = post.thread_ts.as_deref().unwrap_or(&post.ts);
        threads
            .note(thread_key(install, matched.binding, &post.channel, root))
            .await
            .is_ok()
    }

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
        if let Actor::Refused(reason) = self.reaction_actor(install, &reaction.user).await {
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

fn thread_key(
    install: &Installation,
    binding: &BindingId,
    channel: &str,
    root_ts: &str,
) -> BotThread {
    BotThread {
        profile: install.profile.clone(),
        binding: binding.clone(),
        team: install.team.clone(),
        bot: install.bot_user.clone(),
        channel: channel.to_owned(),
        root_ts: root_ts.to_owned(),
    }
}
