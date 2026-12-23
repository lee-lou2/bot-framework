//! Display names of Slack people and channels, cached so that reading a thread costs few API calls.
use super::{
    SlackGateway,
    api::{Body, Raw},
    socket::Installation,
    text::Names,
};
use bot_core::identity::display_name;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

const FRESH: Duration = Duration::from_secs(60 * 60);
/// A name that could not be read (missing scope, outage) is asked for again after this long.
const RETRY: Duration = Duration::from_secs(5 * 60);
/// People looked up for one request; the rest keep their IDs.
const MAX_LOOKUPS: usize = 20;

/// Workspace alias and the ID of a person or channel.
type Key = (String, String);

/// Names by ID, or `None` when Slack would not tell, with the time they were read.
#[derive(Default)]
pub(super) struct People {
    seen: Mutex<HashMap<Key, (Option<String>, Instant)>>,
}

impl People {
    fn cached(&self, workspace: &str, id: &str) -> Option<Option<String>> {
        let seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        let (name, at) = seen.get(&(workspace.to_owned(), id.to_owned()))?;
        let keep = if name.is_some() { FRESH } else { RETRY };
        (at.elapsed() < keep).then(|| name.clone())
    }

    pub(super) fn remember(&self, workspace: &str, id: &str, name: Option<String>) {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).insert(
            (workspace.to_owned(), id.to_owned()),
            (name, Instant::now()),
        );
    }
}

/// The name Slack shows next to someone's messages.
fn user_name(user: &Value) -> Option<String> {
    [
        &user["profile"]["display_name"],
        &user["profile"]["real_name"],
        &user["real_name"],
        &user["name"],
    ]
    .into_iter()
    .find_map(|name| display_name(name.as_str()?))
}

pub(super) fn channel_name(reply: &Value) -> Option<String> {
    display_name(reply["channel"]["name"].as_str()?)
}

impl SlackGateway {
    async fn name_of(
        &self,
        install: &Installation,
        token: &str,
        method: &str,
        field: &'static str,
        id: &str,
        read: fn(&Value) -> Option<String>,
    ) -> Option<String> {
        if let Some(known) = self.people.cached(&install.alias, id) {
            return known;
        }
        let form = vec![(field, id.to_owned())];
        let name = match self
            .creds
            .call_passive(method, token, Body::Form(form))
            .await
        {
            Raw::Ok(reply) => read(&reply),
            Raw::Error(code) => {
                tracing::warn!(workspace = %install.alias, method, error = %code, "cannot read a Slack name");
                None
            }
            // Transient trouble is not remembered.
            _ => return None,
        };
        self.people.remember(&install.alias, id, name.clone());
        name
    }

    /// Names of `ids`, leaving out those Slack will not tell.
    pub(super) async fn names(&self, install: &Installation, token: &str, ids: &[String]) -> Names {
        let asked = ids.iter().take(MAX_LOOKUPS).map(|id| async move {
            let read = |reply: &Value| user_name(&reply["user"]);
            let name = self
                .name_of(install, token, "users.info", "user", id, read)
                .await?;
            Some((id.clone(), name))
        });
        futures_util::future::join_all(asked)
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    /// Asks Slack only when `ask` is set; a name learned earlier is used either way.
    pub(super) async fn channel_label(
        &self,
        install: &Installation,
        token: &str,
        channel: &str,
        ask: bool,
    ) -> Option<String> {
        if !ask {
            return self.people.cached(&install.alias, channel).flatten();
        }
        self.name_of(
            install,
            token,
            "conversations.info",
            "channel",
            channel,
            channel_name,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_shown_name_wins_over_the_account_name() {
        for (user, want) in [
            (
                json!({"name": "akim", "profile": {"display_name": "Alex", "real_name": "Alex Kim"}}),
                Some("Alex"),
            ),
            (
                json!({"name": "akim", "profile": {"display_name": "", "real_name": "Alex Kim"}}),
                Some("Alex Kim"),
            ),
            (
                json!({"name": "akim", "real_name": " [Alex]\nKim "}),
                Some("Alex Kim"),
            ),
            (json!({"name": "akim"}), Some("akim")),
            (json!({}), None),
        ] {
            assert_eq!(user_name(&user).as_deref(), want, "{user}");
        }
    }

    #[test]
    fn a_refused_name_is_remembered_too_but_only_per_workspace() {
        let people = People::default();
        people.remember("home", "U1", Some("Alex".into()));
        people.remember("home", "U2", None);
        assert_eq!(people.cached("home", "U1"), Some(Some("Alex".into())));
        assert_eq!(people.cached("home", "U2"), Some(None));
        assert_eq!(people.cached("work", "U1"), None);
    }
}
