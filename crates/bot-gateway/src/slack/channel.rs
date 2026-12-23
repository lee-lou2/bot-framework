//! Live `conversations.info` fail-closed verification blocking Slack Connect and non-channel targets on `channels: true` bindings.
use super::{
    SlackGateway,
    api::{Body, Raw},
    creds::Credentials,
    people::channel_name,
    socket::Installation,
};
use crate::host::is_slack_id;
use serde_json::Value;
use std::time::Duration;

/// Must complete inside Slack's 3-second Socket Mode ack deadline.
const LOOKUP_LIMIT: Duration = Duration::from_secs(2);
/// Outbox pre-send check budget before failing retryably.
const SEND_LOOKUP_LIMIT: Duration = Duration::from_secs(5);
/// Transient Slack `ok: false` errors on a read-only `conversations.info` lookup.
const TRANSIENT_ERRORS: [&str; 5] = [
    "internal_error",
    "fatal_error",
    "service_unavailable",
    "request_timeout",
    "timeout",
];

pub(super) const EXTERNAL_SHARED: &str = "channel_ext_shared";
pub(super) const NOT_CHANNEL: &str = "channel_not_allowed";
pub(super) const SCOPE_MISSING: &str = "channel_scope_missing";
pub(super) const UNVERIFIED: &str = "channel_unverified";

