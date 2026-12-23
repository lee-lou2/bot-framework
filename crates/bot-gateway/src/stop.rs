//! Stop words and who may stop a running task, shared by the chat gateways.
use crate::copy::Copy;
use bot_core::{id::PrincipalId, port::OpenRequest, profile::Snapshot, text::preview};

pub(crate) const STOPPED: &str = "🛑 Stopped. Anything already done stays done.";
const LEFTOVERS: &str = "Already done and not undone: {tools}. Ask if that should be undone, too.";
pub(crate) const NOT_YOURS: &str = "Only the person who asked or an admin can stop this task.";

const NAMED_CHARS: usize = 60;

/// Names what was stopped, for whoever cannot tell from where they said so.
pub(crate) fn stopped_notice(copy: &Copy, requests: &[OpenRequest]) -> String {
    let mut notice = copy.say(STOPPED).to_owned();
    for request in requests {
        let line = request
            .text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        notice.push_str("\n• ");
        notice.push_str(&preview(&line, NAMED_CHARS));
    }
    notice
}

/// What the stopped requests had already changed, such as a schedule that goes on.
pub(crate) fn leftovers(copy: &Copy, requests: &[OpenRequest]) -> Option<String> {
    let mut tools: Vec<&str> = Vec::new();
    for tool in requests.iter().flat_map(|request| &request.done) {
        let name = copy.say(&tool.0);
        if !tools.contains(&name) {
            tools.push(name);
        }
    }
    (!tools.is_empty()).then(|| copy.fill(LEFTOVERS, &[("tools", &tools.join(", "))]))
}

/// Footer Slack adds under messages an app sends for a person.
const AUTO_SEND_NOTICE: &str = "Sent automatically";

/// Lowercase letters and digits only, so case, spaces, and punctuation do not matter.
fn fold(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Matches only standalone stop commands (built-in ones and the host's `extra`)
/// so normal questions containing stop words are not intercepted.
pub fn is_stop_phrase(text: &str, extra: &[String]) -> bool {
    const COMMANDS: [&str; 6] = [
        "stop",
        "cancel",
        "abort",
        "halt",
        "stopplease",
        "cancelplease",
    ];
    let text = text.split(AUTO_SEND_NOTICE).next().unwrap_or_default();
    let said = fold(text);
    !said.is_empty()
        && (COMMANDS.contains(&said.as_str()) || extra.iter().any(|word| fold(word) == said))
}

/// The requester and admins may stop a task, as long as they are still members.
pub(crate) fn can_stop(
    snapshot: Option<&Snapshot>,
    actor: &PrincipalId,
    requester: &PrincipalId,
) -> bool {
    let Some(roles) = snapshot.and_then(|s| s.members.get(actor)) else {
        return false;
    };
    actor == requester
        || roles
            .iter()
            .any(|r| matches!(r.as_str(), "admin" | "owner"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_phrase_matches_only_exact_commands() {
        let extra = ["Halt now".to_owned(), "그만".to_owned()];
        for text in [
            "stop",
            "Cancel please",
            "STOP!",
            "  abort. ",
            "halt",
            "stop please Sent automatically · test",
            "halt NOW",
            "그만!",
        ] {
            assert!(is_stop_phrase(text, &extra), "{text}");
        }
        for text in [
            "stop this",
            "why is the server stopped",
            "don't stop",
            "",
            "그만두면 어때",
        ] {
            assert!(!is_stop_phrase(text, &extra), "{text}");
        }
        assert!(!is_stop_phrase("그만", &[]));
        assert!(!is_stop_phrase("", &["!".to_owned()]));
    }

    #[test]
    fn can_stop_requires_current_membership_even_for_the_requester() {
        let mut snap = crate::testing::profile("personal")
            .member("slack:home/U1", &["member"])
            .member("slack:home/U2", &["admin"])
            .member("slack:home/U3", &["owner"])
            .member("slack:home/U4", &["member"])
            .build();
        let u1 = PrincipalId("slack:home/U1".into());
        let u2 = PrincipalId("slack:home/U2".into());
        let u3 = PrincipalId("slack:home/U3".into());
        let u4 = PrincipalId("slack:home/U4".into());
        assert!(can_stop(Some(&snap), &u1, &u1));
        assert!(can_stop(Some(&snap), &u2, &u1));
        assert!(can_stop(Some(&snap), &u3, &u1));
        assert!(!can_stop(Some(&snap), &u4, &u1));
        // Missing snapshot or revoked membership denies even the original requester.
        assert!(!can_stop(None, &u1, &u1));
        std::sync::Arc::make_mut(&mut snap).members.remove(&u1);
        assert!(!can_stop(Some(&snap), &u1, &u1));
    }
}
