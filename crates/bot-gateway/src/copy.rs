//! Fixed texts the chat gateways post, and the host's own wording for them (`gateway.copy`), keyed by the English text.
use serde::Deserialize;
use std::collections::BTreeMap;

/// Every replaceable text; words in braces are filled in when the text is posted.
pub const TEXTS: &[&str] = &[
    // Progress
    "⏳ {doing}",
    "Waiting in queue",
    "Drafting reply",
    "Thinking deeply",
    "Running tool: {tool}",
    "Working as {agent}",
    "Waiting for approval",
    "Waiting on sub-task",
    "Retrying",
    "Finishing up",
    "Stopping",
    // Stopping a task
    "Request received",
    "Loading context",
    "Sending",
    "Stop here",
    "Continue",
    "⏳ Task in progress",
    "🛑 Stopped",
    "{doing} · {time} elapsed",
    "{seconds}s",
    "{minutes}m {seconds}s",
    "Nothing was posted. Ask again if you still need it.",
    "Stopping now discards the reply.",
    "🛑 Stop requested. I'll post the result below.",
    "▶️ Continuing without stopping.",
    "✔️ The task finished while waiting for confirmation.",
    "This task has already finished or the prompt has expired.",
    "Only the person who asked or an admin can stop this task.",
    "🛑 Stopped. Anything already done stays done.",
    "Already done and not undone: {tools}. Ask if that should be undone, too.",
    // Approval cards
    "Approval request",
    "Requested in {channel}",
    "View thread",
    "Memory share approval",
    "Approve",
    "Deny",
    "Tool",
    "Risk",
    "Reason",
    "Requester",
    "Approver",
    "Recipient",
    "Content",
    "Args",
    "Memory ID",
    "Scope",
    "Profile-wide (currently private to you)",
    "Body",
    "Draft",
    "Person",
    "Name",
    "Name note",
    "Change",
    "Role",
    "Access: {feature}",
    "Also: {feature}",
    "Kept: {feature}",
    "no access",
    "read only",
    "read and write",
    "part of it",
    "adds a new person",
    "unblocks",
    "blocks",
    "removes",
    "names them",
    "role: {roles}",
    "chosen by them, not verified",
    "✅ Approved",
    "⛔ Denied",
    "⌛ Expired",
    "↻ Conditions changed; new approval required",
    "⛔ Revoked",
    "Approval required. Content is too long to display here — review and approve in the admin UI.",
    // Answers to a click
    "Approved",
    "Denied",
    "Could not process right now — please try clicking again shortly.",
    "Cannot approve using this card.",
    "Only registered users can act on this approval.",
    "Only the designated approver can act on this approval.",
    "Unknown approval card.",
    "Card message is unavailable.",
    "This card is no longer valid.",
    "A different decision has already been recorded for this card.",
    "This card is not open yet — please try again shortly.",
    "This request is already closed.",
    // Notices in the originating conversation
    "My answer may not have been posted. Please ask again if you can't see it.",
    "Approval request sent via DM",
    "Approval request could not be sent via DM; request closed.",
    "Could not confirm approval DM delivery; request closed.",
    "Scheduled message destination is no longer registered; schedule stopped.",
    "Scheduled delivery route changed; this reply was not sent.",
    "I couldn't finish a scheduled task. Ask me again if you still need it:",
    "A file could not be attached to this reply.",
    "A file may not have been attached to this reply.",
];

/// Replacements by English text. Tool IDs, argument names, risk or reason codes, and principals on cards can be renamed the same way.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(transparent)]
pub struct Copy(BTreeMap<String, String>);

fn is_identifier(key: &str) -> bool {
    key.starts_with(|c: char| c.is_ascii_lowercase())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b':'))
}

impl Copy {
    /// The host's wording, or the text itself.
    pub fn say<'a>(&'a self, text: &'a str) -> &'a str {
        self.0.get(text).map_or(text, String::as_str)
    }

    /// Like `say`, filling `{name}` with `value`; a wording may leave the placeholder out.
    pub fn fill(&self, text: &str, values: &[(&str, &str)]) -> String {
        values
            .iter()
            .fold(self.say(text).to_owned(), |out, (name, value)| {
                out.replace(&format!("{{{name}}}"), value)
            })
    }

    pub fn validate(&self) -> Result<(), String> {
        for (text, wording) in &self.0 {
            if !TEXTS.contains(&text.as_str()) && !is_identifier(text) {
                return Err(format!(
                    "{text:?} is not a text of this version (see docs/gateway.md)"
                ));
            }
            if wording.trim().is_empty()
                || wording.chars().count() > 200
                || wording.chars().any(char::is_control)
            {
                return Err(format!(
                    "wording for {text:?} must be 1 to 200 characters on one line"
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn copy(value: serde_json::Value) -> Copy {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn the_hosts_wording_replaces_a_text_and_keeps_its_placeholders_optional() {
        let own = copy(
            json!({"Approve": "승인", "Running tool: {tool}": "확인하는 중", "Working as {agent}": "{agent} 담당이 보는 중", "db.query": "조회"}),
        );
        assert!(own.validate().is_ok());
        assert_eq!((own.say("Approve"), own.say("Deny")), ("승인", "Deny"));
        assert_eq!(
            own.fill("Running tool: {tool}", &[("tool", "a.b")]),
            "확인하는 중"
        );
        assert_eq!(
            own.fill("Working as {agent}", &[("agent", "ops")]),
            "ops 담당이 보는 중"
        );
        assert_eq!(
            Copy::default().fill("Running tool: {tool}", &[("tool", "a.b")]),
            "Running tool: a.b"
        );
        assert_eq!(own.say("db.query"), "조회");
    }

    #[test]
    fn a_misspelled_text_or_an_unusable_wording_is_refused() {
        for (text, wording) in [
            ("Aprove", "승인"),
            ("Approve", " "),
            ("Approve", "a\nb"),
            ("Not a text", "x"),
        ] {
            assert!(copy(json!({ text: wording })).validate().is_err(), "{text}");
        }
        assert!(
            copy(json!({"Approve": "x".repeat(201)}))
                .validate()
                .is_err()
        );
    }
}
