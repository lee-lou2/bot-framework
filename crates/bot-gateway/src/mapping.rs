//! Deterministic fingerprint of gateway identity, entrance, and auth-name mappings (excluding secret values).
//!
//! Bound into activation fingerprints so mapping changes require explicit activation.
//! Stability invariant: hosts without OpenAI endpoints omit the `openai` section so existing deployments keep
//! identical bytes; operational settings (limits, timeouts, listen/socket/admin addresses) are excluded.
use crate::host::{CliAccount, HostConfig, HostError, resolve_uid};
use sha2::{Digest, Sha256};

fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

fn optional(hash: &mut Sha256, value: Option<&str>) {
    match value {
        Some(text) => {
            hash.update([1]);
            field(hash, text.as_bytes());
        }
        None => hash.update([0]),
    }
}

fn count(hash: &mut Sha256, n: usize) {
    hash.update((n as u64).to_be_bytes());
}

/// Retained byte marker for Socket Mode reception to preserve activation fingerprint compatibility.
const RECEIVE_SOCKET: u8 = 0;

pub fn fingerprint(config: &HostConfig) -> Result<[u8; 32], HostError> {
    fingerprint_with(config, &resolve_uid)
}

/// Validates before hashing so unvalidated configs cannot enter the activation fingerprint.
pub fn fingerprint_with(
    config: &HostConfig,
    uid_of: &dyn Fn(&CliAccount) -> Result<u32, HostError>,
) -> Result<[u8; 32], HostError> {
    config.validate()?;
    let mut hash = Sha256::new();
    hash.update(b"bot-gateway-mapping-v1\0");
    hash.update(b"cli");
    count(&mut hash, config.cli.accounts.len());
    for (alias, account) in &config.cli.accounts {
        field(&mut hash, alias.as_bytes());
        hash.update(uid_of(account)?.to_be_bytes());
    }
    hash.update(b"slack");
    count(&mut hash, config.slack.workspaces.len());
    for (alias, ws) in &config.slack.workspaces {
        field(&mut hash, alias.as_bytes());
        field(&mut hash, ws.team_id.as_bytes());
        optional(&mut hash, ws.app_id.as_deref());
        hash.update([u8::from(ws.dm)]);
        hash.update([RECEIVE_SOCKET]);
        field(&mut hash, ws.bot_token.as_bytes());
        optional(&mut hash, ws.app_token.as_deref());
        // Retained empty optional marker for retired `signing_secret` to preserve activation fingerprint compatibility.
        optional(&mut hash, None);
        count(&mut hash, ws.channels.len());
        for (channel, id) in &ws.channels {
            field(&mut hash, channel.as_bytes());
            field(&mut hash, id.as_bytes());
        }
    }
    hash.update(b"http");
    count(&mut hash, config.http.endpoints.len());
    for (alias, endpoint) in &config.http.endpoints {
        field(&mut hash, alias.as_bytes());
        field(&mut hash, endpoint.issuer.as_bytes());
        field(&mut hash, endpoint.audience.as_bytes());
        field(&mut hash, endpoint.key.as_bytes());
        match endpoint.max_token_age_secs {
            Some(secs) => {
                hash.update([1]);
                hash.update(secs.to_be_bytes());
            }
            None => hash.update([0]),
        }
    }
    if !config.http.openai.is_empty() {
        hash.update(b"openai");
        count(&mut hash, config.http.openai.len());
        for (alias, endpoint) in &config.http.openai {
            field(&mut hash, alias.as_bytes());
            count(&mut hash, endpoint.keys.len());
            for (slot, key) in &endpoint.keys {
                field(&mut hash, slot.as_bytes());
                field(&mut hash, key.secret.as_bytes());
                field(&mut hash, key.subject.as_bytes());
            }
        }
    }
    if !config.telegram.bots.is_empty() {
        hash.update(b"telegram");
        count(&mut hash, config.telegram.bots.len());
        for (alias, bot) in &config.telegram.bots {
            field(&mut hash, alias.as_bytes());
            hash.update(bot.bot_id.to_be_bytes());
            hash.update([u8::from(bot.dm)]);
            field(&mut hash, bot.bot_token.as_bytes());
        }
        // Append separately only when any bot enables groups so existing DM-only deployments keep identical bytes.
        let group_bots: Vec<&String> = config
            .telegram
            .bots
            .iter()
            .filter(|(_, bot)| bot.groups)
            .map(|(alias, _)| alias)
            .collect();
        if !group_bots.is_empty() {
            hash.update(b"telegram_groups");
            count(&mut hash, group_bots.len());
            for alias in group_bots {
                field(&mut hash, alias.as_bytes());
            }
        }
    }
    // Append separately only when any Slack workspace enables all_channels so existing configs keep identical bytes.
    let all_channel_workspaces: Vec<&String> = config
        .slack
        .workspaces
        .iter()
        .filter(|(_, ws)| ws.all_channels)
        .map(|(alias, _)| alias)
        .collect();
    if !all_channel_workspaces.is_empty() {
        hash.update(b"slack_all_channels");
        count(&mut hash, all_channel_workspaces.len());
        for alias in all_channel_workspaces {
            field(&mut hash, alias.as_bytes());
        }
    }
    Ok(hash.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn base() -> Value {
        json!({
            "cli": {"accounts": {"owner": {"uid": 501}, "guest": {"os_user": "guest"}}, "socket": "/tmp/a.sock"},
            "slack": {"workspaces": {"home": {"team_id": "T1", "app_id": "A1", "bot_token": "bot-token",
                "app_token": "app-token", "dm": true, "channels": {"planning": "C1", "ops": "C2"}}}},
            "http": {"listen": "127.0.0.1:9000", "endpoints": {"inbox": {"issuer": "i", "audience": "a",
                "key": "inbox-key", "sync_wait_ms": 500, "max_token_age_secs": 600}}},
            "limits": {"body_bytes": 1000},
            "admin_url": "http://127.0.0.1:8787/ui"
        })
    }

    fn print(value: Value) -> [u8; 32] {
        let config = HostConfig::from_value(value).unwrap();
        fingerprint_with(&config, &|account| Ok(account.uid.unwrap_or(502))).unwrap()
    }

    fn changed(edit: impl FnOnce(&mut Value)) -> [u8; 32] {
        let mut value = base();
        edit(&mut value);
        print(value)
    }

    fn hex(bytes: [u8; 32]) -> String {
        bot_core::random::hex(&bytes)
    }

    #[test]
    fn a_host_without_openai_entrances_keeps_its_fingerprint_bytes() {
        assert_eq!(
            hex(print(base())),
            "59bd29edd4e4f8b1a48c39bd3ddf43768c7076b5c8dbdb6fd319540881cd987d"
        );
    }

    #[test]
    fn a_host_with_slack_workspaces_keeps_its_fingerprint_bytes() {
        let mut value = base();
        let workspaces = &mut value["slack"]["workspaces"];
        workspaces["home"]["receive"] = json!("socket");
        workspaces["team"] =
            json!({"team_id": "T2", "bot_token": "team-bot", "app_token": "team-app"});
        assert_eq!(
            hex(print(value)),
            "c58358566e39ae3096d22c0c1f665bbd2d73b7adc76faeac337467524ebfb47b"
        );
    }

    #[test]
    fn a_host_with_telegram_bots_keeps_its_fingerprint_bytes_whatever_it_shows_or_remembers() {
        let mut value = base();
        value["telegram"] = json!({"bots": {
            "ops": {"bot_id": 1001, "bot_token": "tg-token", "dm": true, "groups": true}
        }});
        let golden = "7210ec50c24c812c83cdd7a6132bf070a3f72ddf25ab718de24bc1e2a042f757";
        assert_eq!(hex(print(value.clone())), golden);
        value["telegram"]["bots"]["ops"]["failure_notice"] = json!("Please try again.");
        value["telegram"]["bots"]["ops"]["group_context"] = json!(30);
        assert_eq!(hex(print(value)), golden, "failure_notice, group_context");
    }

    fn with_openai() -> Value {
        let mut value = base();
        value["http"]["endpoints"]["openai"] = json!({"kind": "openai", "keys": {
            "automation": {"secret": "automation-api-key", "subject": "build"},
            "rotated": {"secret": "automation-api-key-2", "subject": "build"}},
            "wait_ms": 120000, "max_active_runs": 32});
        value
    }

    #[test]
    fn openai_entrances_join_the_fingerprint_by_identity_not_by_value_or_limits() {
        let original = print(with_openai());
        assert_ne!(
            original,
            print(base()),
            "adding an OpenAI entrance must change the fingerprint"
        );
        let changed_openai = |edit: &dyn Fn(&mut Value)| {
            let mut value = with_openai();
            edit(&mut value["http"]["endpoints"]["openai"]);
            print(value)
        };
        for (name, print) in [
            (
                "subject",
                changed_openai(&|e| e["keys"]["automation"]["subject"] = json!("ops")),
            ),
            (
                "secret name",
                changed_openai(&|e| e["keys"]["automation"]["secret"] = json!("other-key")),
            ),
            (
                "slot name",
                changed_openai(&|e| {
                    let keys = e["keys"].as_object_mut().unwrap();
                    let slot = keys.remove("rotated").unwrap();
                    keys.insert("next".into(), slot);
                }),
            ),
            (
                "add slot",
                changed_openai(&|e| {
                    e["keys"]["extra"] = json!({"secret": "extra-key", "subject": "build"});
                }),
            ),
            ("endpoint alias", {
                let mut value = with_openai();
                let endpoint = value["http"]["endpoints"]
                    .as_object_mut()
                    .unwrap()
                    .remove("openai")
                    .unwrap();
                value["http"]["endpoints"]["gpt"] = endpoint;
                print(value)
            }),
            (
                "remove slot",
                changed_openai(&|e| {
                    e["keys"].as_object_mut().unwrap().remove("rotated");
                }),
            ),
        ] {
            assert_ne!(print, original, "{name}");
        }
        for (name, print) in [
            ("wait_ms", changed_openai(&|e| e["wait_ms"] = json!(5000))),
            (
                "max_active_runs",
                changed_openai(&|e| e["max_active_runs"] = json!(8)),
            ),
        ] {
            assert_eq!(print, original, "{name}");
        }
    }

    #[test]
    fn openai_and_webhook_entrances_do_not_collide_in_the_fingerprint() {
        let mut webhook = base();
        webhook["http"]["endpoints"]["x"] = json!({"issuer": "i", "audience": "a", "key": "k"});
        let mut openai = base();
        openai["http"]["endpoints"]["x"] =
            json!({"kind": "openai", "keys": {"k": {"secret": "k", "subject": "i"}}});
        assert_ne!(print(webhook), print(openai));
    }

    #[test]
    fn identity_and_auth_mapping_changes_change_the_fingerprint() {
        let original = print(base());
        assert_eq!(original, print(base()), "deterministic");
        for (name, print) in [
            (
                "uid",
                changed(|v| v["cli"]["accounts"]["owner"]["uid"] = json!(502)),
            ),
            (
                "add account",
                changed(|v| v["cli"]["accounts"]["extra"] = json!({"uid": 7})),
            ),
            (
                "team_id",
                changed(|v| v["slack"]["workspaces"]["home"]["team_id"] = json!("T2")),
            ),
            (
                "app_id",
                changed(|v| v["slack"]["workspaces"]["home"]["app_id"] = json!("A2")),
            ),
            (
                "channel id",
                changed(|v| v["slack"]["workspaces"]["home"]["channels"]["ops"] = json!("C9")),
            ),
            (
                "channel alias",
                changed(|v| {
                    let channels = v["slack"]["workspaces"]["home"]["channels"]
                        .as_object_mut()
                        .unwrap();
                    let id = channels.remove("ops").unwrap();
                    channels.insert("ops2".into(), id);
                }),
            ),
            (
                "dm",
                changed(|v| v["slack"]["workspaces"]["home"]["dm"] = json!(false)),
            ),
            (
                "app_token",
                changed(|v| v["slack"]["workspaces"]["home"]["app_token"] = json!("other-app")),
            ),
            (
                "bot_token",
                changed(|v| v["slack"]["workspaces"]["home"]["bot_token"] = json!("other")),
            ),
            (
                "issuer",
                changed(|v| v["http"]["endpoints"]["inbox"]["issuer"] = json!("j")),
            ),
            (
                "audience",
                changed(|v| v["http"]["endpoints"]["inbox"]["audience"] = json!("b")),
            ),
            (
                "key name",
                changed(|v| v["http"]["endpoints"]["inbox"]["key"] = json!("other-key")),
            ),
            (
                "max_token_age_secs",
                changed(|v| v["http"]["endpoints"]["inbox"]["max_token_age_secs"] = json!(60)),
            ),
            (
                "add endpoint",
                changed(|v| {
                    v["http"]["endpoints"]["extra"] =
                        json!({"issuer": "i", "audience": "a", "key": "k"});
                }),
            ),
        ] {
            assert_ne!(print, original, "{name}");
        }
    }

    #[test]
    fn operational_values_and_key_order_do_not_change_the_fingerprint() {
        let original = print(base());
        for (name, print) in [
            (
                "socket",
                changed(|v| v["cli"]["socket"] = json!("/tmp/b.sock")),
            ),
            (
                "listen",
                changed(|v| v["http"]["listen"] = json!("127.0.0.1:9100")),
            ),
            (
                "sync_wait_ms",
                changed(|v| v["http"]["endpoints"]["inbox"]["sync_wait_ms"] = json!(900)),
            ),
            (
                "body_bytes",
                changed(|v| v["limits"]["body_bytes"] = json!(2000)),
            ),
            (
                "admin_url",
                changed(|v| v["admin_url"] = json!("http://127.0.0.1:9/ui")),
            ),
            (
                "dm_sent_notice",
                changed(|v| v["slack"]["dm_sent_notice"] = json!("Approval sent in DM")),
            ),
            (
                "note_prefix",
                changed(|v| v["slack"]["note_prefix"] = json!("Note:")),
            ),
            (
                "ack_after_secs",
                changed(|v| v["slack"]["workspaces"]["home"]["ack_after_secs"] = json!(8)),
            ),
        ] {
            assert_eq!(print, original, "{name}");
        }
    }

    #[test]
    fn field_boundaries_cannot_be_shifted_to_collide() {
        let ws = |alias: &str, team: &str, extra: Value| {
            let mut entry = json!({"team_id": team, "bot_token": "t", "app_token": "x"});
            entry
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({"slack": {"workspaces": {alias: entry}}})
        };
        let a = ws("ab", "C", json!({}));
        let b = ws("a", "BC", json!({}));
        assert_ne!(print(a), print(b));
        assert_ne!(
            print(ws("w", "T", json!({}))),
            print(ws("w", "T", json!({"app_id": "A1"})))
        );
    }

    #[test]
    fn a_config_that_validation_refuses_has_no_fingerprint() {
        let uid_of = |account: &CliAccount| Ok(account.uid.unwrap_or(502));
        let mut declared = base();
        declared["slack"]["workspaces"]["home"]
            .as_object_mut()
            .unwrap()
            .remove("app_token");
        let unvalidated: HostConfig = serde_json::from_value(declared).unwrap();
        let error = fingerprint_with(&unvalidated, &uid_of).unwrap_err();
        assert!(
            error
                .0
                .starts_with("gateway.slack.workspaces.home: app_token is required"),
            "{error}"
        );
        let socket: HostConfig = serde_json::from_value(base()).unwrap();
        assert_eq!(fingerprint_with(&socket, &uid_of).unwrap(), print(base()));
    }

    #[test]
    fn an_unresolvable_os_user_is_an_error_not_a_silent_default() {
        let config =
            HostConfig::from_value(json!({"cli": {"accounts": {"owner": {"os_user": "x"}}}}))
                .unwrap();
        let result = fingerprint_with(&config, &|_| Err(HostError("cannot resolve".into())));
        assert!(result.is_err());
    }

    #[test]
    fn telegram_bots_join_the_fingerprint_only_when_configured() {
        let without = print(base());
        let mut with_empty = base();
        with_empty["telegram"] = json!({"bots": {}});
        assert_eq!(print(with_empty), without);
        let mut with_bot = base();
        with_bot["telegram"] = json!({"bots": {
            "ops": {"bot_id": 1001, "bot_token": "tg-token", "dm": true}
        }});
        let original = print(with_bot.clone());
        assert_ne!(original, without);
        for (name, edit) in [
            (
                "bot_id",
                Box::new(|v: &mut Value| v["telegram"]["bots"]["ops"]["bot_id"] = json!(1002))
                    as Box<dyn FnOnce(&mut Value)>,
            ),
            (
                "dm",
                Box::new(|v: &mut Value| v["telegram"]["bots"]["ops"]["dm"] = json!(false)),
            ),
            (
                "groups",
                Box::new(|v: &mut Value| v["telegram"]["bots"]["ops"]["groups"] = json!(true)),
            ),
            (
                "bot_token",
                Box::new(|v: &mut Value| {
                    v["telegram"]["bots"]["ops"]["bot_token"] = json!("tg-token-2")
                }),
            ),
            (
                "alias",
                Box::new(|v: &mut Value| {
                    let bots = v["telegram"]["bots"].as_object_mut().unwrap();
                    let bot = bots.remove("ops").unwrap();
                    bots.insert("helper".into(), bot);
                }),
            ),
        ] {
            let mut copy = with_bot.clone();
            edit(&mut copy);
            assert_ne!(print(copy), original, "{name}");
        }
        // Explicitly setting `groups: false` preserves DM-only fingerprint bytes.
        let mut with_groups_false = with_bot;
        with_groups_false["telegram"]["bots"]["ops"]["groups"] = json!(false);
        assert_eq!(print(with_groups_false), original);
    }

    #[test]
    fn slack_all_channels_changes_fingerprint_only_when_enabled() {
        let original = print(base());
        let with_false =
            changed(|v| v["slack"]["workspaces"]["home"]["all_channels"] = json!(false));
        assert_eq!(
            with_false, original,
            "all_channels: false must preserve existing Slack fingerprint bytes"
        );
        let with_true = changed(|v| v["slack"]["workspaces"]["home"]["all_channels"] = json!(true));
        assert_ne!(
            with_true, original,
            "enabling all_channels must change the activation fingerprint"
        );
    }
}
