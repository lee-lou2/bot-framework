//! Shared state enums, conversation/origin metadata, `RunContext`, and `Approval` vocabulary.

use crate::{command::Work, id::*};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunState {
    Ready,
    Leased,
    Waiting,
    Retry,
    Succeeded,
    Dead,
    Cancelled,
}

impl RunState {
    pub fn is_final(self) -> bool {
        matches!(self, Self::Succeeded | Self::Dead | Self::Cancelled)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EffectState {
    Started,
    Confirmed,
    Rejected,
    Held,
}

/// Operator confirmed a held step did not execute; consumed on the next successful claim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EffectResolution {
    NotExecuted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Risk {
    Read,
    Write,
    Irreversible,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Visibility {
    Private,
    Profile,
}

/// Persisted in SQL constraints; adding a variant requires a matching migration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConversationKind {
    Direct,
    Channel,
    Cli,
    Http,
    Scheduled,
}

/// Origin recorded at authenticated root intake or schedule fire, stored separately from reply conversation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunOrigin {
    Message,
    Http,
    Schedule,
    Wake,
    Unknown,
}

impl RunOrigin {
    /// For authenticated gateways and private DM ingress only; scheduled runs set origin directly.
    pub fn from_ingress(kind: &ConversationKind, principal: &PrincipalId) -> Self {
        use crate::identity::{IdentityKind, identity_kind};
        match (kind, identity_kind(&principal.0)) {
            (ConversationKind::Cli, Some(IdentityKind::Local))
            | (ConversationKind::Direct | ConversationKind::Channel, Some(IdentityKind::Slack))
            | (
                ConversationKind::Direct | ConversationKind::Channel,
                Some(IdentityKind::Telegram),
            ) => Self::Message,
            (ConversationKind::Http, Some(IdentityKind::Http)) => Self::Http,
            _ => Self::Unknown,
        }
    }

    /// Fixed wire value shared by MCP metadata and the ledger.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Http => "http",
            Self::Schedule => "schedule",
            Self::Wake => "wake",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_recorded(value: &str) -> Self {
        match value {
            "message" => Self::Message,
            "http" => Self::Http,
            "schedule" => Self::Schedule,
            "wake" => Self::Wake,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Conversation {
    pub kind: ConversationKind,
    pub id: String,
    pub thread: Option<String>,
}

/// Trigger IDs are unique per owning agent within a profile.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TriggerRef {
    pub agent: AgentId,
    pub id: String,
}

/// Host-authenticated per-adapter intake details loaded from the root request (inherited by children).
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct IntakeMeta {
    /// Triggering Slack message timestamp (`ts`), distinct from `conversation.thread` on thread replies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_ts: Option<String>,
    /// Authenticated HTTP webhook method and mount-relative path (`None` for non-HTTP and OpenAI API runs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_route: Option<(String, String)>,
    /// Triggering Telegram message ID (`message.message_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// Replied-to Telegram message ID (`message.reply_to_message.message_id`, excluding forum creation stubs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<String>,
    /// Self-chosen display name of the Slack or Telegram sender: unverified, for prompts only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_name: Option<String>,
    /// Slack channel name, which members can change: unverified, for prompts only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_name: Option<String>,
    /// A final answer of exactly `<quiet>` posts nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quiet: bool,
    /// Host-authenticated per-request knowledge scope (e.g. signed HTTP JWT `bot_scope` claim), inherited by children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub knowledge_scope: Option<String>,
    /// Host-authenticated HTTP `Idempotency-Key` request identifier, inherited by children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// Share scope is bound to the original request's profile, principal, and conversation.
#[derive(Clone, Debug)]
pub struct RunContext {
    pub attempt: Attempt,
    pub root: RunId,
    /// Root origin, preserved across delegation and resume.
    pub origin: RunOrigin,
    pub principal: PrincipalId,
    pub agent: AgentId,
    pub conversation: Conversation,
    /// Root intake binding, inherited unchanged by delegated children.
    pub binding: BindingId,
    /// OpenAI-compatible intake origin when root entered via HTTP API (inherited by children).
    pub api: Option<crate::api::ApiOrigin>,
    /// Root intake metadata (Slack `message_ts`, Telegram message IDs, HTTP webhook route, `knowledge_scope`), inherited by children.
    pub intake: IntakeMeta,
    pub scopes: std::collections::BTreeSet<String>,
    pub private_memory_read: bool,
    pub work: Work,
    pub approver: Option<PrincipalId>,
    /// Shared by a scheduled run and its children; `None` for normal requests.
    pub trigger: Option<TriggerRef>,
}

#[derive(Clone, Debug)]
pub struct Approval {
    pub nonce: ApprovalId,
    pub attempt: Attempt,
    pub call: CallId,
    pub requester: PrincipalId,
    pub approver: PrincipalId,
    pub risk: Risk,
    pub policy_revision: Revision,
    pub tool: ToolId,
    pub tool_revision: Revision,
    pub args_sha256: [u8; 32],
    pub expires_at: std::time::SystemTime,
}

#[cfg(test)]
mod tests {
    use super::IntakeMeta;

    #[test]
    fn intake_meta_serde_keeps_legacy_objects_compatible_and_omits_none_fields() {
        let empty: IntakeMeta = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, IntakeMeta::default());
        assert_eq!(serde_json::to_string(&empty).unwrap(), "{}");

        let tg = IntakeMeta {
            message_id: Some("1205".into()),
            reply_to_message_id: Some("1201".into()),
            ..IntakeMeta::default()
        };
        let encoded = serde_json::to_string(&tg).unwrap();
        assert_eq!(
            encoded,
            r#"{"message_id":"1205","reply_to_message_id":"1201"}"#
        );
        assert_eq!(serde_json::from_str::<IntakeMeta>(&encoded).unwrap(), tg);
    }
}