#[derive(Debug, Eq, PartialEq)]
pub(super) enum ChannelVerdict {
    Allowed,
    Refused(&'static str),
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum ChannelSendCheck {
    Allowed,
    Rejected(&'static str),
    RateLimited(Option<Duration>),
    Retryable,
}

/// Accepts public (`C...`) and private (`G...`) Slack channel IDs only (never `D...` DMs).
pub(super) fn is_channel_id(id: &str) -> bool {
    (id.starts_with('C') || id.starts_with('G')) && is_slack_id(id)
}

/// Fail-closed check requiring an internal channel in `team` with `is_ext_shared: false`.
pub(super) fn judge(reply: &Value, asked: &str, team: &str) -> ChannelVerdict {
    if !is_channel_id(asked) {
        return ChannelVerdict::Refused(NOT_CHANNEL);
    }
    let ch = &reply["channel"];
    if ch["id"].as_str() != Some(asked) {
        return ChannelVerdict::Refused(UNVERIFIED);
    }
    for flag in ["is_im", "is_mpim"] {
        match ch.get(flag) {
            None | Some(Value::Bool(false)) => {}
            Some(Value::Bool(true)) => return ChannelVerdict::Refused(NOT_CHANNEL),
            Some(_) => return ChannelVerdict::Refused(UNVERIFIED),
        }
    }
    // Fail closed: Slack must explicitly confirm `is_ext_shared: false`.
    match ch.get("is_ext_shared") {
        Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => return ChannelVerdict::Refused(EXTERNAL_SHARED),
        _ => return ChannelVerdict::Refused(UNVERIFIED),
    }
    for flag in ["is_shared", "is_pending_ext_shared"] {
        match ch.get(flag) {
            None | Some(Value::Bool(false)) => {}
            Some(Value::Bool(true)) => return ChannelVerdict::Refused(EXTERNAL_SHARED),
            Some(_) => return ChannelVerdict::Refused(UNVERIFIED),
        }
    }
    match ch.get("context_team_id") {
        None => {}
        Some(Value::String(id)) if id == team => {}
        Some(Value::String(_)) => return ChannelVerdict::Refused(EXTERNAL_SHARED),
        Some(_) => return ChannelVerdict::Refused(UNVERIFIED),
    }
    ChannelVerdict::Allowed
}

impl SlackGateway {
    /// Never cached: queries `conversations.info` per event so channels converted to Slack Connect lose access immediately.
    /// `None` when Slack does not answer; a redelivery may find out.
    pub(super) async fn check_channel(
        &self,
        install: &Installation,
        channel: &str,
    ) -> Option<ChannelVerdict> {
        if !is_channel_id(channel) {
            return Some(ChannelVerdict::Refused(NOT_CHANNEL));
        }
        // Bound both token resolution and `conversations.info` inside the same ack budget.
        let lookup = async {
            let token = self
                .creds
                .bot_token(&install.profile, &install.alias)
                .await?;
            Some(
                self.creds
                    .call(
                        "conversations.info",
                        &token,
                        Body::Form(vec![("channel", channel.to_owned())]),
                    )
                    .await,
            )
        };
        match tokio::time::timeout(LOOKUP_LIMIT, lookup).await {
            Ok(Some(Raw::Ok(reply))) => {
                self.people
                    .remember(&install.alias, channel, channel_name(&reply));
                Some(judge(&reply, channel, &install.team))
            }
            Ok(Some(Raw::Error(code))) if code == "missing_scope" => {
                Some(ChannelVerdict::Refused(SCOPE_MISSING))
            }
            Ok(Some(Raw::Error(code))) if !TRANSIENT_ERRORS.contains(&code.as_str()) => {
                Some(ChannelVerdict::Refused(UNVERIFIED))
            }
            Ok(_) | Err(_) => None,
        }
    }
}

/// Never cached: re-verifies channel status via `conversations.info` immediately before outbox posting.
pub(super) async fn check_channel_for_send(
    creds: &Credentials,
    token: &str,
    channel: &str,
    team: &str,
) -> ChannelSendCheck {
    if !is_channel_id(channel) {
        return ChannelSendCheck::Rejected(NOT_CHANNEL);
    }
    let lookup = creds.call(
        "conversations.info",
        token,
        Body::Form(vec![("channel", channel.to_owned())]),
    );
    match tokio::time::timeout(SEND_LOOKUP_LIMIT, lookup).await {
        Ok(Raw::Ok(reply)) => match judge(&reply, channel, team) {
            ChannelVerdict::Allowed => ChannelSendCheck::Allowed,
            ChannelVerdict::Refused(reason) => ChannelSendCheck::Rejected(reason),
        },
        Ok(Raw::RateLimited(wait)) => ChannelSendCheck::RateLimited(Some(wait)),
        Ok(Raw::Error(code)) if TRANSIENT_ERRORS.contains(&code.as_str()) => {
            ChannelSendCheck::Retryable
        }
        Ok(Raw::Error(code)) if code == "missing_scope" => {
            ChannelSendCheck::Rejected(SCOPE_MISSING)
        }
        Ok(Raw::Error(_)) => ChannelSendCheck::Rejected(UNVERIFIED),
        Ok(Raw::BeforeWrite | Raw::TokenRejected | Raw::Unknown) | Err(_) => {
            ChannelSendCheck::Retryable
        }
    }
}

/// Passive fail-closed channel check for best-effort UX streams (does not evict the delivery token cache).
pub(super) async fn check_channel_passive(
    creds: &Credentials,
    token: &str,
    channel: &str,
    team: &str,
) -> bool {
    if !is_channel_id(channel) {
        return false;
    }
    let lookup = creds.call_passive(
        "conversations.info",
        token,
        Body::Form(vec![("channel", channel.to_owned())]),
    );
    matches!(
        tokio::time::timeout(LOOKUP_LIMIT, lookup).await,
        Ok(Raw::Ok(reply)) if judge(&reply, channel, team) == ChannelVerdict::Allowed
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reply(ch: Value) -> Value {
        json!({"ok": true, "channel": ch})
    }

    #[test]
    fn only_an_internal_channel_matching_id_and_team_is_allowed() {
        let check = |asked: &str, extra: Value| {
            let mut ch = json!({
                "id": asked,
                "is_im": false,
                "is_mpim": false,
                "is_shared": false,
                "is_ext_shared": false,
                "is_pending_ext_shared": false,
                "context_team_id": "T1"
            });
            if let (Some(base), Some(add)) = (ch.as_object_mut(), extra.as_object()) {
                base.extend(add.clone());
            }
            judge(&reply(ch), asked, "T1")
        };
        assert_eq!(check("C123", json!({})), ChannelVerdict::Allowed);
        assert_eq!(check("G123", json!({})), ChannelVerdict::Allowed);
        assert_eq!(
            judge(
                &reply(json!({"id": "C123", "is_ext_shared": false})),
                "C123",
                "T1"
            ),
            ChannelVerdict::Allowed,
            "omitted optional flags are allowed when is_ext_shared is false"
        );
        assert_eq!(
            check("C123", json!({"is_ext_shared": true})),
            ChannelVerdict::Refused(EXTERNAL_SHARED)
        );
        assert_eq!(
            check("C123", json!({"is_shared": true})),
            ChannelVerdict::Refused(EXTERNAL_SHARED)
        );
        assert_eq!(
            check("C123", json!({"is_pending_ext_shared": true})),
            ChannelVerdict::Refused(EXTERNAL_SHARED)
        );
        assert_eq!(
            check("C123", json!({"context_team_id": "T2"})),
            ChannelVerdict::Refused(EXTERNAL_SHARED)
        );
        assert_eq!(
            check("C123", json!({"is_im": true})),
            ChannelVerdict::Refused(NOT_CHANNEL)
        );
        assert_eq!(
            check("C123", json!({"is_mpim": true})),
            ChannelVerdict::Refused(NOT_CHANNEL)
        );
        assert_eq!(
            check("D123", json!({})),
            ChannelVerdict::Refused(NOT_CHANNEL)
        );
    }

    #[test]
    fn missing_or_malformed_fields_fail_closed() {
        for bad in [
            reply(json!({"id": "C999", "is_ext_shared": false})),
            reply(json!({"id": "C123"})),
            reply(json!({"id": "C123", "is_ext_shared": null})),
            reply(json!({"id": "C123", "is_ext_shared": "false"})),
            reply(json!({"id": "C123", "is_ext_shared": false, "is_shared": "no"})),
            reply(json!({"id": "C123", "is_ext_shared": false, "is_pending_ext_shared": "no"})),
            reply(json!({"id": "C123", "is_ext_shared": false, "is_im": null})),
            reply(json!({"id": "C123", "is_ext_shared": false, "is_mpim": 0})),
            reply(json!({"id": "C123", "is_ext_shared": false, "context_team_id": 1})),
            json!({"ok": true}),
            json!({"ok": true, "channel": []}),
        ] {
            assert_eq!(
                judge(&bad, "C123", "T1"),
                ChannelVerdict::Refused(UNVERIFIED),
                "{bad}"
            );
        }
    }
}
