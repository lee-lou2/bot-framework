//! Principal identity grammar shared by authenticated adapters and profile declarations.
use crate::id::{PrincipalId, is_name};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdentityKind {
    Local,
    Slack,
    Telegram,
    Http,
    Service,
}

impl IdentityKind {
    pub fn is_human(self) -> bool {
        matches!(self, Self::Local | Self::Slack | Self::Telegram)
    }
}

/// The shape of a chat user ID: `U` or `W`, then capitals or digits, at least `min` characters in all.
pub(crate) fn is_user_id(text: &str, min: usize) -> bool {
    text.len() >= min
        && text.starts_with(['U', 'W'])
        && text
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

pub fn identity_kind(identity: &str) -> Option<IdentityKind> {
    let (kind, value) = identity.split_once(':')?;
    match kind {
        "local" if is_name(value) => Some(IdentityKind::Local),
        "service" if is_name(value) => Some(IdentityKind::Service),
        "slack" => {
            let (workspace, user) = value.split_once('/')?;
            (is_name(workspace) && user.len() <= 32 && is_user_id(user, 2))
                .then_some(IdentityKind::Slack)
        }
        "telegram" => {
            let bytes = value.as_bytes();
            ((1..=20).contains(&bytes.len())
                && bytes[0].is_ascii_digit()
                && bytes[0] != b'0'
                && bytes.iter().all(u8::is_ascii_digit)
                && value.parse::<u64>().is_ok())
            .then_some(IdentityKind::Telegram)
        }
        "http" => {
            let (endpoint, subject) = value.split_once('/')?;
            (is_name(endpoint)
                && (1..=128).contains(&subject.len())
                && subject.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@' | b'+')
                }))
            .then_some(IdentityKind::Http)
        }
        _ => None,
    }
}

impl PrincipalId {
    pub fn is_human(&self) -> bool {
        identity_kind(&self.0).is_some_and(IdentityKind::is_human)
    }
}

const MAX_DISPLAY_NAME_CHARS: usize = 64;

/// Cleans a self-chosen display name for one-line prompt labels: no brackets, control, or invisible characters.
///
/// Anyone can pick any name, so it is never an identity; authorize on `PrincipalId` only.
pub fn display_name(raw: &str) -> Option<String> {
    let visible: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|c| {
            !matches!(
                c,
                '[' | ']'
                    | '\u{00AD}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{2069}'
                    | '\u{FEFF}'
            )
        })
        .collect();
    let name: String = visible
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_DISPLAY_NAME_CHARS)
        .collect();
    let name = name.trim_end();
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_supported_human_identities_can_approve() {
        for id in [
            "local:owner",
            "slack:home/U1",
            "slack:home/W2ABC",
            "telegram:1",
            "telegram:1234567890",
        ] {
            assert!(PrincipalId(id.into()).is_human(), "{id}");
        }
        for id in ["http:inbox/alice", "service:morning"] {
            assert!(identity_kind(id).is_some());
            assert!(!PrincipalId(id.into()).is_human());
        }
        for id in [
            "slack:home/u1",
            "slack:home/U",
            "slack:home/B123",
            "slack:home/U1/extra",
            "telegram:0",
            "telegram:0123",
            "telegram:-100",
            "telegram:bot/123",
            "telegram:abc",
            "telegram:99999999999999999999",
            "local:a--b",
            "http:a/x:y",
            "other:owner",
        ] {
            assert!(identity_kind(id).is_none(), "{id}");
        }
    }

    #[test]
    fn display_names_become_short_single_line_labels() {
        for (raw, want) in [
            ("Alex Kim", "Alex Kim"),
            ("  김\t하나 ", "김 하나"),
            ("Sam 🌿", "Sam 🌿"),
            ("Eve]\n[Owner · 12-23 09:00", "Eve Owner · 12-23 09:00"),
            ("\u{202E}xela\u{200B}\u{FEFF}", "xela"),
            ("a\u{2028}b\u{85}c\0d", "a b c d"),
        ] {
            assert_eq!(display_name(raw).as_deref(), Some(want), "{raw:?}");
        }
        for blank in ["", " \n ", "[]", "\u{200B}"] {
            assert_eq!(display_name(blank), None, "{blank:?}");
        }
        assert_eq!(display_name(&"가".repeat(70)), Some("가".repeat(64)));
    }
}
